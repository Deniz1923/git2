//! Commit history traversal and Git-compatible `git2 log` formatting.
//!
//! The richer API ([`run`]) walks every parent, applies Git's default TREESAME history
//! simplification for pathspecs, renders decorations, patches, stats and the ASCII graph, and
//! streams plain date-order output. [`walk`] remains the small first-parent helper used by other
//! internal callers and its existing tests.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use bstr::{BString, ByteSlice};
use regex::bytes::Regex;

use crate::bounded_cache::BoundedCache;
use crate::diff::{self, DiffFormat, DiffOptions, EMPTY_TREE, RewriteMode};
use crate::object::{Commit, GitOid, ObjectKind, Signature};
use crate::oplog::parse_since;
use crate::pathspec::Pathspec;
use crate::refs;
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

mod graph {
    pub(crate) use crate::log_graph::Graph;
}

/// Per-walk commit/treeness cache bounds. Both limits are enforced with eviction.
const MAX_LOG_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOG_CACHE_ENTRIES: usize = 4096;

/// Default maximum number of commits returned by [`walk`].
pub const DEFAULT_LOG_COUNT: usize = 50;

/// Hard upper bound on a single legacy [`walk`].
pub const MAX_LOG_COUNT: usize = 10_000;

/// Options controlling bounded legacy history traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogOptions {
    pub max_count: usize,
}

impl Default for LogOptions {
    fn default() -> Self {
        Self {
            max_count: DEFAULT_LOG_COUNT,
        }
    }
}

/// Reflog metadata attached to a commit while walking `--walk-reflogs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogInfo {
    /// Ref name exactly as selected for `%gD` and the built-in headers.
    pub ref_name: BString,
    /// Zero-based position in the log, newest first (`@{0}`).
    pub index: usize,
    /// Whether the user selected this walk with a date (`@{yesterday}`), which makes `%gd`
    /// render a date instead of the positional index.
    pub date_selector: bool,
    /// Parsed reflog entry.
    pub entry: crate::reflog::ReflogEntry,
}

/// One commit yielded by [`walk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub oid: GitOid,
    pub commit: Commit,
    /// Reflog metadata when this commit came from a `-g` walk.
    pub reflog: Option<ReflogInfo>,
}

impl LogEntry {
    /// Format this commit in Git-style log text without assuming UTF-8 in message or author bytes.
    #[must_use]
    pub fn format_text(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"commit ");
        out.extend_from_slice(self.oid.to_hex().as_bytes());
        out.extend_from_slice(b"\nAuthor: ");
        out.extend_from_slice(self.commit.author.name.as_ref());
        out.extend_from_slice(b" <");
        out.extend_from_slice(self.commit.author.email.as_ref());
        out.extend_from_slice(b">\nDate:   ");
        let date = format_git_date(
            self.commit.author.timestamp,
            self.commit.author.timezone_offset_minutes,
        );
        out.extend_from_slice(date.as_bytes());
        out.extend_from_slice(b"\n\n");

        let body: &[u8] = self.commit.message.as_ref();
        let trimmed = body.strip_suffix(b"\n").unwrap_or(body);
        for line in trimmed.split(|&byte| byte == b'\n') {
            out.extend_from_slice(b"    ");
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        out.push(b'\n');
        out
    }
}

pub(crate) fn format_git_date(timestamp: i64, offset_minutes: i16) -> String {
    let time = gix::date::Time::new(timestamp, i32::from(offset_minutes) * 60);
    time.format(gix::date::time::format::DEFAULT)
        .unwrap_or_else(|_| {
            let sign = if offset_minutes < 0 { '-' } else { '+' };
            let abs = offset_minutes.unsigned_abs();
            format!("{timestamp} {sign}{:02}{:02}", abs / 60, abs % 60)
        })
}

/// Walk at most `options.max_count` commits along first-parent history starting at `HEAD`.
///
/// Missing or corrupt commits in the walked prefix return an error instead of truncating
/// history silently.
///
/// # Errors
///
/// Returns an error if `options.max_count` exceeds [`MAX_LOG_COUNT`], `HEAD` is missing or
/// unborn, a traversed commit object is missing or corrupt, or a parent cycle exists.
pub fn walk(repo: &LocalRepository, options: LogOptions) -> Result<Vec<LogEntry>> {
    if options.max_count > MAX_LOG_COUNT {
        return Err(Error::UnsupportedRepository(format!(
            "requested log count {} exceeds maximum {MAX_LOG_COUNT}",
            options.max_count
        )));
    }
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut current = Some(crate::refs::resolve_revision_oid_with_reader(
        repo,
        &mut reader,
        "HEAD",
        true,
    )?);
    if options.max_count == 0 {
        return Ok(Vec::new());
    }

    let shallow = repo.shallow_set()?;
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    while let Some(oid) = current {
        if entries.len() >= options.max_count {
            break;
        }
        if !seen.insert(oid) {
            return Err(Error::CorruptObject(format!(
                "cycle in commit parent graph at {oid}"
            )));
        }
        let raw = reader.read(oid)?;
        if raw.kind != ObjectKind::Commit {
            return Err(Error::CorruptObject(format!(
                "object {oid} is {}, expected commit",
                raw.kind
            )));
        }
        let mut commit = Commit::parse(&raw.data)?;
        if shallow.contains(&oid) {
            commit.parents.clear();
        }
        current = commit.parents.first().copied();
        entries.push(LogEntry {
            oid,
            commit,
            reflog: None,
        });
    }
    Ok(entries)
}

/// Built-in commit layout selected by `--pretty`/`--oneline`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LogFormat {
    /// The `--oneline` flag: abbreviated hash unless `--no-abbrev-commit`.
    Oneline,
    /// The `oneline` pretty format: full hash unless `--abbrev-commit`.
    OnelinePretty,
    Short,
    #[default]
    Medium,
    Full,
    Fuller,
    Raw,
    /// `--format=<template>`; `separator` is true for an explicit `format:` prefix.
    Pretty {
        template: String,
        separator: bool,
    },
}

/// Date rendering selected by `--date`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DateMode {
    #[default]
    Default,
    Iso,
    IsoStrict,
    Relative,
    Local,
    Short,
    Raw,
    Unix,
}

/// Decoration mode for built-in headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Decorate {
    /// Use `log.decorate`, falling back to enabled only on a terminal.
    #[default]
    Auto,
    None,
    Short,
    Full,
}

/// A complete read-only `git2 log` request.
#[allow(clippy::struct_excessive_bools)] // Each flag mirrors an independent Git CLI option.
#[derive(Debug, Clone)]
pub struct LogQuery {
    /// Revision expressions and ranges (`HEAD`, `A..B`, `^A`, several tips).
    pub revisions: Vec<String>,
    /// Git pathspecs relative to the invocation directory.
    pub paths: Vec<OsString>,
    /// Maximum number of commits to emit.
    pub max_count: Option<usize>,
    /// Number of selected commits to skip.
    pub skip: usize,
    /// Include all refs under `refs/` plus `HEAD`.
    pub all: bool,
    /// Include `refs/heads/*`.
    pub branches: bool,
    /// Include `refs/tags/*`.
    pub tags: bool,
    /// Include `refs/remotes/*`.
    pub remotes: bool,
    /// Follow only first parents.
    pub first_parent: bool,
    /// Emit only merge commits.
    pub merges: bool,
    /// Skip merge commits.
    pub no_merges: bool,
    /// Reverse the final output order.
    pub reverse: bool,
    /// Topological ordering.
    pub topo_order: bool,
    /// Commit-date topological ordering.
    pub date_order: bool,
    /// Keep all parents instead of simplifying TREESAME merges.
    pub full_history: bool,
    /// Walk reflog entries (`-g`/`--walk-reflogs`) instead of commit parents.
    pub walk_reflogs: bool,
    /// Reflog-message regexes (AND with the other filter categories).
    pub grep_reflog: Vec<String>,
    /// Commit layout.
    pub format: LogFormat,
    /// Date rendering.
    pub date: DateMode,
    /// Whether `--date` was given explicitly, which makes `%gd` use a date selector.
    pub date_explicit: bool,
    /// Abbreviation width for `%h`, `%p`, oneline hashes and merge headers.
    pub abbrev: usize,
    /// Print full hashes on the oneline header (`--no-abbrev-commit`).
    pub oneline_full: bool,
    /// Abbreviate the commit header (`--abbrev-commit`).
    pub abbrev_header: bool,
    /// Decoration mode for built-in headers.
    pub decorate: Decorate,
    /// Whether standard output is a terminal (used by [`Decorate::Auto`]).
    pub stdout_is_tty: bool,
    /// Draw the ASCII graph.
    pub graph: bool,
    /// Show `--stat` summaries.
    pub stat: bool,
    /// Diffstat width. `log --graph` subtracts the graph prefix width before rendering.
    pub stat_width: usize,
    /// Show unified patches.
    pub patch: bool,
    /// Show changed paths only.
    pub name_only: bool,
    /// Show changed paths with status letters.
    pub name_status: bool,
    /// Show added/deleted line counts (`--numstat`).
    pub numstat: bool,
    /// Show raw mode/object-ID records (`--raw`).
    pub raw: bool,
    /// Author header regexes (OR).
    pub author: Vec<String>,
    /// Committer header regexes (OR).
    pub committer: Vec<String>,
    /// Message regexes (OR unless `all_match`).
    pub grep: Vec<String>,
    /// Require every grep/author/committer category to match.
    pub all_match: bool,
    /// Compile regexes case-insensitively.
    pub ignore_case: bool,
    /// Lower commit-date bound, parsed by Git's date parser.
    pub since: Option<String>,
    /// Upper commit-date bound, parsed by Git's date parser.
    pub until: Option<String>,
    /// Rename/copy detection policy for patch, stat, and name output.
    pub renames: RewriteMode,
    /// Optional rename similarity threshold in `0.0..=1.0`.
    pub rename_threshold: Option<f32>,
    /// Optional copy similarity threshold in `0.0..=1.0`.
    pub copy_threshold: Option<f32>,
    /// Terminal color palette, or `None` for uncolored output.
    pub palette: Option<crate::color::Palette>,
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            revisions: Vec::new(),
            paths: Vec::new(),
            max_count: None,
            skip: 0,
            all: false,
            branches: false,
            tags: false,
            remotes: false,
            first_parent: false,
            merges: false,
            no_merges: false,
            reverse: false,
            topo_order: false,
            date_order: false,
            full_history: false,
            walk_reflogs: false,
            grep_reflog: Vec::new(),
            format: LogFormat::Medium,
            date: DateMode::Default,
            date_explicit: false,
            abbrev: 7,
            oneline_full: false,
            abbrev_header: false,
            decorate: Decorate::None,
            stdout_is_tty: false,
            graph: false,
            stat: false,
            stat_width: 80,
            patch: false,
            name_only: false,
            name_status: false,
            numstat: false,
            raw: false,
            author: Vec::new(),
            committer: Vec::new(),
            grep: Vec::new(),
            all_match: false,
            ignore_case: false,
            since: None,
            until: None,
            renames: RewriteMode::Renames,
            rename_threshold: None,
            copy_threshold: None,
            palette: None,
        }
    }
}

impl LogQuery {
    fn selects_refs(&self) -> bool {
        self.all || self.branches || self.tags || self.remotes
    }

    fn needs_full_order(&self) -> bool {
        self.graph || self.topo_order || self.date_order || self.reverse
    }
}

/// Resolve positional log arguments the way Git disambiguates revisions from paths.
///
/// `args` holds arguments before `--`; `after_separator` holds those after it. Without an explicit
/// separator, consuming stops at the first path-like argument and later arguments must also name
/// paths, mirroring [`crate::diff::resolve_diff_args`].
///
/// # Errors
///
/// Returns an error when an argument is neither a revision nor a path, is both, or a pre-`--`
/// revision is not UTF-8.
pub fn resolve_log_args(
    repo: &LocalRepository,
    cwd: &Path,
    args: &[OsString],
    after_separator: &[OsString],
    separator: bool,
) -> Result<(Vec<String>, Vec<OsString>)> {
    if separator {
        let mut revisions = Vec::with_capacity(args.len());
        for arg in args {
            let revision = arg.to_str().ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "revision {} is not valid UTF-8",
                    escape_path_bytes(arg.as_bytes())
                ))
            })?;
            revisions.push(revision.to_owned());
        }
        return Ok((revisions, after_separator.to_vec()));
    }

    let mut revisions = Vec::new();
    let mut paths = Vec::new();
    for arg in args {
        let revision = arg.to_str().and_then(|rev| {
            refs::resolve_revision_set(repo, &[rev])
                .ok()
                .filter(|set| !set.include.is_empty() || !set.exclude.is_empty())
                .map(|_| rev.to_owned())
        });
        let path = diff::existing_path_arg(repo, cwd, arg);
        let pathlike = path || crate::pathspec::looks_like_pathspec(arg);
        if !paths.is_empty() {
            if pathlike {
                paths.push(arg.clone());
            } else {
                return Err(unknown_log_argument(arg));
            }
            continue;
        }
        match (revision, pathlike) {
            (Some(rev), false) => revisions.push(rev),
            (None, true) => paths.push(arg.clone()),
            (Some(_), true) => {
                return Err(Error::UnsupportedRepository(format!(
                    "ambiguous argument '{}': both revision and filename; use '--' to separate paths from revisions",
                    arg.to_string_lossy()
                )));
            }
            (None, false) => return Err(unknown_log_argument(arg)),
        }
    }
    Ok((revisions, paths))
}

fn unknown_log_argument(arg: &std::ffi::OsStr) -> Error {
    Error::UnsupportedRepository(format!(
        "ambiguous argument '{}': unknown revision or path not in the working tree",
        arg.to_string_lossy()
    ))
}

/// Parse a Git date/relative-time argument into Unix seconds.
///
/// Absolute forms (`2023-01-01`, ISO timestamps, Unix seconds) and Git's common relative forms
/// (`yesterday`, `2 weeks ago`, `2.weeks.ago`) are accepted. `GIT_TEST_DATE_NOW` pins "now" for
/// deterministic differential tests.
///
/// # Errors
///
/// Returns an error for an unparseable date.
pub fn parse_date(text: &str) -> Result<i64> {
    let normalized = normalize_relative_date(text);
    let now = test_now().unwrap_or_else(SystemTime::now);
    match gix::date::parse(&normalized, Some(now)) {
        Ok(time) => Ok(time.seconds),
        Err(error) => match parse_since(text.as_bytes()) {
            Ok(seconds) => Ok(seconds),
            Err(_) => Err(Error::UnsupportedRepository(format!(
                "invalid date {text:?}: {error}"
            ))),
        },
    }
}

fn normalize_relative_date(text: &str) -> String {
    let lower = text.trim().to_ascii_lowercase();
    if lower.contains('.') && lower.split('.').all(|part| !part.is_empty()) {
        lower.replace('.', " ")
    } else {
        text.to_owned()
    }
}

fn test_now() -> Option<SystemTime> {
    let raw = std::env::var("GIT_TEST_DATE_NOW").ok()?;
    let seconds: u64 = raw.parse().ok()?;
    UNIX_EPOCH.checked_add(std::time::Duration::from_secs(seconds))
}

/// Run a `git2 log` query and write output incrementally.
///
/// Plain date-order output without `--reverse`/ordering/graph is streamed one commit at a time.
///
/// # Errors
///
/// Returns an error for invalid options, unknown revisions, unreadable objects, invalid
/// pathspecs or regexes, or output write failures.
pub fn run<W: Write>(
    repo: &LocalRepository,
    cwd: &Path,
    query: &LogQuery,
    out: &mut W,
) -> Result<()> {
    validate_query(query)?;
    if query.walk_reflogs {
        return run_reflog_walk(repo, cwd, query, out);
    }
    let specs = Pathspec::parse(repo.workdir(), cwd, &query.paths)?;
    let matcher = Matcher::new(query)?;
    let since = query.since.as_deref().map(parse_date).transpose()?;
    let until = query.until.as_deref().map(parse_date).transpose()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let tips = collect_tips(repo, &mut reader, query)?;
    if tips.is_empty() {
        if query.revisions.is_empty() && !query.selects_refs() {
            // Distinguish an unborn HEAD from an explicit empty selection.
            refs::resolve_revision_oid_with_reader(repo, &mut reader, "HEAD", true)?;
        }
        return Ok(());
    }
    if query.max_count == Some(0) {
        return Ok(());
    }

    let shallow = repo.shallow_set()?;
    let decorate_mode = resolve_decorate(repo, query)?;
    let decorations = Decorations::collect(repo, &mut reader, decorate_mode)?;
    let excludes = query_excludes(repo, &mut reader, query, &shallow)?;
    let (diff_options, attributes) = prepare_diff_session(repo, query)?;
    let mut engine = Engine {
        repo,
        reader: &mut reader,
        specs: &specs,
        attributes,
        diff_options,
        first_parent: query.first_parent,
        full_history: query.full_history,
        cache: BoundedCache::new(MAX_LOG_CACHE_ENTRIES, MAX_LOG_CACHE_BYTES),
        graph_parents: None,
        mailmap: Mailmap::load(repo)?,
        shallow,
    };

    if query.needs_full_order() {
        let mut entries = engine.collect(&tips, &excludes, since, until, &matcher, query)?;
        apply_skip_and_limit(&mut entries, query);
        if query.reverse {
            entries.reverse();
        }
        if query.graph {
            write_graph_entries(
                out,
                &mut engine,
                &entries,
                query,
                &decorations,
                decorate_mode,
            )?;
        } else {
            write_entries(
                out,
                &mut engine,
                &entries,
                query,
                &decorations,
                decorate_mode,
            )?;
        }
    } else {
        stream_entries(
            out,
            &mut engine,
            tips,
            &excludes,
            since,
            until,
            &matcher,
            query,
            &decorations,
            decorate_mode,
        )?;
    }
    Ok(())
}

/// Run a query and return the exact bytes Git would print.
///
/// # Errors
///
/// Returns the same errors as [`run`].
pub fn run_to_vec(repo: &LocalRepository, cwd: &Path, query: &LogQuery) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    run(repo, cwd, query, &mut out)?;
    Ok(out)
}

struct ReflogSource {
    ref_name: BString,
    entries: Vec<crate::reflog::ReflogEntry>,
    cursor: usize,
    date_selector: bool,
}

fn run_reflog_walk<W: Write>(
    repo: &LocalRepository,
    cwd: &Path,
    query: &LogQuery,
    out: &mut W,
) -> Result<()> {
    let specs = Pathspec::parse(repo.workdir(), cwd, &query.paths)?;
    let matcher = Matcher::new(query)?;
    let since = query.since.as_deref().map(parse_date).transpose()?;
    let until = query.until.as_deref().map(parse_date).transpose()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (sources, warnings) = collect_reflog_sources(repo, query, &mut reader)?;
    for warning in warnings {
        let _ = std::io::stderr().write_all(&warning);
    }
    if sources.is_empty() || query.max_count == Some(0) {
        return Ok(());
    }
    let shallow = repo.shallow_set()?;
    let decorate_mode = resolve_decorate(repo, query)?;
    let decorations = Decorations::collect(repo, &mut reader, decorate_mode)?;
    let (diff_options, attributes) = prepare_diff_session(repo, query)?;
    let mut engine = Engine {
        repo,
        reader: &mut reader,
        specs: &specs,
        attributes,
        diff_options,
        first_parent: query.first_parent,
        full_history: query.full_history,
        cache: BoundedCache::new(MAX_LOG_CACHE_ENTRIES, MAX_LOG_CACHE_BYTES),
        graph_parents: None,
        mailmap: Mailmap::load(repo)?,
        shallow,
    };
    let mut sources = sources;
    let mut skipped = 0_usize;
    let mut shown = 0_usize;
    let mut rendered_any = false;
    while let Some(source_index) = next_reflog_source(&sources) {
        let source = &mut sources[source_index];
        let index = source.cursor;
        source.cursor += 1;
        let reflog = source.entries[index].clone();
        if since.is_some_and(|since| reflog.timestamp < since)
            || until.is_some_and(|until| reflog.timestamp > until)
        {
            continue;
        }
        let Ok(commit) = engine.load(reflog.new_oid) else {
            continue;
        };
        if !matcher.matches_reflog(&commit, &reflog.message)
            || !engine.reflog_commit_touches_paths(&commit)?
        {
            continue;
        }
        if skipped < query.skip {
            skipped += 1;
            continue;
        }
        let entry = LogEntry {
            oid: reflog.new_oid,
            commit,
            reflog: Some(ReflogInfo {
                ref_name: source.ref_name.clone(),
                index,
                date_selector: source.date_selector,
                entry: reflog,
            }),
        };
        write_one(
            out,
            &mut engine,
            &entry,
            query,
            &decorations,
            decorate_mode,
            rendered_any,
        )?;
        rendered_any = true;
        shown += 1;
        if query.max_count.is_some_and(|limit| shown >= limit) {
            break;
        }
    }
    Ok(())
}

/// Pick the source with the newest remaining reflog entry, keeping the earliest source on ties
/// like Git's `next_reflog_entry`.
fn next_reflog_source(sources: &[ReflogSource]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (index, source) in sources.iter().enumerate() {
        let Some(entry) = source.entries.get(source.cursor) else {
            continue;
        };
        match best {
            None => best = Some(index),
            Some(current) => {
                let current_time = sources[current].entries[sources[current].cursor].timestamp;
                if entry.timestamp > current_time {
                    best = Some(index);
                }
            }
        }
    }
    best
}

fn collect_reflog_sources(
    repo: &LocalRepository,
    query: &LogQuery,
    reader: &mut BoundedReader,
) -> Result<(Vec<ReflogSource>, Vec<Vec<u8>>)> {
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    for revision in &query.revisions {
        reject_reflog_range(revision)?;
        refs::resolve_revision_oid_with_reader(repo, reader, revision, true)?;
        let target = reflog_revision_target(repo, revision)?;
        let selector = parse_reflog_selector(target.selector.as_deref())?;
        // Git prints one walk per argument; duplicate revisions are not deduplicated.
        if let Some(mut source) = resolve_reflog_source(repo, &target.base)? {
            match selector {
                ReflogSelector::Newest => {}
                ReflogSelector::Index(index) => {
                    source.cursor = index.min(source.entries.len());
                }
                ReflogSelector::Date(timestamp) => {
                    let oldest = source.entries.last().expect("source is non-empty");
                    if timestamp < oldest.timestamp {
                        warnings.push(reflog_date_warning(&target.warning_name, oldest));
                        source.cursor = source.entries.len();
                    } else {
                        source.cursor = source
                            .entries
                            .iter()
                            .position(|entry| entry.timestamp <= timestamp)
                            .unwrap_or(source.entries.len());
                    }
                    source.date_selector = true;
                }
            }
            seen.insert(source.ref_name.clone());
            sources.push(source);
        }
    }
    if !query.revisions.is_empty() {
        return Ok((sources, warnings));
    }
    if query.selects_refs() {
        let refs = refs::read_refs_with_prefix(repo, b"refs/")?;
        for short in refs.keys() {
            let mut full = b"refs/".to_vec();
            full.extend_from_slice(short.as_slice());
            let full = BString::from(full);
            let selected = query.all
                || (query.branches && full.starts_with(b"refs/heads/"))
                || (query.tags && full.starts_with(b"refs/tags/"))
                || (query.remotes && full.starts_with(b"refs/remotes/"));
            if !selected || seen.contains(&full) {
                continue;
            }
            let display = if query.all {
                full.as_slice()
            } else {
                shorten_reflog_name(full.as_slice())
            };
            if let Some(source) = read_reflog_source(repo, full.as_slice(), display)? {
                seen.insert(full);
                sources.push(source);
            }
        }
        if query.all {
            if let Some(source) = read_reflog_source(repo, b"HEAD", b"HEAD")? {
                sources.push(source);
            }
            sources.extend(other_worktree_head_sources(repo)?);
        }
        return Ok((sources, warnings));
    }
    if let Some(source) = read_reflog_source(repo, b"HEAD", b"HEAD")? {
        sources.push(source);
    } else {
        refs::resolve_revision_oid_with_reader(repo, reader, "HEAD", true)?;
    }
    Ok((sources, warnings))
}

struct ReflogRevisionTarget {
    base: String,
    selector: Option<String>,
    warning_name: String,
}

/// Resolve the shorthand selectors that Git interprets against HEAD before reading a reflog.
///
/// `@{N}` and `@{date}` without a ref name the current branch (or `HEAD` when detached);
/// `@{-N}` names the branch checked out N checkouts ago; `@{upstream}`/`@{u}` name the current
/// branch's upstream tracking ref.
fn reflog_revision_target(repo: &LocalRepository, revision: &str) -> Result<ReflogRevisionTarget> {
    let (raw_base, mut selector) = split_reflog_revision(revision);
    let mut base = raw_base.clone();
    let mut warning_name = raw_base.clone();
    let local = raw_base.is_empty() || raw_base == "@";
    if let Some(special) = selector.as_deref() {
        if let Some(previous) = special.strip_prefix('-') {
            if local {
                let previous = previous.parse::<usize>().map_err(|_| {
                    Error::UnsupportedRepository(format!(
                        "reflog selector {special:?} is not a valid date"
                    ))
                })?;
                base = previous_branch_name(repo, previous)?;
                warning_name.clone_from(&base);
                selector = None;
            }
        } else if matches!(special, "u" | "upstream") {
            let branch = if local {
                current_branch_short(repo)?
            } else {
                branch_short_name(&raw_base)?.to_owned()
            };
            base = upstream_ref_name(repo, &branch)?;
            warning_name.clone_from(&base);
            selector = None;
        } else if local {
            let current = current_reflog_ref(repo)?;
            warning_name =
                String::from_utf8_lossy(shorten_reflog_name(current.as_bytes())).into_owned();
            base = current;
        }
    } else if local {
        // A bare `@` still means HEAD (`log -g @` walks the HEAD reflog).
        "HEAD".clone_into(&mut base);
        "HEAD".clone_into(&mut warning_name);
    }
    Ok(ReflogRevisionTarget {
        base,
        selector,
        warning_name,
    })
}

/// The full ref name Git walks for `@{N}`: the current branch, or HEAD when detached.
fn current_reflog_ref(repo: &LocalRepository) -> Result<String> {
    let raw = repo.logical_head_bytes()?;
    match refs::direct_head_symref(raw.as_slice()) {
        Some(target) => String::from_utf8(target.to_vec()).map_err(|_| {
            Error::UnsupportedRepository("HEAD points at a non-UTF-8 ref name".to_owned())
        }),
        None => Ok("HEAD".to_owned()),
    }
}

fn current_branch_short(repo: &LocalRepository) -> Result<String> {
    let raw = repo.logical_head_bytes()?;
    let Some(target) = refs::direct_head_symref(raw.as_slice()) else {
        return Err(Error::UnsupportedRepository(
            "HEAD does not point to a branch".to_owned(),
        ));
    };
    branch_short_name(&String::from_utf8_lossy(target.as_slice())).map(ToOwned::to_owned)
}

fn branch_short_name(base: &str) -> Result<&str> {
    base.strip_prefix("refs/heads/")
        .or_else(|| (!base.starts_with("refs/")).then_some(base))
        .ok_or_else(|| Error::UnsupportedRepository(format!("{base:?} is not a local branch")))
}

/// Resolve `branch.<name>.remote`/`.merge` into the tracking ref Git's `@{upstream}` walks.
fn upstream_ref_name(repo: &LocalRepository, branch: &str) -> Result<String> {
    let config = repo.inner.config_snapshot();
    let remote = config
        .string(&format!("branch.{branch}.remote"))
        .ok_or_else(|| {
            Error::UnsupportedRepository(format!("no upstream configured for branch '{branch}'"))
        })?;
    let merge = config
        .string(&format!("branch.{branch}.merge"))
        .ok_or_else(|| {
            Error::UnsupportedRepository(format!("no upstream configured for branch '{branch}'"))
        })?;
    if remote.as_ref() == b"." {
        return Ok(String::from_utf8_lossy(merge.as_ref()).into_owned());
    }
    let short = merge.as_ref().strip_prefix(b"refs/heads/").ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "upstream {merge:?} of branch '{branch}' is not a branch"
        ))
    })?;
    Ok(format!(
        "refs/remotes/{}/{}",
        String::from_utf8_lossy(remote.as_ref()),
        String::from_utf8_lossy(short)
    ))
}

/// Walk the HEAD reflog for `@{-N}` and return the branch that was checked out.
fn previous_branch_name(repo: &LocalRepository, previous: usize) -> Result<String> {
    if previous == 0 {
        return Err(Error::UnsupportedRepository(
            "@{-0} is not a valid reflog entry".to_owned(),
        ));
    }
    let entries = crate::reflog::read_reflog(repo, b"HEAD")?.ok_or_else(|| {
        Error::UnsupportedRepository("reflog for \"HEAD\" does not exist".to_owned())
    })?;
    let mut seen = 0_usize;
    for entry in entries {
        let Some(rest) = entry
            .message
            .strip_prefix(b"checkout: moving from ".as_slice())
        else {
            continue;
        };
        let Some(position) = rest.find(b" to ") else {
            continue;
        };
        seen += 1;
        if seen == previous {
            return String::from_utf8(rest[..position].to_vec()).map_err(|_| {
                Error::UnsupportedRepository("@{-N} names a non-UTF-8 branch".to_owned())
            });
        }
    }
    Err(Error::UnsupportedRepository(format!(
        "@{{-{previous}}} is not a valid reflog entry"
    )))
}

/// Include the other worktrees' HEAD reflogs for `--all`, named like Git.
fn other_worktree_head_sources(repo: &LocalRepository) -> Result<Vec<ReflogSource>> {
    let current = repo.git_dir();
    let common = repo.common_dir();
    let current = std::fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
    let mut sources = Vec::new();
    if current != common
        && let Some(source) = read_worktree_head_reflog(repo, common, b"main-worktree/HEAD")?
    {
        sources.push(source);
    }
    // Git lists worktrees in raw directory order (`get_worktrees` does not sort), so read the
    // directory unsorted instead of through the sorting `list_dir_entries`.
    let entries = match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(sources),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            names.push(BString::from(entry.file_name().as_bytes()));
        }
    }
    for name in names {
        let directory = common
            .join("worktrees")
            .join(OsStr::from_bytes(name.as_slice()));
        let canonical = std::fs::canonicalize(&directory).unwrap_or_else(|_| directory.clone());
        if canonical == current {
            continue;
        }
        let mut display = b"worktrees/".to_vec();
        display.extend_from_slice(name.as_slice());
        display.extend_from_slice(b"/HEAD");
        if let Some(source) = read_worktree_head_reflog(repo, &directory, &display)? {
            sources.push(source);
        }
    }
    Ok(sources)
}

fn read_worktree_head_reflog(
    repo: &LocalRepository,
    git_dir: &Path,
    display: &[u8],
) -> Result<Option<ReflogSource>> {
    let bytes = match repo.ref_storage() {
        crate::recovery::RefStorage::Files => {
            let root = crate::paths::CheckedRoot::open(git_dir)?;
            match root.read_file_raw(b"logs/HEAD", crate::reflog::MAX_REFLOG_BYTES) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        crate::recovery::RefStorage::Reftable => {
            let stack = crate::reftable::read_stack_scoped(git_dir, repo.common_dir())?;
            let Some(log) = crate::reftable::synthesize_log(&stack, b"HEAD") else {
                return Ok(None);
            };
            log.to_vec()
        }
    };
    let Some(entries) = crate::reflog::parse_reflog_bytes(&bytes, repo.object_format())? else {
        return Ok(None);
    };
    Ok(Some(ReflogSource {
        ref_name: BString::from(display.to_vec()),
        entries,
        cursor: 0,
        date_selector: false,
    }))
}

fn reflog_date_warning(name: &str, oldest: &crate::reflog::ReflogEntry) -> Vec<u8> {
    let time = gix::date::Time::new(
        oldest.timestamp,
        i32::from(oldest.timezone_offset_minutes) * 60,
    );
    let date = time
        .format(gix::date::time::format::RFC2822)
        .unwrap_or_default();
    format!("warning: log for '{name}' only goes back to {date}\n").into_bytes()
}

enum ReflogSelector {
    Newest,
    Index(usize),
    Date(i64),
}

fn parse_reflog_selector(selector: Option<&str>) -> Result<ReflogSelector> {
    let Some(selector) = selector else {
        return Ok(ReflogSelector::Newest);
    };
    if selector.is_empty() {
        return Ok(ReflogSelector::Newest);
    }
    if let Ok(index) = selector.parse::<usize>() {
        return Ok(ReflogSelector::Index(index));
    }
    let timestamp = parse_date(selector).map_err(|_| {
        Error::UnsupportedRepository(format!("reflog selector {selector:?} is not a valid date"))
    })?;
    Ok(ReflogSelector::Date(timestamp))
}

fn split_reflog_revision(revision: &str) -> (String, Option<String>) {
    match revision.find("@{") {
        Some(at) => (
            revision[..at].to_owned(),
            Some(
                revision[at + 2..]
                    .strip_suffix('}')
                    .unwrap_or(&revision[at + 2..])
                    .to_owned(),
            ),
        ),
        None => (revision.to_owned(), None),
    }
}

fn reject_reflog_range(revision: &str) -> Result<()> {
    if let Some(position) = revision.find("..") {
        let left = &revision[..position];
        let left = if left.is_empty() {
            revision[position..].trim_start_matches('.')
        } else {
            left
        };
        return Err(Error::UnsupportedRepository(format!(
            "cannot walk reflogs for {left}"
        )));
    }
    if let Some(name) = revision.strip_prefix('^') {
        return Err(Error::UnsupportedRepository(format!(
            "cannot walk reflogs for {name}"
        )));
    }
    Ok(())
}

fn resolve_reflog_source(repo: &LocalRepository, base: &str) -> Result<Option<ReflogSource>> {
    let mut candidates = Vec::new();
    if base == "HEAD" {
        candidates.push("HEAD".to_owned());
    } else if base.starts_with("refs/") {
        candidates.push(base.to_owned());
    } else {
        candidates.push(format!("refs/{base}"));
        candidates.push(format!("refs/heads/{base}"));
        candidates.push(format!("refs/tags/{base}"));
        candidates.push(format!("refs/remotes/{base}"));
    }
    for candidate in candidates {
        if let Some(source) = read_reflog_source(repo, candidate.as_bytes(), base.as_bytes())? {
            return Ok(Some(source));
        }
    }
    Ok(None)
}

fn read_reflog_source(
    repo: &LocalRepository,
    refname: &[u8],
    display: &[u8],
) -> Result<Option<ReflogSource>> {
    let Some(entries) = crate::reflog::read_reflog(repo, refname)? else {
        return Ok(None);
    };
    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(ReflogSource {
        ref_name: BString::from(display),
        entries,
        cursor: 0,
        date_selector: false,
    }))
}

fn validate_query(query: &LogQuery) -> Result<()> {
    if !query.walk_reflogs && !query.grep_reflog.is_empty() {
        return Err(Error::UnsupportedRepository(
            "the option '--grep-reflog' requires '--walk-reflogs'".to_owned(),
        ));
    }
    if query.walk_reflogs {
        if query.reverse {
            return Err(Error::UnsupportedRepository(
                "options '--reverse' and '--walk-reflogs' cannot be used together".to_owned(),
            ));
        }
        if query.graph || query.topo_order || query.date_order {
            return Err(Error::UnsupportedRepository(
                "cannot combine --walk-reflogs with history-limiting options".to_owned(),
            ));
        }
    }
    if query.graph && query.reverse {
        return Err(Error::UnsupportedRepository(
            "options '--graph' and '--reverse' cannot be used together".to_owned(),
        ));
    }
    if query.merges && query.no_merges {
        return Err(Error::UnsupportedRepository(
            "options '--merges' and '--no-merges' cannot be used together".to_owned(),
        ));
    }
    if query.abbrev < 4 || query.abbrev > 64 {
        return Err(Error::UnsupportedRepository(format!(
            "invalid abbreviation width {}",
            query.abbrev
        )));
    }
    Ok(())
}

fn apply_skip_and_limit(entries: &mut Vec<LogEntry>, query: &LogQuery) {
    if query.skip >= entries.len() {
        entries.clear();
        return;
    }
    entries.drain(..query.skip);
    if let Some(limit) = query.max_count {
        entries.truncate(limit);
    }
}

fn resolve_decorate(repo: &LocalRepository, query: &LogQuery) -> Result<Decorate> {
    if query.decorate != Decorate::Auto {
        return Ok(query.decorate);
    }
    let config = repo.inner.config_snapshot();
    if let Some(value) = config.string("log.decorate") {
        return Ok(match value.as_bytes() {
            b"false" | b"no" | b"0" | b"off" => Decorate::None,
            b"full" => Decorate::Full,
            b"true" | b"yes" | b"1" | b"on" | b"short" => Decorate::Short,
            b"auto" => {
                if query.stdout_is_tty {
                    Decorate::Short
                } else {
                    Decorate::None
                }
            }
            _ => {
                return Err(Error::UnsupportedRepository(format!(
                    "invalid log.decorate value {:?}",
                    value.to_str_lossy()
                )));
            }
        });
    }
    Ok(if query.stdout_is_tty {
        Decorate::Short
    } else {
        Decorate::None
    })
}

struct Engine<'a> {
    repo: &'a LocalRepository,
    reader: &'a mut BoundedReader,
    specs: &'a Pathspec,
    attributes: diff::AttrResolver<'a>,
    diff_options: DiffOptions<'a>,
    first_parent: bool,
    full_history: bool,
    cache: BoundedCache<GitOid, CacheEntry>,
    graph_parents: Option<HashMap<GitOid, Vec<GitOid>>>,
    mailmap: Mailmap,
    shallow: BTreeSet<GitOid>,
}

fn prepare_diff_session<'opt, 'repo>(
    repo: &'repo LocalRepository,
    query: &'opt LogQuery,
) -> Result<(DiffOptions<'opt>, diff::AttrResolver<'repo>)> {
    let requested = DiffOptions {
        renames: query.renames,
        rename_threshold: query.rename_threshold,
        copy_threshold: query.copy_threshold,
        paths: &query.paths,
        palette: query.palette.as_ref(),
        ..DiffOptions::default()
    };
    diff::prepare_tree_diff(repo, &requested)
}

#[derive(Clone)]
struct CacheEntry {
    commit: Commit,
    treesame: bool,
    follow: Vec<GitOid>,
}

impl CacheEntry {
    fn heap_bytes(&self) -> usize {
        let commit = &self.commit;
        let mut bytes = std::mem::size_of::<Self>()
            + commit.message.len()
            + commit.author.name.len()
            + commit.author.email.len()
            + commit.committer.name.len()
            + commit.committer.email.len()
            + commit.parents.len() * std::mem::size_of::<GitOid>()
            + self.follow.len() * std::mem::size_of::<GitOid>();
        for (name, value) in &commit.extra_headers {
            bytes += name.len() + value.len() + std::mem::size_of::<(BString, BString)>();
        }
        bytes
    }
}

impl Engine<'_> {
    fn load(&mut self, oid: GitOid) -> Result<Commit> {
        if let Some(entry) = self.cache.get(&oid) {
            return Ok(entry.commit.clone());
        }
        let raw = self.reader.read(oid)?;
        if raw.kind != ObjectKind::Commit {
            return Err(Error::CorruptObject(format!(
                "object {oid} is {}, expected commit",
                raw.kind
            )));
        }
        let mut commit = Commit::parse(&raw.data)?;
        if self.shallow.contains(&oid) {
            commit.parents.clear();
        }
        Ok(commit)
    }

    fn entry(&mut self, oid: GitOid) -> Result<CacheEntry> {
        if let Some(entry) = self.cache.get(&oid) {
            return Ok(entry.clone());
        }
        let commit = self.load(oid)?;
        let (treesame, follow) = self.simplify(&commit)?;
        let entry = CacheEntry {
            commit,
            treesame,
            follow,
        };
        let bytes = entry.heap_bytes();
        self.cache.insert(oid, entry.clone(), bytes);
        Ok(entry)
    }

    fn simplify(&mut self, commit: &Commit) -> Result<(bool, Vec<GitOid>)> {
        if self.specs.is_empty() {
            let follow = if self.first_parent {
                commit.parents.iter().copied().take(1).collect()
            } else {
                commit.parents.clone()
            };
            return Ok((false, follow));
        }
        if commit.parents.is_empty() {
            let same = self.tree_same_empty(commit.tree)?;
            return Ok((same, Vec::new()));
        }
        if !self.full_history && commit.parents.len() == 1 {
            let parent_tree = self.parent_tree(commit.parents[0])?;
            let same = self.tree_same(commit.tree, parent_tree)?;
            return Ok((same, commit.parents.clone()));
        }

        let mut changed = false;
        let mut follow = Vec::new();
        let parent_trees = commit
            .parents
            .iter()
            .map(|parent| self.parent_tree(*parent))
            .collect::<Result<Vec<_>>>()?;
        for (index, (parent, parent_tree)) in commit.parents.iter().zip(parent_trees).enumerate() {
            if index == 1 && self.first_parent {
                break;
            }
            let same = self.tree_same(commit.tree, parent_tree)?;
            if same {
                if !self.full_history {
                    return Ok((true, vec![*parent]));
                }
                follow.push(*parent);
            } else {
                changed = true;
                follow.push(*parent);
            }
        }
        if self.first_parent {
            follow.truncate(1);
        }
        Ok((!changed, follow))
    }

    fn parent_tree(&mut self, parent: GitOid) -> Result<GitOid> {
        Ok(self.load(parent)?.tree)
    }

    fn tree_same(&mut self, left: GitOid, right: GitOid) -> Result<bool> {
        if left == right {
            return Ok(true);
        }
        let left = diff::tree_path_ids(left, self.reader, self.specs)?;
        let right = diff::tree_path_ids(right, self.reader, self.specs)?;
        Ok(left == right)
    }

    fn tree_same_empty(&mut self, tree: GitOid) -> Result<bool> {
        let entries = diff::tree_path_ids(tree, self.reader, self.specs)?;
        Ok(entries.is_empty())
    }

    fn reflog_commit_touches_paths(&mut self, commit: &Commit) -> Result<bool> {
        if self.specs.is_empty() {
            return Ok(true);
        }
        // Git's default history simplification drops a commit that is TREESAME to *any* parent.
        // For merges that is not necessarily the first parent, so check every one.
        let parent_trees = commit
            .parents
            .iter()
            .map(|parent| self.parent_tree(*parent))
            .collect::<Result<Vec<_>>>()?;
        for parent_tree in parent_trees {
            if parent_tree == commit.tree || self.tree_same(commit.tree, parent_tree)? {
                return Ok(false);
            }
        }
        Ok(!commit.parents.is_empty() || !self.tree_same_empty(commit.tree)?)
    }

    fn parent_tree_for_diff(&mut self, commit: &Commit) -> Result<GitOid> {
        match commit.parents.first() {
            Some(parent) => self.parent_tree(*parent),
            None => GitOid::from_hex(EMPTY_TREE.as_bytes()),
        }
    }

    fn diff_sections(
        &mut self,
        commit: &Commit,
        query: &LogQuery,
        graph_width: Option<usize>,
    ) -> Result<Vec<u8>> {
        if !(query.stat
            || query.patch
            || query.name_only
            || query.name_status
            || query.numstat
            || query.raw)
        {
            return Ok(Vec::new());
        }
        if commit.parents.len() > 1 && !query.first_parent {
            return Ok(Vec::new());
        }
        let old_tree = self.parent_tree_for_diff(commit)?;
        let format = if query.raw {
            DiffFormat::Raw
        } else if query.name_status {
            DiffFormat::NameStatus
        } else if query.name_only {
            DiffFormat::NameOnly
        } else if query.numstat {
            DiffFormat::Numstat
        } else {
            DiffFormat::Patch
        };
        let names = format != DiffFormat::Patch;
        let base = DiffOptions {
            stat: false,
            patch: false,
            format,
            stat_width: query.stat_width.saturating_sub(graph_width.unwrap_or(0)),
            ..self.diff_options
        };
        if names {
            return diff::diff_tree_pair_with_reader(
                self.repo,
                self.reader,
                old_tree,
                commit.tree,
                self.specs,
                &mut self.attributes,
                &base,
            );
        }
        let mut out = Vec::new();
        if query.stat && query.patch {
            // Git separates a combined stat+patch block from the commit message with `---`.
            out.extend_from_slice(b"---\n");
        }
        if query.stat {
            let options = DiffOptions { stat: true, ..base };
            out.extend_from_slice(&diff::diff_tree_pair_with_reader(
                self.repo,
                self.reader,
                old_tree,
                commit.tree,
                self.specs,
                &mut self.attributes,
                &options,
            )?);
        }
        if query.patch {
            let options = DiffOptions {
                patch: true,
                ..base
            };
            let patch = diff::diff_tree_pair_with_reader(
                self.repo,
                self.reader,
                old_tree,
                commit.tree,
                self.specs,
                &mut self.attributes,
                &options,
            )?;
            if !out.is_empty() && !patch.is_empty() {
                out.push(b'\n');
            }
            out.extend_from_slice(&patch);
        }
        Ok(out)
    }

    fn collect(
        &mut self,
        tips: &[GitOid],
        excludes: &HashSet<GitOid>,
        since: Option<i64>,
        until: Option<i64>,
        matcher: &Matcher,
        query: &LogQuery,
    ) -> Result<Vec<LogEntry>> {
        let mut seen = HashSet::new();
        let mut stack = tips.to_vec();
        let mut reachable = Vec::new();
        while let Some(oid) = stack.pop() {
            if excludes.contains(&oid) || !seen.insert(oid) {
                continue;
            }
            let entry = self.entry(oid)?;
            if let Some(since) = since
                && commit_timestamp(&entry.commit) < since
            {
                continue;
            }
            for parent in &entry.follow {
                if !excludes.contains(parent) {
                    stack.push(*parent);
                }
            }
            reachable.push(oid);
        }

        let interesting: HashSet<GitOid> = reachable
            .iter()
            .copied()
            .filter(|oid| {
                let Some(entry) = self.cache.get(oid) else {
                    return false;
                };
                !entry.treesame
                    && matcher.matches(&entry.commit)
                    && until.is_none_or(|until| commit_timestamp(&entry.commit) <= until)
            })
            .collect();

        let ordered = if query.graph || query.topo_order || query.date_order {
            self.topo_order(&reachable, tips, query)?
        } else {
            self.date_order(&reachable, tips)?
        };

        let mut shown: Vec<LogEntry> = Vec::new();
        for oid in ordered {
            if !interesting.contains(&oid) {
                continue;
            }
            let entry = self.cache.get(&oid).expect("reachable cache entry");
            shown.push(LogEntry {
                oid,
                commit: entry.commit.clone(),
                reflog: None,
            });
        }
        if query.graph {
            // Attach rewritten parents used by the graph renderer.
            self.graph_parents = Some(self.compute_graph_parents(&reachable, &interesting));
        }
        Ok(shown)
    }

    fn date_order(&mut self, reachable: &[GitOid], tips: &[GitOid]) -> Result<Vec<GitOid>> {
        let reachable: HashSet<GitOid> = reachable.iter().copied().collect();
        let mut heap = BinaryHeap::new();
        for &tip in tips {
            if reachable.contains(&tip) {
                let entry = self.cache.get(&tip).expect("tip cache entry");
                heap.push(QueueKey::new(commit_timestamp(&entry.commit), 0, tip));
            }
        }
        let mut order = Vec::with_capacity(reachable.len());
        let mut seen = HashSet::new();
        let mut sequence = 0_u64;
        while let Some(key) = heap.pop() {
            let oid = key.oid;
            if !seen.insert(oid) {
                continue;
            }
            let entry = self.cache.get(&oid).expect("queued cache entry");
            let follow = entry.follow.clone();
            order.push(oid);
            for parent in follow {
                if reachable.contains(&parent) && !seen.contains(&parent) {
                    let parent_entry = self.cache.get(&parent).expect("reachable cache entry");
                    sequence += 1;
                    heap.push(QueueKey::new(
                        commit_timestamp(&parent_entry.commit),
                        sequence,
                        parent,
                    ));
                }
            }
        }
        if order.len() != reachable.len() {
            // Reachability was computed with the same parent edges, so this only happens on a
            // corrupt cycle.
            return Err(Error::CorruptObject(
                "cycle in commit parent graph".to_owned(),
            ));
        }
        Ok(order)
    }

    #[allow(clippy::too_many_lines)]
    fn topo_order(
        &mut self,
        reachable: &[GitOid],
        tips: &[GitOid],
        query: &LogQuery,
    ) -> Result<Vec<GitOid>> {
        let reachable_set: HashSet<GitOid> = reachable.iter().copied().collect();
        let mut children: HashMap<GitOid, usize> = HashMap::new();
        for &oid in reachable {
            let entry = self.cache.get(&oid).expect("reachable cache entry");
            for parent in &entry.follow {
                if reachable_set.contains(parent) {
                    *children.entry(*parent).or_insert(0) += 1;
                }
            }
        }
        let mut seeds = Vec::new();
        for &tip in tips {
            if reachable_set.contains(&tip) && !seeds.contains(&tip) {
                seeds.push(tip);
            }
        }
        for &oid in reachable {
            if !seeds.contains(&oid) {
                seeds.push(oid);
            }
        }
        seeds.retain(|oid| children.get(oid).copied().unwrap_or(0) == 0);
        seeds.sort_by(|left, right| {
            let left_date = self
                .cache
                .get(left)
                .map_or(0, |entry| commit_timestamp(&entry.commit));
            let right_date = self
                .cache
                .get(right)
                .map_or(0, |entry| commit_timestamp(&entry.commit));
            right_date.cmp(&left_date).then_with(|| left.cmp(right))
        });

        let mut order = Vec::with_capacity(reachable.len());
        let mut emitted = HashSet::new();

        if query.date_order {
            let mut heap = BinaryHeap::new();
            let mut sequence = 0_u64;
            for oid in seeds {
                if let Some(entry) = self.cache.get(&oid) {
                    sequence += 1;
                    heap.push(QueueKey::new(
                        commit_timestamp(&entry.commit),
                        sequence,
                        oid,
                    ));
                }
            }
            while let Some(key) = heap.pop() {
                let oid = key.oid;
                if !emitted.insert(oid) {
                    continue;
                }
                let follow = self
                    .cache
                    .get(&oid)
                    .expect("queued cache entry")
                    .follow
                    .clone();
                order.push(oid);
                for parent in follow {
                    if !reachable_set.contains(&parent) {
                        continue;
                    }
                    let count = children.get_mut(&parent).expect("parent counted");
                    *count -= 1;
                    if *count == 0 {
                        let entry = self.cache.get(&parent).expect("parent cache entry");
                        sequence += 1;
                        heap.push(QueueKey::new(
                            commit_timestamp(&entry.commit),
                            sequence,
                            parent,
                        ));
                    }
                }
            }
        } else {
            // Git's plain --topo-order (and --graph) uses a LIFO queue. Pushing parents in
            // revision order makes later parents surface first, which is what its ASCII graph
            // column ordering expects.
            let mut stack = seeds;
            stack.reverse();
            while let Some(oid) = stack.pop() {
                if !emitted.insert(oid) {
                    continue;
                }
                let follow = self
                    .cache
                    .get(&oid)
                    .expect("queued cache entry")
                    .follow
                    .clone();
                order.push(oid);
                for parent in follow {
                    if !reachable_set.contains(&parent) {
                        continue;
                    }
                    let count = children.get_mut(&parent).expect("parent counted");
                    *count -= 1;
                    if *count == 0 {
                        stack.push(parent);
                    }
                }
            }
        }
        if order.len() != reachable.len() {
            return Err(Error::CorruptObject(
                "cycle in commit parent graph".to_owned(),
            ));
        }
        Ok(order)
    }

    fn compute_graph_parents(
        &mut self,
        reachable: &[GitOid],
        interesting: &HashSet<GitOid>,
    ) -> HashMap<GitOid, Vec<GitOid>> {
        let reachable: HashSet<GitOid> = reachable.iter().copied().collect();
        let mut result = HashMap::new();
        for oid in &reachable {
            if !interesting.contains(oid) {
                result.insert(*oid, Vec::new());
                continue;
            }
            let follow = self
                .cache
                .get(oid)
                .map(|entry| entry.follow.clone())
                .unwrap_or_default();
            let mut parents = Vec::new();
            let mut seen = HashSet::new();
            for parent in follow {
                if reachable.contains(&parent) {
                    self.flatten_graph_parent(
                        parent,
                        interesting,
                        &reachable,
                        &mut seen,
                        &mut parents,
                    );
                }
            }
            result.insert(*oid, parents);
        }
        result
    }

    fn flatten_graph_parent(
        &self,
        oid: GitOid,
        interesting: &HashSet<GitOid>,
        reachable: &HashSet<GitOid>,
        seen: &mut HashSet<GitOid>,
        out: &mut Vec<GitOid>,
    ) {
        if interesting.contains(&oid) {
            if seen.insert(oid) {
                out.push(oid);
            }
            return;
        }
        if !seen.insert(oid) {
            return;
        }
        let Some(entry) = self.cache.get(&oid) else {
            return;
        };
        for parent in &entry.follow {
            if reachable.contains(parent) {
                self.flatten_graph_parent(*parent, interesting, reachable, seen, out);
            }
        }
    }
}

// The graph parent map is attached by `collect`; keeping it on the engine avoids threading it
// through every formatting function.
impl Engine<'_> {
    fn graph_parents(&self) -> &HashMap<GitOid, Vec<GitOid>> {
        self.graph_parents
            .as_ref()
            .expect("graph parents computed before graph rendering")
    }
}

struct QueueKey {
    timestamp: i64,
    sequence: Reverse<u64>,
    oid: GitOid,
}

impl QueueKey {
    fn new(timestamp: i64, sequence: u64, oid: GitOid) -> Self {
        Self {
            timestamp,
            sequence: Reverse(sequence),
            oid,
        }
    }
}

impl PartialEq for QueueKey {
    fn eq(&self, other: &Self) -> bool {
        self.timestamp == other.timestamp
            && self.sequence == other.sequence
            && self.oid == other.oid
    }
}

impl Eq for QueueKey {}

impl PartialOrd for QueueKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.timestamp
            .cmp(&other.timestamp)
            .then_with(|| self.sequence.cmp(&other.sequence))
            .then_with(|| self.oid.cmp(&other.oid))
    }
}

struct Matcher {
    author: Vec<Regex>,
    committer: Vec<Regex>,
    grep: Vec<Regex>,
    grep_reflog: Vec<Regex>,
    all_match: bool,
    merges: bool,
    no_merges: bool,
}

impl Matcher {
    fn new(query: &LogQuery) -> Result<Self> {
        let compile = |patterns: &[String]| -> Result<Vec<Regex>> {
            patterns
                .iter()
                .map(|pattern| {
                    regex::bytes::RegexBuilder::new(pattern)
                        .case_insensitive(query.ignore_case)
                        .build()
                        .map_err(|error| {
                            Error::UnsupportedRepository(format!(
                                "invalid regular expression {pattern:?}: {error}"
                            ))
                        })
                })
                .collect()
        };
        Ok(Self {
            author: compile(&query.author)?,
            committer: compile(&query.committer)?,
            grep: compile(&query.grep)?,
            grep_reflog: compile(&query.grep_reflog)?,
            all_match: query.all_match,
            merges: query.merges,
            no_merges: query.no_merges,
        })
    }

    fn matches_reflog(&self, commit: &Commit, message: &[u8]) -> bool {
        if !self.matches(commit) {
            return false;
        }
        if self.grep_reflog.is_empty() {
            return true;
        }
        if self.all_match {
            self.grep_reflog.iter().all(|regex| regex.is_match(message))
        } else {
            self.grep_reflog.iter().any(|regex| regex.is_match(message))
        }
    }

    fn matches(&self, commit: &Commit) -> bool {
        if self.merges && commit.parents.len() < 2 {
            return false;
        }
        if self.no_merges && commit.parents.len() > 1 {
            return false;
        }
        let author = identity_bytes(&commit.author);
        let committer = identity_bytes(&commit.committer);
        let author_ok = self.author.is_empty()
            || self
                .author
                .iter()
                .any(|regex| regex.is_match(author.as_slice()));
        let committer_ok = self.committer.is_empty()
            || self
                .committer
                .iter()
                .any(|regex| regex.is_match(committer.as_slice()));
        if !author_ok || !committer_ok {
            return false;
        }
        if self.grep.is_empty() {
            return true;
        }
        if self.all_match {
            self.grep
                .iter()
                .all(|regex| regex.is_match(commit.message.as_slice()))
        } else {
            self.grep
                .iter()
                .any(|regex| regex.is_match(commit.message.as_slice()))
        }
    }
}

fn identity_bytes(signature: &Signature) -> BString {
    let mut out = Vec::with_capacity(signature.name.len() + signature.email.len() + 3);
    out.extend_from_slice(signature.name.as_slice());
    out.extend_from_slice(b" <");
    out.extend_from_slice(signature.email.as_slice());
    out.push(b'>');
    BString::from(out)
}

fn commit_timestamp(commit: &Commit) -> i64 {
    commit.committer.timestamp
}

fn collect_tips(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    query: &LogQuery,
) -> Result<Vec<GitOid>> {
    let revisions: Vec<&str> = query.revisions.iter().map(String::as_str).collect();
    let mut set = refs::resolve_revision_set(repo, &revisions)?;
    let mut tips = Vec::new();
    for oid in set.include.drain(..) {
        tips.push(refs::peel_to_commit(reader, oid)?);
    }
    let mut seen = HashSet::new();
    tips.retain(|oid| seen.insert(*oid));
    if query.selects_refs() {
        let mut prefixes = Vec::new();
        if query.all {
            prefixes.push(&b"refs/"[..]);
            if let Ok(head) = refs::resolve_revision_oid_with_reader(repo, reader, "HEAD", true) {
                tips.push(head);
            }
        } else {
            if query.branches {
                prefixes.push(&b"refs/heads/"[..]);
            }
            if query.tags {
                prefixes.push(&b"refs/tags/"[..]);
            }
            if query.remotes {
                prefixes.push(&b"refs/remotes/"[..]);
            }
        }
        for prefix in prefixes {
            for (_, oid) in refs::read_refs_with_prefix(repo, prefix)? {
                if let Ok(commit) = refs::peel_to_commit(reader, oid)
                    && seen.insert(commit)
                {
                    tips.push(commit);
                }
            }
        }
    } else if query.revisions.is_empty() {
        let head = refs::resolve_revision_oid_with_reader(repo, reader, "HEAD", true)?;
        if seen.insert(head) {
            tips.push(head);
        }
    }
    Ok(tips)
}

fn query_excludes(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    query: &LogQuery,
    shallow: &BTreeSet<GitOid>,
) -> Result<HashSet<GitOid>> {
    let revisions: Vec<&str> = query.revisions.iter().map(String::as_str).collect();
    let set = refs::resolve_revision_set(repo, &revisions)?;
    let mut excludes = HashSet::new();
    let mut stack = Vec::new();
    for oid in set.exclude {
        stack.push(refs::peel_to_commit(reader, oid)?);
    }
    while let Some(oid) = stack.pop() {
        if !excludes.insert(oid) {
            continue;
        }
        let raw = reader.read(oid)?;
        if raw.kind != ObjectKind::Commit {
            return Err(Error::CorruptObject(format!(
                "object {oid} is {}, expected commit",
                raw.kind
            )));
        }
        let commit = Commit::parse(&raw.data)?;
        let parents = crate::shallow::effective_parents(oid, &commit, shallow);
        if query.first_parent {
            stack.extend(parents.iter().copied().take(1));
        } else {
            stack.extend(parents.iter().copied());
        }
    }
    Ok(excludes)
}

#[allow(clippy::too_many_arguments)]
fn stream_entries<W: Write>(
    out: &mut W,
    engine: &mut Engine<'_>,
    tips: Vec<GitOid>,
    excludes: &HashSet<GitOid>,
    since: Option<i64>,
    until: Option<i64>,
    matcher: &Matcher,
    query: &LogQuery,
    decorations: &Decorations,
    decorate_mode: Decorate,
) -> Result<()> {
    let mut heap = BinaryHeap::new();
    let mut sequence = 0_u64;
    for tip in tips {
        if excludes.contains(&tip) {
            continue;
        }
        let entry = engine.entry(tip)?;
        heap.push(QueueKey::new(
            commit_timestamp(&entry.commit),
            sequence,
            tip,
        ));
        sequence += 1;
    }
    let mut seen = HashSet::new();
    let mut skipped = 0_usize;
    let mut shown = 0_usize;
    let mut rendered_any = false;
    while let Some(key) = heap.pop() {
        let oid = key.oid;
        if !seen.insert(oid) || excludes.contains(&oid) {
            continue;
        }
        let entry = engine.entry(oid)?;
        if let Some(since) = since
            && commit_timestamp(&entry.commit) < since
        {
            continue;
        }
        let follow = entry.follow.clone();
        let timestamp = commit_timestamp(&entry.commit);
        for parent in follow {
            if excludes.contains(&parent) || seen.contains(&parent) {
                continue;
            }
            let parent_entry = engine.entry(parent)?;
            heap.push(QueueKey::new(
                commit_timestamp(&parent_entry.commit),
                sequence,
                parent,
            ));
            sequence += 1;
        }
        let visible = !entry.treesame
            && matcher.matches(&entry.commit)
            && until.is_none_or(|until| timestamp <= until);
        if !visible {
            continue;
        }
        if skipped < query.skip {
            skipped += 1;
            continue;
        }
        let entry = LogEntry {
            oid,
            commit: entry.commit.clone(),
            reflog: None,
        };
        write_one(
            out,
            engine,
            &entry,
            query,
            decorations,
            decorate_mode,
            rendered_any,
        )?;
        rendered_any = true;
        shown += 1;
        if query.max_count.is_some_and(|limit| shown >= limit) {
            break;
        }
    }
    Ok(())
}

fn write_entries<W: Write>(
    out: &mut W,
    engine: &mut Engine<'_>,
    entries: &[LogEntry],
    query: &LogQuery,
    decorations: &Decorations,
    decorate_mode: Decorate,
) -> Result<()> {
    for (index, entry) in entries.iter().enumerate() {
        write_one(
            out,
            engine,
            entry,
            query,
            decorations,
            decorate_mode,
            index != 0,
        )?;
    }
    Ok(())
}

fn write_graph_entries<W: Write>(
    out: &mut W,
    engine: &mut Engine<'_>,
    entries: &[LogEntry],
    query: &LogQuery,
    decorations: &Decorations,
    decorate_mode: Decorate,
) -> Result<()> {
    let mut graph = graph::Graph::with_colors(
        query
            .palette
            .as_ref()
            .map(|palette| palette.graph_colors.clone())
            .unwrap_or_default(),
    );
    let mut previous_missing_newline = false;
    for (index, entry) in entries.iter().enumerate() {
        let parents = engine
            .graph_parents()
            .get(&entry.oid)
            .cloned()
            .unwrap_or_default();
        graph.update(entry.oid, &parents);
        if index != 0 && graph_separator_needed(query, previous_missing_newline) {
            // Git emits the between-commit graph padding after updating the graph for the next
            // commit, so the separator uses that commit's column layout and width.
            if !previous_missing_newline {
                let prefix = graph.padding_line();
                out.write_all(&prefix)?;
            }
            out.write_all(b"\n")?;
        }
        let (text, sections, separator) = render_commit_parts(
            engine,
            entry,
            query,
            decorations,
            decorate_mode,
            Some(graph.width()),
        )?;
        write_graph_text(out, &mut graph, &text)?;
        if !sections.is_empty() {
            if separator {
                let prefix = graph.padding_line();
                out.write_all(&prefix)?;
                out.write_all(b"\n")?;
            }
            for line in sections.split_inclusive(|&byte| byte == b'\n') {
                let prefix = graph.padding_line();
                out.write_all(&prefix)?;
                out.write_all(line)?;
            }
        }
        previous_missing_newline = !text.ends_with(b"\n");
    }
    Ok(())
}

fn graph_separator_needed(query: &LogQuery, _previous_missing_newline: bool) -> bool {
    matches!(
        query.format,
        LogFormat::Medium | LogFormat::Short | LogFormat::Full | LogFormat::Fuller | LogFormat::Raw
    ) || matches!(
        &query.format,
        LogFormat::Pretty {
            separator: true,
            ..
        }
    )
}

fn write_graph_text<W: Write>(out: &mut W, graph: &mut graph::Graph, text: &[u8]) -> Result<()> {
    let mut first = true;
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        if first {
            let mut pending = Vec::new();
            let prefix = graph.show_until_commit(&mut pending);
            out.write_all(&pending)?;
            out.write_all(&prefix)?;
            out.write_all(line)?;
            first = false;
        } else {
            let prefix = graph.padding_line();
            out.write_all(&prefix)?;
            out.write_all(line)?;
        }
    }
    if text.is_empty() {
        let mut pending = Vec::new();
        let prefix = graph.show_until_commit(&mut pending);
        out.write_all(&pending)?;
        out.write_all(&prefix)?;
    }
    if !graph.is_finished() {
        let terminated = text.ends_with(b"\n");
        if !terminated {
            out.write_all(b"\n")?;
        }
        let mut pending = Vec::new();
        graph.show_remainder(&mut pending);
        out.write_all(&pending)?;
        if terminated {
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn write_one<W: Write>(
    out: &mut W,
    engine: &mut Engine<'_>,
    entry: &LogEntry,
    query: &LogQuery,
    decorations: &Decorations,
    decorate_mode: Decorate,
    previous: bool,
) -> Result<()> {
    let rendered = render_commit(engine, entry, query, decorations, decorate_mode, None)?;
    let multiline = matches!(
        query.format,
        LogFormat::Medium | LogFormat::Short | LogFormat::Full | LogFormat::Fuller | LogFormat::Raw
    );
    let separator = matches!(
        &query.format,
        LogFormat::Pretty {
            separator: true,
            ..
        }
    );
    if previous && (multiline || separator) {
        out.write_all(b"\n")?;
    }
    out.write_all(&rendered)?;
    Ok(())
}

#[allow(clippy::too_many_lines)] // One arm per Git pretty format keeps the layouts auditable.
fn render_commit_parts(
    engine: &mut Engine<'_>,
    entry: &LogEntry,
    query: &LogQuery,
    decorations: &Decorations,
    decorate_mode: Decorate,
    graph_width: Option<usize>,
) -> Result<(Vec<u8>, Vec<u8>, bool)> {
    let raw_decoration = decorations.for_commit(entry.oid);
    let decoration: &[DecoPart] = if decorate_mode == Decorate::None {
        &[]
    } else {
        raw_decoration
    };
    let mut out = Vec::new();
    match &query.format {
        LogFormat::Oneline => {
            let hex = if query.oneline_full {
                entry.oid.to_hex()
            } else {
                short_hex(entry.oid, query.abbrev)
            };
            append_colored(
                &mut out,
                query.palette.as_ref().map(|p| p.diff_commit.as_slice()),
                hex.as_bytes(),
            );
            append_paren_decoration(&mut out, decoration, query.palette.as_ref());
            out.push(b' ');
            append_oneline_tail(&mut out, entry, query);
            out.push(b'\n');
        }
        LogFormat::OnelinePretty => {
            let hex = if query.abbrev_header {
                short_hex(entry.oid, query.abbrev)
            } else {
                entry.oid.to_hex()
            };
            append_colored(
                &mut out,
                query.palette.as_ref().map(|p| p.diff_commit.as_slice()),
                hex.as_bytes(),
            );
            append_paren_decoration(&mut out, decoration, query.palette.as_ref());
            out.push(b' ');
            append_oneline_tail(&mut out, entry, query);
            out.push(b'\n');
        }
        LogFormat::Short => {
            append_commit_line(&mut out, entry, query, decoration, query.palette.as_ref());
            append_reflog_lines(&mut out, entry, query);
            append_merge_line(&mut out, entry, query);
            out.extend_from_slice(b"Author: ");
            out.extend_from_slice(entry.commit.author.name.as_slice());
            out.extend_from_slice(b" <");
            out.extend_from_slice(entry.commit.author.email.as_slice());
            out.extend_from_slice(b">\n\n");
            append_pretty_message(&mut out, &subject(entry.commit.message.as_slice()));
        }
        LogFormat::Medium => {
            append_commit_line(&mut out, entry, query, decoration, query.palette.as_ref());
            append_reflog_lines(&mut out, entry, query);
            append_merge_line(&mut out, entry, query);
            out.extend_from_slice(b"Author: ");
            out.extend_from_slice(entry.commit.author.name.as_slice());
            out.extend_from_slice(b" <");
            out.extend_from_slice(entry.commit.author.email.as_slice());
            out.extend_from_slice(b">\nDate:   ");
            out.extend_from_slice(format_date(&entry.commit.author, query.date).as_bytes());
            out.extend_from_slice(b"\n\n");
            append_pretty_message(&mut out, entry.commit.message.as_slice());
        }
        LogFormat::Full => {
            append_commit_line(&mut out, entry, query, decoration, query.palette.as_ref());
            append_reflog_lines(&mut out, entry, query);
            append_merge_line(&mut out, entry, query);
            out.extend_from_slice(b"Author: ");
            append_identity(&mut out, &entry.commit.author);
            out.extend_from_slice(b"\nCommit: ");
            append_identity(&mut out, &entry.commit.committer);
            out.extend_from_slice(b"\n\n");
            append_pretty_message(&mut out, entry.commit.message.as_slice());
        }
        LogFormat::Fuller => {
            append_commit_line(&mut out, entry, query, decoration, query.palette.as_ref());
            append_reflog_lines(&mut out, entry, query);
            append_merge_line(&mut out, entry, query);
            out.extend_from_slice(b"Author:     ");
            append_identity(&mut out, &entry.commit.author);
            out.extend_from_slice(b"\nAuthorDate: ");
            out.extend_from_slice(format_date(&entry.commit.author, query.date).as_bytes());
            out.extend_from_slice(b"\nCommit:     ");
            append_identity(&mut out, &entry.commit.committer);
            out.extend_from_slice(b"\nCommitDate: ");
            out.extend_from_slice(format_date(&entry.commit.committer, query.date).as_bytes());
            out.extend_from_slice(b"\n\n");
            append_pretty_message(&mut out, entry.commit.message.as_slice());
        }
        LogFormat::Raw => {
            let mut line = b"commit ".to_vec();
            line.extend_from_slice(entry.oid.to_hex().as_bytes());
            append_colored(
                &mut out,
                query.palette.as_ref().map(|p| p.diff_commit.as_slice()),
                &line,
            );
            out.push(b'\n');
            append_reflog_lines(&mut out, entry, query);
            out.extend_from_slice(b"tree ");
            out.extend_from_slice(entry.commit.tree.to_hex().as_bytes());
            out.push(b'\n');
            for parent in &entry.commit.parents {
                out.extend_from_slice(b"parent ");
                out.extend_from_slice(parent.to_hex().as_bytes());
                out.push(b'\n');
            }
            out.extend_from_slice(b"author ");
            append_raw_signature(&mut out, &entry.commit.author);
            out.extend_from_slice(b"\ncommitter ");
            append_raw_signature(&mut out, &entry.commit.committer);
            out.extend_from_slice(b"\n\n");
            append_message(&mut out, entry.commit.message.as_slice());
        }
        LogFormat::Pretty {
            template,
            separator,
        } => {
            expand_template(
                &mut out,
                template,
                entry,
                query,
                raw_decoration,
                &engine.mailmap,
            );
            if !separator && !template.is_empty() {
                out.push(b'\n');
            }
        }
    }

    let sections = engine.diff_sections(&entry.commit, query, graph_width)?;
    Ok((
        out,
        sections,
        !(matches!(query.format, LogFormat::Oneline | LogFormat::OnelinePretty)
            || query.stat && query.patch),
    ))
}

fn render_commit(
    engine: &mut Engine<'_>,
    entry: &LogEntry,
    query: &LogQuery,
    decorations: &Decorations,
    decorate_mode: Decorate,
    graph_width: Option<usize>,
) -> Result<Vec<u8>> {
    let (mut out, sections, separator) = render_commit_parts(
        engine,
        entry,
        query,
        decorations,
        decorate_mode,
        graph_width,
    )?;
    if !sections.is_empty() {
        if separator {
            out.push(b'\n');
        }
        out.extend_from_slice(&sections);
    }
    Ok(out)
}

fn append_commit_line(
    out: &mut Vec<u8>,
    entry: &LogEntry,
    query: &LogQuery,
    decoration: &[DecoPart],
    palette: Option<&crate::color::Palette>,
) {
    let mut line = b"commit ".to_vec();
    if query.abbrev_header {
        line.extend_from_slice(short_hex(entry.oid, query.abbrev).as_bytes());
    } else {
        line.extend_from_slice(entry.oid.to_hex().as_bytes());
    }
    append_colored(out, palette.map(|p| p.diff_commit.as_slice()), &line);
    append_paren_decoration(out, decoration, palette);
    out.push(b'\n');
}

fn append_oneline_tail(out: &mut Vec<u8>, entry: &LogEntry, query: &LogQuery) {
    if let Some(reflog) = &entry.reflog {
        out.extend_from_slice(&reflog_selector(reflog, query, false));
        out.extend_from_slice(b": ");
        out.extend_from_slice(&reflog.entry.message);
    } else {
        out.extend_from_slice(&subject(entry.commit.message.as_slice()));
    }
}

fn append_reflog_lines(out: &mut Vec<u8>, entry: &LogEntry, query: &LogQuery) {
    let Some(reflog) = &entry.reflog else {
        return;
    };
    out.extend_from_slice(b"Reflog: ");
    out.extend_from_slice(&reflog_selector(reflog, query, false));
    out.extend_from_slice(b" (");
    out.extend_from_slice(&reflog.entry.name);
    out.extend_from_slice(b" <");
    out.extend_from_slice(&reflog.entry.email);
    out.extend_from_slice(b">)\nReflog message: ");
    out.extend_from_slice(&reflog.entry.message);
    out.push(b'\n');
}

fn shorten_reflog_name(full: &[u8]) -> &[u8] {
    full.strip_prefix(b"refs/heads/")
        .or_else(|| full.strip_prefix(b"refs/tags/"))
        .or_else(|| full.strip_prefix(b"refs/remotes/"))
        .or_else(|| full.strip_prefix(b"refs/"))
        .unwrap_or(full)
}

fn reflog_selector(reflog: &ReflogInfo, query: &LogQuery, shorten: bool) -> Vec<u8> {
    let full: &[u8] = reflog.ref_name.as_slice();
    let name: &[u8] = if shorten {
        shorten_reflog_name(full)
    } else {
        full
    };
    let mut out = name.to_vec();
    out.extend_from_slice(b"@{");
    if reflog.date_selector || query.date_explicit {
        out.extend_from_slice(format_reflog_date(reflog, query.date).as_bytes());
    } else {
        out.extend_from_slice(reflog.index.to_string().as_bytes());
    }
    out.push(b'}');
    out
}

fn format_reflog_date(reflog: &ReflogInfo, mode: DateMode) -> String {
    let signature = Signature {
        name: reflog.entry.name.clone(),
        email: reflog.entry.email.clone(),
        timestamp: reflog.entry.timestamp,
        timezone_offset_minutes: reflog.entry.timezone_offset_minutes,
    };
    format_date(&signature, mode)
}

fn append_merge_line(out: &mut Vec<u8>, entry: &LogEntry, query: &LogQuery) {
    if entry.commit.parents.len() < 2 {
        return;
    }
    out.extend_from_slice(b"Merge:");
    for parent in &entry.commit.parents {
        out.push(b' ');
        out.extend_from_slice(short_hex(*parent, query.abbrev).as_bytes());
    }
    out.push(b'\n');
}

fn append_identity(out: &mut Vec<u8>, signature: &Signature) {
    out.extend_from_slice(signature.name.as_slice());
    out.extend_from_slice(b" <");
    out.extend_from_slice(signature.email.as_slice());
    out.extend_from_slice(b">");
}

fn append_raw_signature(out: &mut Vec<u8>, signature: &Signature) {
    append_identity(out, signature);
    out.push(b' ');
    out.extend_from_slice(signature.timestamp.to_string().as_bytes());
    out.push(b' ');
    let sign = if signature.timezone_offset_minutes < 0 {
        '-'
    } else {
        '+'
    };
    let offset = signature.timezone_offset_minutes.unsigned_abs();
    out.extend_from_slice(format!("{sign}{:02}{:02}", offset / 60, offset % 60).as_bytes());
}

fn append_message(out: &mut Vec<u8>, message: &[u8]) {
    append_indented_lines(out, message, false);
}

/// Render a commit message the way Git's pretty formats (`medium`, `full`, `show`, and friends)
/// do: drop trailing blank lines and expand tabs at eight-column stops relative to the message
/// line, before adding the four-space indent.
pub(crate) fn append_pretty_message(out: &mut Vec<u8>, message: &[u8]) {
    append_indented_lines(out, message, true);
}

fn append_indented_lines(out: &mut Vec<u8>, message: &[u8], expand_tabs: bool) {
    let mut end = message.len();
    while end > 0 && message[end - 1] == b'\n' {
        end -= 1;
    }
    if end == 0 {
        out.push(b'\n');
        return;
    }
    for line in message[..end].split(|&byte| byte == b'\n') {
        out.extend_from_slice(b"    ");
        if expand_tabs {
            let mut column = 0_usize;
            for &byte in line {
                if byte == b'\t' {
                    let spaces = 8 - column % 8;
                    out.extend(std::iter::repeat_n(b' ', spaces));
                    column += spaces;
                } else {
                    out.push(byte);
                    column += 1;
                }
            }
        } else {
            out.extend_from_slice(line);
        }
        out.push(b'\n');
    }
}

fn append_colored(out: &mut Vec<u8>, color: Option<&[u8]>, text: &[u8]) {
    if let Some(color) = color {
        crate::color::Palette::paint(out, color, text);
    } else {
        out.extend_from_slice(text);
    }
}

fn plain_decoration(decoration: &[DecoPart]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in decoration {
        out.extend_from_slice(&part.text);
    }
    out
}

fn append_paren_decoration(
    out: &mut Vec<u8>,
    decoration: &[DecoPart],
    palette: Option<&crate::color::Palette>,
) {
    if decoration.is_empty() {
        return;
    }
    if let Some(palette) = palette {
        crate::color::Palette::paint(out, &palette.diff_commit, b" (");
        for part in decoration {
            let color = match part.kind {
                DecoKind::Head => &palette.decorate_head,
                DecoKind::Branch => &palette.decorate_branch,
                DecoKind::RemoteBranch => &palette.decorate_remote_branch,
                DecoKind::Tag | DecoKind::TagPrefix => &palette.decorate_tag,
                DecoKind::Stash => &palette.decorate_stash,
                DecoKind::Punct | DecoKind::Other => &palette.diff_commit,
            };
            crate::color::Palette::paint(out, color, &part.text);
        }
        crate::color::Palette::paint(out, &palette.diff_commit, b")");
        return;
    }
    out.push(b' ');
    out.push(b'(');
    for part in decoration {
        out.extend_from_slice(&part.text);
    }
    out.push(b')');
}

fn subject(message: &[u8]) -> Vec<u8> {
    let start = message
        .iter()
        .position(|&byte| byte != b'\n')
        .unwrap_or(message.len());
    let rest = &message[start..];
    let end = rest
        .windows(2)
        .position(|window| window == b"\n\n")
        .map_or(rest.len(), |index| index + 1);
    let mut out = Vec::new();
    for (index, line) in rest[..end].split(|&byte| byte == b'\n').enumerate() {
        if index != 0 {
            out.push(b' ');
        }
        out.extend_from_slice(line.strip_suffix(b"\r").unwrap_or(line));
    }
    while out
        .last()
        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
    {
        out.pop();
    }
    out
}

fn body(message: &[u8]) -> &[u8] {
    match message.windows(2).position(|window| window == b"\n\n") {
        Some(index) => &message[index + 2..],
        None => b"",
    }
}

fn short_hex(oid: GitOid, width: usize) -> String {
    let hex = oid.to_hex();
    if width >= hex.len() {
        hex
    } else {
        hex[..width].to_owned()
    }
}

fn format_date(signature: &Signature, mode: DateMode) -> String {
    let time = gix::date::Time::new(
        signature.timestamp,
        i32::from(signature.timezone_offset_minutes) * 60,
    );
    match mode {
        DateMode::Default => time
            .format(gix::date::time::format::DEFAULT)
            .unwrap_or_else(|_| {
                format_git_date(signature.timestamp, signature.timezone_offset_minutes)
            }),
        DateMode::Iso => time
            .format(gix::date::time::format::ISO8601)
            .unwrap_or_else(|_| {
                format_git_date(signature.timestamp, signature.timezone_offset_minutes)
            }),
        DateMode::IsoStrict => {
            let rendered = time
                .format(gix::date::time::format::ISO8601_STRICT)
                .unwrap_or_else(|_| {
                    format_git_date(signature.timestamp, signature.timezone_offset_minutes)
                });
            if signature.timezone_offset_minutes == 0 {
                rendered.replace("+00:00", "Z")
            } else {
                rendered
            }
        }
        DateMode::Relative => relative_date(signature.timestamp),
        DateMode::Local => {
            let offset = local_offset_seconds(signature.timestamp)
                .unwrap_or(i32::from(signature.timezone_offset_minutes) * 60);
            let time = gix::date::Time::new(signature.timestamp, offset);
            time.format(gix::date::time::CustomFormat::new("%a %b %-d %H:%M:%S %Y"))
                .unwrap_or_else(|_| {
                    format_git_date(
                        signature.timestamp,
                        i16::try_from(offset / 60).unwrap_or(signature.timezone_offset_minutes),
                    )
                })
        }
        DateMode::Short => time
            .format(gix::date::time::format::SHORT)
            .unwrap_or_else(|_| {
                format_git_date(signature.timestamp, signature.timezone_offset_minutes)
            }),
        DateMode::Raw => {
            let sign = if signature.timezone_offset_minutes < 0 {
                '-'
            } else {
                '+'
            };
            let offset = signature.timezone_offset_minutes.unsigned_abs();
            format!(
                "{} {sign}{:02}{:02}",
                signature.timestamp,
                offset / 60,
                offset % 60
            )
        }
        DateMode::Unix => signature.timestamp.to_string(),
    }
}

fn local_offset_seconds(timestamp: i64) -> Option<i32> {
    let path = match std::env::var_os("TZ") {
        Some(value) if value.is_empty() => return Some(0),
        Some(value) => {
            let text = value.to_string_lossy();
            let text = text.strip_prefix(':').unwrap_or(&text);
            std::path::PathBuf::from(text)
        }
        None => std::path::PathBuf::from("/etc/localtime"),
    };
    let path = if path.is_absolute() {
        path
    } else {
        std::path::Path::new("/usr/share/zoneinfo").join(path)
    };
    let data = std::fs::read(path).ok()?;
    tzif_offset_seconds(&data, timestamp)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn tzif_offset_seconds(data: &[u8], timestamp: i64) -> Option<i32> {
    if data.len() < 44 || &data[..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let read_header = |start: usize| -> Option<(i64, i64, i64, i64, i64, i64)> {
        let values = data.get(start..start + 24)?;
        let mut counts = [0_i64; 6];
        for (index, slot) in counts.iter_mut().enumerate() {
            let bytes: [u8; 4] = values[index * 4..index * 4 + 4].try_into().ok()?;
            *slot = i64::from(u32::from_be_bytes(bytes));
        }
        Some((
            counts[0], counts[1], counts[2], counts[3], counts[4], counts[5],
        ))
    };
    let (isutcnt, isstdcnt, leapcnt, mut timecnt, mut typecnt, charcnt) = read_header(20)?;
    let mut position = 44_usize;
    let mut time_size = 4_usize;
    if version >= b'2' {
        position = position
            .checked_add(usize::try_from(timecnt * time_size as i64).ok()?)?
            .checked_add(usize::try_from(timecnt).ok()?)?
            .checked_add(usize::try_from(typecnt * 6).ok()?)?
            .checked_add(usize::try_from(charcnt).ok()?)?
            .checked_add(usize::try_from(leapcnt * (time_size as i64 + 4)).ok()?)?
            .checked_add(usize::try_from(isstdcnt + isutcnt).ok()?)?;
        (_, _, _, timecnt, typecnt, _) = read_header(position + 20)?;
        position += 44;
        time_size = 8;
    }
    let transitions_end =
        position.checked_add(usize::try_from(timecnt * time_size as i64).ok()?)?;
    let indexes_end = transitions_end.checked_add(usize::try_from(timecnt).ok()?)?;
    let types_end = indexes_end.checked_add(usize::try_from(typecnt * 6).ok()?)?;
    if types_end > data.len() {
        return None;
    }
    let mut types = Vec::new();
    for index in 0..typecnt as usize {
        let start = indexes_end + index * 6;
        let offset = i32::from_be_bytes(data[start..start + 4].try_into().ok()?);
        let is_dst = data[start + 4] != 0;
        types.push((offset, is_dst));
    }
    let read_transition = |index: usize| -> Option<i64> {
        let start = position + index * time_size;
        if time_size == 8 {
            Some(i64::from_be_bytes(data[start..start + 8].try_into().ok()?))
        } else {
            Some(i64::from(i32::from_be_bytes(
                data[start..start + 4].try_into().ok()?,
            )))
        }
    };
    let mut offset = types
        .iter()
        .find(|(_, is_dst)| !is_dst)
        .or_else(|| types.first())
        .map_or(0, |(offset, _)| *offset);
    for index in 0..timecnt as usize {
        let transition = read_transition(index)?;
        if transition > timestamp {
            break;
        }
        let type_index = usize::from(*data.get(transitions_end + index)?);
        offset = types.get(type_index).map_or(offset, |(offset, _)| *offset);
    }
    Some(offset)
}

fn relative_date(timestamp: i64) -> String {
    let now = test_now()
        .unwrap_or_else(SystemTime::now)
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        });
    if now < timestamp {
        return "in the future".to_owned();
    }
    let mut diff = now - timestamp;
    if diff < 90 {
        return format!("{} ago", count(diff, "second"));
    }
    diff = (diff + 30) / 60;
    if diff < 90 {
        return format!("{} ago", count(diff, "minute"));
    }
    diff = (diff + 30) / 60;
    if diff < 36 {
        return format!("{} ago", count(diff, "hour"));
    }
    diff = (diff + 12) / 24;
    if diff < 14 {
        return format!("{} ago", count(diff, "day"));
    }
    if diff < 70 {
        return format!("{} ago", count((diff + 3) / 7, "week"));
    }
    if diff < 365 {
        return format!("{} ago", count((diff + 15) / 30, "month"));
    }
    if diff < 1825 {
        let total_months = (diff * 12 * 2 + 365) / (365 * 2);
        let years = total_months / 12;
        let months = total_months % 12;
        if months == 0 {
            return format!("{} ago", count(years, "year"));
        }
        return format!("{}, {} ago", count(years, "year"), count(months, "month"));
    }
    format!("{} ago", count((diff + 183) / 365, "year"))
}

fn count(value: i64, unit: &str) -> String {
    if value == 1 {
        format!("{value} {unit}")
    } else {
        format!("{value} {unit}s")
    }
}

#[derive(Default)]
struct Mailmap {
    entries: Vec<MailmapEntry>,
}

struct MailmapEntry {
    proper_name: Option<BString>,
    proper_email: Option<BString>,
    match_name: Option<BString>,
    match_email: BString,
}

impl Mailmap {
    fn load(repo: &LocalRepository) -> Result<Self> {
        let root = crate::paths::CheckedRoot::open(repo.workdir())?;
        let Ok(Some(bytes)) = root.read_file_raw(b".mailmap", 4 * 1024 * 1024) else {
            return Ok(Self::default());
        };
        Ok(Self::parse(&bytes))
    }

    fn parse(bytes: &[u8]) -> Self {
        let mut entries = Vec::new();
        for line in bytes.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let mut pairs = Vec::new();
            let mut rest = line;
            while let Some(open) = rest.find_byte(b'<') {
                let Some(close) = rest[open + 1..].find_byte(b'>') else {
                    break;
                };
                let name = rest[..open].trim();
                pairs.push((
                    (!name.is_empty()).then(|| BString::from(name)),
                    BString::from(&rest[open + 1..open + 1 + close]),
                ));
                rest = &rest[open + close + 2..];
            }
            match pairs.as_slice() {
                [(name, email)] => entries.push(MailmapEntry {
                    proper_name: name.clone(),
                    proper_email: None,
                    match_name: None,
                    match_email: email.clone(),
                }),
                [(proper_name, proper_email), (match_name, match_email)] => {
                    entries.push(MailmapEntry {
                        proper_name: proper_name.clone(),
                        proper_email: Some(proper_email.clone()),
                        match_name: match_name.clone(),
                        match_email: match_email.clone(),
                    });
                }
                _ => {}
            }
        }
        Self { entries }
    }

    fn map(&self, name: &[u8], email: &[u8]) -> (BString, BString) {
        for entry in self.entries.iter().rev() {
            if !entry.match_email.as_slice().eq_ignore_ascii_case(email) {
                continue;
            }
            if entry
                .match_name
                .as_ref()
                .is_some_and(|match_name| match_name.as_slice() != name)
            {
                continue;
            }
            return (
                entry
                    .proper_name
                    .clone()
                    .unwrap_or_else(|| BString::from(name)),
                entry
                    .proper_email
                    .clone()
                    .unwrap_or_else(|| BString::from(email)),
            );
        }
        (BString::from(name), BString::from(email))
    }
}

#[allow(clippy::too_many_lines)]
fn expand_template(
    out: &mut Vec<u8>,
    template: &str,
    entry: &LogEntry,
    query: &LogQuery,
    decoration: &[DecoPart],
    mailmap: &Mailmap,
) {
    let bytes = template.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            out.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        let Some(&code) = bytes.get(index) else {
            out.push(b'%');
            break;
        };
        index += 1;
        match code {
            b'H' => out.extend_from_slice(entry.oid.to_hex().as_bytes()),
            b'h' => out.extend_from_slice(short_hex(entry.oid, query.abbrev).as_bytes()),
            b'T' => out.extend_from_slice(entry.commit.tree.to_hex().as_bytes()),
            b't' => out.extend_from_slice(short_hex(entry.commit.tree, query.abbrev).as_bytes()),
            b'P' => {
                for (position, parent) in entry.commit.parents.iter().enumerate() {
                    if position != 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(parent.to_hex().as_bytes());
                }
            }
            b'p' => {
                for (position, parent) in entry.commit.parents.iter().enumerate() {
                    if position != 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(short_hex(*parent, query.abbrev).as_bytes());
                }
            }
            b'a' => {
                index += 1;
                match bytes.get(index - 1).copied() {
                    Some(b'n') => out.extend_from_slice(entry.commit.author.name.as_slice()),
                    Some(b'e') => out.extend_from_slice(entry.commit.author.email.as_slice()),
                    Some(b'd') => out.extend_from_slice(
                        format_date(&entry.commit.author, query.date).as_bytes(),
                    ),
                    Some(b'r') => out
                        .extend_from_slice(relative_date(entry.commit.author.timestamp).as_bytes()),
                    Some(b't') => {
                        out.extend_from_slice(entry.commit.author.timestamp.to_string().as_bytes());
                    }
                    Some(b'i') => out.extend_from_slice(
                        format_date(&entry.commit.author, DateMode::Iso).as_bytes(),
                    ),
                    Some(b'I') => out.extend_from_slice(
                        format_date(&entry.commit.author, DateMode::IsoStrict).as_bytes(),
                    ),
                    _ => {
                        out.push(b'%');
                        out.push(b'a');
                        index -= 1;
                    }
                }
            }
            b'c' => {
                index += 1;
                match bytes.get(index - 1).copied() {
                    Some(b'n') => out.extend_from_slice(entry.commit.committer.name.as_slice()),
                    Some(b'e') => out.extend_from_slice(entry.commit.committer.email.as_slice()),
                    Some(b'd') => out.extend_from_slice(
                        format_date(&entry.commit.committer, query.date).as_bytes(),
                    ),
                    Some(b'r') => out.extend_from_slice(
                        relative_date(entry.commit.committer.timestamp).as_bytes(),
                    ),
                    Some(b't') => out
                        .extend_from_slice(entry.commit.committer.timestamp.to_string().as_bytes()),
                    Some(b'i') => out.extend_from_slice(
                        format_date(&entry.commit.committer, DateMode::Iso).as_bytes(),
                    ),
                    Some(b'I') => out.extend_from_slice(
                        format_date(&entry.commit.committer, DateMode::IsoStrict).as_bytes(),
                    ),
                    _ => {
                        out.push(b'%');
                        out.push(b'c');
                        index -= 1;
                    }
                }
            }
            b'g' => {
                index += 1;
                match bytes.get(index - 1).copied() {
                    Some(b'd') => {
                        if let Some(reflog) = &entry.reflog {
                            out.extend_from_slice(&reflog_selector(reflog, query, true));
                        }
                    }
                    Some(b'D') => {
                        if let Some(reflog) = &entry.reflog {
                            out.extend_from_slice(&reflog_selector(reflog, query, false));
                        }
                    }
                    Some(b's') => {
                        if let Some(reflog) = &entry.reflog {
                            out.extend_from_slice(&reflog.entry.message);
                        }
                    }
                    Some(b'n') => {
                        if let Some(reflog) = &entry.reflog {
                            out.extend_from_slice(&reflog.entry.name);
                        }
                    }
                    Some(b'e') => {
                        if let Some(reflog) = &entry.reflog {
                            out.extend_from_slice(&reflog.entry.email);
                        }
                    }
                    Some(b'N' | b'E') => {
                        if let Some(reflog) = &entry.reflog {
                            let (name, email) =
                                mailmap.map(&reflog.entry.name, &reflog.entry.email);
                            if bytes.get(index - 1) == Some(&b'N') {
                                out.extend_from_slice(&name);
                            } else {
                                out.extend_from_slice(&email);
                            }
                        }
                    }
                    _ => {
                        out.push(b'%');
                        out.push(b'g');
                        index -= 1;
                    }
                }
            }
            b's' => out.extend_from_slice(&subject(entry.commit.message.as_slice())),
            b'b' => out.extend_from_slice(body(entry.commit.message.as_slice())),
            b'B' => out.extend_from_slice(entry.commit.message.as_slice()),
            b'd' => append_paren_decoration(out, decoration, query.palette.as_ref()),
            b'D' => out.extend_from_slice(&plain_decoration(decoration)),
            b'n' => out.push(b'\n'),
            b'x' => {
                if let Some(hex) = bytes.get(index..index + 2)
                    && let Ok(text) = std::str::from_utf8(hex)
                    && let Ok(value) = u8::from_str_radix(text, 16)
                {
                    out.push(value);
                    index += 2;
                } else {
                    out.push(b'%');
                    out.push(b'x');
                }
            }
            b'%' => out.push(b'%'),
            other => {
                out.push(b'%');
                out.push(other);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoKind {
    Head,
    Branch,
    RemoteBranch,
    Tag,
    TagPrefix,
    Stash,
    Other,
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DecoPart {
    text: Vec<u8>,
    kind: DecoKind,
}

impl DecoPart {
    fn new(text: Vec<u8>, kind: DecoKind) -> Self {
        Self { text, kind }
    }
}

struct Decorations {
    map: HashMap<GitOid, Vec<DecoPart>>,
}

impl Decorations {
    fn collect(repo: &LocalRepository, reader: &mut BoundedReader, mode: Decorate) -> Result<Self> {
        let mut map: HashMap<GitOid, Vec<DecoPart>> = HashMap::new();
        let all = refs::read_refs_with_prefix(repo, b"refs/")?;
        let mut refs_sorted: Vec<_> = all.into_iter().collect();
        refs_sorted.sort_by(|left, right| right.0.cmp(&left.0));

        let raw_head = repo.logical_head_bytes()?;
        let head_target = refs::direct_head_symref(raw_head.as_slice());
        let mut head_label: Option<(GitOid, Vec<DecoPart>)> = None;
        if let Some(target) = head_target.as_ref() {
            let short = target
                .as_slice()
                .strip_prefix(b"refs/")
                .unwrap_or(target.as_slice());
            if let Some((_, oid)) = refs_sorted
                .iter()
                .find(|(name, _)| name.as_slice() == short)
                && let Ok(commit) = refs::peel_to_commit(reader, *oid)
            {
                let mut label = vec![
                    DecoPart::new(b"HEAD".to_vec(), DecoKind::Head),
                    DecoPart::new(b" -> ".to_vec(), DecoKind::Punct),
                ];
                label.extend(decoration_label(target.as_slice(), mode));
                head_label = Some((commit, label));
            }
        } else {
            let raw = raw_head.as_slice();
            let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
            if let Ok(oid) = GitOid::from_hex(trimmed)
                && let Ok(commit) = refs::peel_to_commit(reader, oid)
            {
                head_label = Some((
                    commit,
                    vec![DecoPart::new(b"HEAD".to_vec(), DecoKind::Head)],
                ));
            }
        }

        let mut skipped_head_ref = HashSet::new();
        if let Some(target) = head_target.as_ref() {
            let short = target
                .as_slice()
                .strip_prefix(b"refs/")
                .unwrap_or(target.as_slice());
            skipped_head_ref.insert(short.to_owned());
        }

        for (short, oid) in refs_sorted {
            let full = {
                let mut full = b"refs/".to_vec();
                full.extend_from_slice(short.as_slice());
                full
            };
            let Ok(commit) = refs::peel_to_commit(reader, oid) else {
                continue;
            };
            if skipped_head_ref.contains(short.as_slice()) {
                continue;
            }
            map.entry(commit)
                .or_default()
                .extend(decoration_label(&full, mode));
        }

        let mut result = HashMap::new();
        for (commit, labels) in map {
            result.insert(commit, join_decorations(labels));
        }
        if let Some((commit, label)) = head_label {
            let existing = result.remove(&commit).unwrap_or_default();
            let mut combined = label;
            if !existing.is_empty() {
                combined.push(DecoPart::new(b", ".to_vec(), DecoKind::Punct));
                combined.extend(existing);
            }
            result.insert(commit, combined);
        }
        Ok(Self { map: result })
    }

    fn for_commit(&self, oid: GitOid) -> &[DecoPart] {
        self.map.get(&oid).map_or(&[], Vec::as_slice)
    }
}

fn join_decorations(labels: Vec<DecoPart>) -> Vec<DecoPart> {
    let mut out = Vec::new();
    let mut wrote_ref = false;
    let mut after_tag_prefix = false;
    for label in labels {
        if label.kind == DecoKind::Punct {
            out.push(label);
            after_tag_prefix = false;
            continue;
        }
        if label.kind == DecoKind::TagPrefix {
            if wrote_ref {
                out.push(DecoPart::new(b", ".to_vec(), DecoKind::Punct));
            }
            out.push(label);
            after_tag_prefix = true;
            continue;
        }
        if !after_tag_prefix && wrote_ref {
            out.push(DecoPart::new(b", ".to_vec(), DecoKind::Punct));
        }
        out.push(label);
        wrote_ref = true;
        after_tag_prefix = false;
    }
    out
}

fn decoration_label(full: &[u8], mode: Decorate) -> Vec<DecoPart> {
    let full_mode = mode == Decorate::Full;
    if let Some(name) = full.strip_prefix(b"refs/heads/") {
        let text = if full_mode { full } else { name };
        return vec![DecoPart::new(text.to_vec(), DecoKind::Branch)];
    }
    if let Some(name) = full.strip_prefix(b"refs/tags/") {
        let text = if full_mode { full } else { name };
        return vec![
            DecoPart::new(b"tag: ".to_vec(), DecoKind::TagPrefix),
            DecoPart::new(text.to_vec(), DecoKind::Tag),
        ];
    }
    if let Some(name) = full.strip_prefix(b"refs/remotes/") {
        let text = if full_mode { full } else { name };
        return vec![DecoPart::new(text.to_vec(), DecoKind::RemoteBranch)];
    }
    if full == b"refs/stash" {
        return vec![DecoPart::new(b"stash".to_vec(), DecoKind::Stash)];
    }
    let text = if full_mode {
        full
    } else {
        full.strip_prefix(b"refs/").unwrap_or(full)
    };
    vec![DecoPart::new(text.to_vec(), DecoKind::Other)]
}
