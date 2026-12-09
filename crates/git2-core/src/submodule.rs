//! Native and hybrid `submodule` plumbing (`status`, `summary`, `init`, `sync`, `add`, `update`).
//!
//! Read-only (`status`, `summary`), config (`init`, `sync`), cleanliness validation, and local-path
//! (`file://`, absolute, relative, local path) `add`/`update` run natively in pure Rust with zero
//! `git` subprocesses. Only remote transport (`http://`, `https://`, `ssh://`, `git://`, SCP) in
//! `add`/`update` delegates to Git via `network`. Nested repository contents remain outside
//! recovery views (D029): `git2 undo` restores the superproject only and removes newly created
//! absorbed worktrees while preserving `.git/modules/<name>`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use bstr::{BStr, BString, ByteSlice as _};

use crate::delegate::{self, DelegateOutcome};
use crate::init::probe_filemode;
use crate::network;
use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, RawObject};
use crate::options::{long_option, long_option_takes_next, short_option, short_option_takes_next};
use crate::paths::{CheckedRoot, checked_split};
use crate::plumbing::config_write::{ConfigUpdate, set_config_values_locked};
use crate::plumbing::describe::{DescribeOptions, describe_commit};
use crate::recovery::{ContentId, MAX_CAS_BYTES, MAX_FIELD_BYTES, RecoveryStore};
use crate::refs;
use crate::repository::{LocalRepository, decode_index_in};
use crate::reset::{flatten_tree, serialize_index_for, trim_newline};
use crate::restore;
use crate::retention::MAX_OBJECT_BYTES;
use crate::status::{self, IgnoreMode, StatusOptions, UntrackedMode};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{CreatedKind, CreatedPath, DelegatedExit, Failpoint};
use crate::{Error, Result};

#[derive(Debug, Clone)]
struct SubmoduleEntry {
    name: BString,
    path: BString,
    url: Option<BString>,
    branch: Option<BString>,
}

/// Run read-only `git2 submodule status` natively without spawning `git`.
///
/// # Errors
///
/// Returns an error if `cwd` is not inside a Git repository, an option is unsupported,
/// the index cannot be decoded, or writing to stdout fails.
pub fn status(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut cached = false;
    let mut recursive = false;
    let mut after_barrier = false;
    let mut raw_paths = Vec::new();

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--cached") {
                cached = true;
            } else if long_option(arg, "--recursive") {
                recursive = true;
            } else if long_option(arg, "--quiet") || short_option(arg, b'q') {
                // `--quiet` is accepted by Git as a no-op flag on `status`.
            } else {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `git2 submodule status` option: {}",
                    arg.to_string_lossy()
                )));
            }
            continue;
        }
        raw_paths.push(arg.clone());
    }

    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let cwd_prefix = cwd_prefix_relative_to_workdir(repo.workdir(), cwd);
    let pathspecs = normalize_pathspecs(&cwd_prefix, &raw_paths);

    let mut out = std::io::stdout().lock();
    render_status_repo(
        &repo,
        cached,
        recursive,
        &pathspecs,
        b"",
        &cwd_prefix,
        &mut out,
    )?;
    Ok(0)
}

fn render_status_repo(
    repo: &LocalRepository,
    cached: bool,
    recursive: bool,
    pathspecs: &[BString],
    repo_prefix: &[u8],
    cwd_prefix: &[u8],
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let entries = read_index_gitlink_states(repo)?;
    for (path, state) in entries {
        let full_repo_path = join_display_prefix(repo_prefix, path.as_slice());
        let display_path = strip_cwd_prefix(full_repo_path.as_slice(), cwd_prefix);
        if !matches_any_pathspec(
            pathspecs,
            full_repo_path.as_slice(),
            display_path.as_slice(),
        ) {
            continue;
        }
        match state {
            GitlinkIndexState::Unmerged => {
                writeln!(
                    out,
                    "U{} {}",
                    repo.object_format().zero(),
                    String::from_utf8_lossy(display_path.as_slice())
                )?;
            }
            GitlinkIndexState::Committed(index_oid) => {
                let sub_dir = repo
                    .workdir()
                    .join(Path::new(OsStr::from_bytes(path.as_slice())));
                let initialized = fs::symlink_metadata(sub_dir.join(".git")).is_ok();
                let head_oid = if initialized {
                    status::submodule_head_oid(repo.workdir(), path.as_slice())?
                } else {
                    None
                };
                if let (true, Some(head_oid)) = (initialized, head_oid) {
                    let prefix = if head_oid == index_oid { ' ' } else { '+' };
                    let shown = if cached || head_oid == index_oid {
                        index_oid
                    } else {
                        head_oid
                    };
                    let desc = LocalRepository::discover_allowing_in_progress(&sub_dir)
                        .ok()
                        .and_then(|sub_repo| describe_submodule_head(&sub_repo, shown));
                    if let Some(desc) = desc {
                        writeln!(
                            out,
                            "{prefix}{shown} {} ({desc})",
                            String::from_utf8_lossy(display_path.as_slice())
                        )?;
                    } else {
                        writeln!(
                            out,
                            "{prefix}{shown} {}",
                            String::from_utf8_lossy(display_path.as_slice())
                        )?;
                    }
                    if recursive
                        && let Ok(sub_repo) =
                            LocalRepository::discover_allowing_in_progress(&sub_dir)
                    {
                        render_status_repo(
                            &sub_repo,
                            cached,
                            true,
                            pathspecs,
                            full_repo_path.as_slice(),
                            cwd_prefix,
                            out,
                        )?;
                    }
                } else {
                    writeln!(
                        out,
                        "-{index_oid} {}",
                        String::from_utf8_lossy(display_path.as_slice())
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn describe_submodule_head(sub_repo: &LocalRepository, target: GitOid) -> Option<String> {
    let exact_opts = DescribeOptions {
        all: true,
        tags: true,
        always: false,
        abbrev: Some(7),
        ..Default::default()
    };
    if let Ok(Some(desc)) = describe_commit(sub_repo, target, &exact_opts) {
        return Some(desc);
    }
    let fallback_opts = DescribeOptions {
        all: true,
        tags: true,
        always: true,
        abbrev: Some(7),
        ..Default::default()
    };
    describe_commit(sub_repo, target, &fallback_opts)
        .ok()
        .flatten()
}

/// Run read-only `git2 submodule summary` natively without spawning `git`.
///
/// # Errors
///
/// Returns an error if `cwd` is not inside a Git repository, options or commit revisions are
/// invalid, or writing to stdout fails.
pub fn summary(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut use_cached = false;
    let mut use_files = false;
    let mut summary_limit: Option<usize> = None;
    let mut after_barrier = false;
    let mut positionals: Vec<OsString> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--cached") {
                use_cached = true;
            } else if long_option(arg, "--files") {
                use_files = true;
            } else if long_option(arg, "--for-status") {
                // Compatibility flag accepted by Git's `submodule summary`.
            } else if let Some(rest) = bytes.strip_prefix(b"--summary-limit=") {
                summary_limit = Some(parse_summary_limit(rest)?);
            } else if long_option(arg, "--summary-limit") || short_option(arg, b'n') {
                let Some(next) = args.get(i + 1) else {
                    return Err(Error::UnsupportedRepository(
                        "`submodule summary` limit option requires a number".to_owned(),
                    ));
                };
                summary_limit = Some(parse_summary_limit(next.as_bytes())?);
                i += 2;
                continue;
            } else if let Some(rest) = bytes.strip_prefix(b"-n") {
                summary_limit = Some(parse_summary_limit(rest)?);
            } else {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `git2 submodule summary` option: {}",
                    arg.to_string_lossy()
                )));
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }

    if use_cached && use_files {
        return Err(Error::UnsupportedRepository(
            "--cached and --files cannot be used together in `submodule summary`".to_owned(),
        ));
    }

    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let cwd_prefix = cwd_prefix_relative_to_workdir(repo.workdir(), cwd);

    let mut commit_ref = "HEAD".to_owned();
    let mut raw_paths: Vec<OsString> = Vec::new();
    if let Some(first) = positionals.first() {
        if let Ok(first_str) = std::str::from_utf8(first.as_bytes())
            && !after_barrier
            && !first_str.starts_with('-')
            && !repo
                .workdir()
                .join(Path::new(OsStr::from_bytes(first.as_bytes())))
                .exists()
            && !index_has_gitlink_prefix(&repo, first.as_bytes())?
        {
            first_str.clone_into(&mut commit_ref);
            raw_paths.extend(positionals.into_iter().skip(1));
        } else {
            raw_paths = positionals;
        }
    }
    let pathspecs = normalize_pathspecs(&cwd_prefix, &raw_paths);

    let base_gitlinks = read_commit_gitlinks(&repo, &commit_ref)?;
    let target_gitlinks = read_target_summary_gitlinks(&repo, use_files)?;

    let mut all_paths = BTreeSet::new();
    all_paths.extend(base_gitlinks.keys().cloned());
    all_paths.extend(target_gitlinks.keys().cloned());

    let mut out = std::io::stdout().lock();
    for path in all_paths {
        let display_path = strip_cwd_prefix(path.as_slice(), &cwd_prefix);
        if !matches_any_pathspec(&pathspecs, path.as_slice(), display_path.as_slice()) {
            continue;
        }
        let old_oid = base_gitlinks.get(&path).copied();
        let new_oid = target_gitlinks.get(&path).copied();
        if old_oid == new_oid {
            continue;
        }
        render_single_summary(
            &repo,
            path.as_slice(),
            display_path.as_slice(),
            old_oid,
            new_oid,
            summary_limit,
            &mut out,
        )?;
    }
    Ok(0)
}

fn parse_summary_limit(bytes: &[u8]) -> Result<usize> {
    let s = std::str::from_utf8(bytes).map_err(|_| {
        Error::UnsupportedRepository("summary limit must be a non-negative integer".to_owned())
    })?;
    s.parse::<usize>()
        .map_err(|_| Error::UnsupportedRepository(format!("invalid summary limit: {s}")))
}

fn index_has_gitlink_prefix(repo: &LocalRepository, raw: &[u8]) -> Result<bool> {
    let norm = normalize_target(raw);
    Ok(read_index_gitlink_states(repo)?
        .keys()
        .any(|path| matches_target(norm.as_slice(), path.as_slice())))
}

fn read_commit_gitlinks(repo: &LocalRepository, rev: &str) -> Result<BTreeMap<BString, GitOid>> {
    let oid = match refs::resolve_revision_oid(repo, rev, true) {
        Ok(oid) => oid,
        Err(_) if rev == "HEAD" => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let objects = ObjectStore::open(repo.common_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let commit_bytes = reader.read_expected(oid, ObjectKind::Commit)?;
    let tree_oid = Commit::parse(&commit_bytes)?.tree;
    let mut entries = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    flatten_tree(&mut reader, tree_oid, b"", &mut entries, &mut gitlinks)?;
    Ok(gitlinks)
}

fn read_target_summary_gitlinks(
    repo: &LocalRepository,
    use_files: bool,
) -> Result<BTreeMap<BString, GitOid>> {
    let mut out = BTreeMap::new();
    for (path, state) in read_index_gitlink_states(repo)? {
        let GitlinkIndexState::Committed(index_oid) = state else {
            continue;
        };
        if use_files {
            if let Some(head_oid) = status::submodule_head_oid(repo.workdir(), path.as_slice())? {
                out.insert(path, head_oid);
            } else {
                out.insert(path, index_oid);
            }
        } else {
            out.insert(path, index_oid);
        }
    }
    Ok(out)
}

fn render_single_summary(
    repo: &LocalRepository,
    path: &[u8],
    display_path: &[u8],
    old_oid: Option<GitOid>,
    new_oid: Option<GitOid>,
    summary_limit: Option<usize>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let zero = repo.object_format().zero();
    let prev_hex = old_oid.unwrap_or(zero).to_hex();
    let next_hex = new_oid.unwrap_or(zero).to_hex();
    let prev_abbrev = &prev_hex[..7.min(prev_hex.len())];
    let next_abbrev = &next_hex[..7.min(next_hex.len())];
    let display = String::from_utf8_lossy(display_path);

    if new_oid.is_none() {
        writeln!(out, "* {display} {prev_abbrev}...{next_abbrev}:")?;
        writeln!(out)?;
        return Ok(());
    }

    let Some(mod_dir) = module_git_dir(repo.workdir(), repo.common_dir(), path) else {
        writeln!(out, "* {display} {prev_abbrev}...{next_abbrev}:")?;
        writeln!(out)?;
        return Ok(());
    };
    let Ok(mod_objects) = ObjectStore::open(&mod_dir) else {
        writeln!(out, "* {display} {prev_abbrev}...{next_abbrev}:")?;
        writeln!(out)?;
        return Ok(());
    };
    let mut reader = mod_objects.bounded_reader(MAX_OBJECT_BYTES)?;

    match (old_oid, new_oid) {
        (None, Some(tip_oid)) => {
            let commits = collect_first_parent_commits(&mut reader, tip_oid);
            let total = commits.len();
            writeln!(out, "* {display} {prev_abbrev}...{next_abbrev} ({total}):")?;
            let show = match summary_limit {
                Some(0) => 0,
                Some(n) => n.min(1).min(total),
                None => total.min(1),
            };
            for (_, subject) in commits.into_iter().take(show) {
                writeln!(out, "  > {subject}")?;
            }
            writeln!(out)?;
        }
        (Some(base_oid), Some(target_oid)) => {
            let base_reach = collect_all_reachable(&mut reader, base_oid);
            let target_reach = collect_all_reachable(&mut reader, target_oid);
            let added = walk_excluding(&mut reader, target_oid, &base_reach);
            let removed = walk_excluding(&mut reader, base_oid, &target_reach);
            let total = added.len() + removed.len();
            writeln!(out, "* {display} {prev_abbrev}...{next_abbrev} ({total}):")?;
            let limit = summary_limit.unwrap_or(usize::MAX);
            let mut printed = 0;
            for (_, subject) in added {
                if printed >= limit {
                    break;
                }
                writeln!(out, "  > {subject}")?;
                printed += 1;
            }
            for (_, subject) in removed {
                if printed >= limit {
                    break;
                }
                writeln!(out, "  < {subject}")?;
                printed += 1;
            }
            writeln!(out)?;
        }
        _ => {}
    }
    Ok(())
}

fn collect_first_parent_commits(reader: &mut BoundedReader, tip: GitOid) -> Vec<(GitOid, String)> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cur = Some(tip);
    while let Some(oid) = cur {
        if !seen.insert(oid) {
            break;
        }
        let Ok(raw) = reader.read_expected(oid, ObjectKind::Commit) else {
            break;
        };
        let Ok(commit) = Commit::parse(&raw) else {
            break;
        };
        result.push((oid, commit_subject(&commit.message)));
        cur = commit.parents.first().copied();
    }
    result
}

fn collect_all_reachable(reader: &mut BoundedReader, tip: GitOid) -> BTreeSet<GitOid> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([tip]);
    while let Some(oid) = queue.pop_front() {
        if !seen.insert(oid) {
            continue;
        }
        let Ok(raw) = reader.read_expected(oid, ObjectKind::Commit) else {
            continue;
        };
        if let Ok(commit) = Commit::parse(&raw) {
            for parent in commit.parents {
                if !seen.contains(&parent) {
                    queue.push_back(parent);
                }
            }
        }
    }
    seen
}

fn walk_excluding(
    reader: &mut BoundedReader,
    tip: GitOid,
    exclude: &BTreeSet<GitOid>,
) -> Vec<(GitOid, String)> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([tip]);
    while let Some(oid) = queue.pop_front() {
        if exclude.contains(&oid) || !seen.insert(oid) {
            continue;
        }
        let Ok(raw) = reader.read_expected(oid, ObjectKind::Commit) else {
            continue;
        };
        let Ok(commit) = Commit::parse(&raw) else {
            continue;
        };
        result.push((oid, commit_subject(&commit.message)));
        for parent in commit.parents {
            if !exclude.contains(&parent) && !seen.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }
    result
}

fn commit_subject(message: &[u8]) -> String {
    let line = message.split(|&b| b == b'\n').next().unwrap_or(b"");
    let stripped = line.strip_suffix(b"\r").unwrap_or(line);
    String::from_utf8_lossy(stripped).into_owned()
}

/// Run config-only `git2 submodule init` natively without spawning `git`.
///
/// Writes stay outside recovery views and are not undoable.
///
/// # Errors
///
/// Returns an error if the repository cannot be opened, `.gitmodules` contains `ext::` URLs,
/// options are unsupported, or updating `.git/config` fails.
pub fn init(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut quiet = false;
    let mut after_barrier = false;
    let mut raw_paths = Vec::new();

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--quiet") || short_option(arg, b'q') {
                quiet = true;
            } else {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `git2 submodule init` option: {}",
                    arg.to_string_lossy()
                )));
            }
            continue;
        }
        raw_paths.push(arg.clone());
    }

    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let cwd_prefix = cwd_prefix_relative_to_workdir(repo.workdir(), cwd);
    let pathspecs = normalize_pathspecs(&cwd_prefix, &raw_paths);
    let entries = parse_gitmodules_entries(repo.workdir())?;
    let cfg_bytes = read_config_bytes(&repo.common_dir().join("config"))?;
    let cfg = parse_config_bytes(&cfg_bytes)?;
    let base_remote = default_superproject_base(&repo, &cfg);
    let gitlinks = read_index_gitlink_states(&repo)?;

    let mut config_updates: Vec<(BString, BString, BString)> = Vec::new();
    for path in gitlinks.keys() {
        let display = strip_cwd_prefix(path.as_slice(), &cwd_prefix);
        if !matches_any_pathspec(&pathspecs, path.as_slice(), display.as_slice()) {
            continue;
        }
        let Some(entry) = entries.iter().find(|e| e.path == *path) else {
            continue;
        };
        if config_submodule_url(&cfg, entry.name.as_slice()).is_some() {
            continue;
        }
        let Some(raw_url) = entry.url.as_ref() else {
            continue;
        };
        reject_ext_url_in_gitmodules(raw_url.as_slice(), "submodule init")?;
        let resolved_url = resolve_submodule_url(base_remote.as_slice(), raw_url.as_slice());
        reject_ext_url_in_config(resolved_url.as_slice(), "submodule init")?;

        if !quiet {
            let mut err = std::io::stderr().lock();
            writeln!(
                err,
                "Submodule '{}' ({}) registered for path '{}'",
                String::from_utf8_lossy(entry.name.as_slice()),
                String::from_utf8_lossy(resolved_url.as_slice()),
                String::from_utf8_lossy(display.as_slice())
            )?;
        }
        config_updates.push((entry.name.clone(), resolved_url, BString::from("true")));
    }

    if !config_updates.is_empty() {
        let mut pairs = Vec::with_capacity(config_updates.len() * 2);
        for (name, url, active) in &config_updates {
            pairs.push(("submodule", Some(name.as_slice()), "url", url.as_slice()));
            pairs.push((
                "submodule",
                Some(name.as_slice()),
                "active",
                active.as_slice(),
            ));
        }
        set_config_values_locked(&repo.common_dir().join("config"), &pairs)?;
    }
    Ok(0)
}

/// Run config-only `git2 submodule sync` natively without spawning `git`.
///
/// Writes stay outside recovery views and are not undoable.
///
/// # Errors
///
/// Returns an error if the repository cannot be opened, `.gitmodules` contains `ext::` URLs,
/// options are unsupported, or updating config files fails.
pub fn sync(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut quiet = false;
    let mut recursive = false;
    let mut after_barrier = false;
    let mut raw_paths = Vec::new();

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--quiet") || short_option(arg, b'q') {
                quiet = true;
            } else if long_option(arg, "--recursive") {
                recursive = true;
            } else {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `git2 submodule sync` option: {}",
                    arg.to_string_lossy()
                )));
            }
            continue;
        }
        raw_paths.push(arg.clone());
    }

    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let cwd_prefix = cwd_prefix_relative_to_workdir(repo.workdir(), cwd);
    let pathspecs = normalize_pathspecs(&cwd_prefix, &raw_paths);
    let mut out = std::io::stdout().lock();
    sync_repo(
        &repo,
        quiet,
        recursive,
        &pathspecs,
        b"",
        &cwd_prefix,
        &mut out,
    )?;
    Ok(0)
}

fn sync_repo(
    repo: &LocalRepository,
    quiet: bool,
    recursive: bool,
    pathspecs: &[BString],
    repo_prefix: &[u8],
    cwd_prefix: &[u8],
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let entries = parse_gitmodules_entries(repo.workdir())?;
    let cfg_bytes = read_config_bytes(&repo.common_dir().join("config"))?;
    let cfg = parse_config_bytes(&cfg_bytes)?;
    let base_remote = default_superproject_base(repo, &cfg);
    let gitlinks = read_index_gitlink_states(repo)?;

    let mut super_updates: Vec<(BString, BString)> = Vec::new();
    let mut module_syncs: Vec<(BString, PathBuf, BString)> = Vec::new();

    for path in gitlinks.keys() {
        let full_repo_path = join_display_prefix(repo_prefix, path.as_slice());
        let display = strip_cwd_prefix(full_repo_path.as_slice(), cwd_prefix);
        if !matches_any_pathspec(pathspecs, full_repo_path.as_slice(), display.as_slice()) {
            continue;
        }
        let Some(entry) = entries.iter().find(|e| e.path == *path) else {
            continue;
        };
        let Some(raw_url) = entry.url.as_ref() else {
            continue;
        };
        reject_ext_url_in_gitmodules(raw_url.as_slice(), "submodule sync")?;
        let configured = config_submodule_url(&cfg, entry.name.as_slice())
            .or_else(|| config_submodule_url(&cfg, path.as_slice()))
            .is_some();
        if !configured {
            continue;
        }
        let resolved_url = resolve_submodule_url(base_remote.as_slice(), raw_url.as_slice());
        reject_ext_url_in_config(resolved_url.as_slice(), "submodule sync")?;

        if !quiet {
            writeln!(
                out,
                "Synchronizing submodule url for '{}'",
                String::from_utf8_lossy(display.as_slice())
            )?;
        }
        super_updates.push((entry.name.clone(), resolved_url.clone()));
        if let Some(mod_dir) = module_git_dir(repo.workdir(), repo.common_dir(), path.as_slice()) {
            module_syncs.push((path.clone(), mod_dir, resolved_url));
        }
    }

    if !super_updates.is_empty() {
        let pairs: Vec<ConfigUpdate<'_>> = super_updates
            .iter()
            .map(|(name, url)| ("submodule", Some(name.as_slice()), "url", url.as_slice()))
            .collect();
        set_config_values_locked(&repo.common_dir().join("config"), &pairs)?;
    }

    for (path, mod_dir, resolved_url) in module_syncs {
        let mod_cfg_path = mod_dir.join("config");
        if mod_cfg_path.is_file() {
            let mod_bytes = read_config_bytes(&mod_cfg_path)?;
            let mod_cfg = parse_config_bytes(&mod_bytes)?;
            let remote_name = module_default_remote(&mod_dir, &mod_cfg);
            set_config_values_locked(
                &mod_cfg_path,
                &[(
                    "remote",
                    Some(remote_name.as_slice()),
                    "url",
                    resolved_url.as_slice(),
                )],
            )?;
        }
        if recursive {
            let sub_dir = repo
                .workdir()
                .join(Path::new(OsStr::from_bytes(path.as_slice())));
            if fs::symlink_metadata(sub_dir.join(".git")).is_ok()
                && let Ok(sub_repo) = LocalRepository::discover_allowing_in_progress(&sub_dir)
            {
                let full_repo_path = join_display_prefix(repo_prefix, path.as_slice());
                sync_repo(
                    &sub_repo,
                    quiet,
                    true,
                    pathspecs,
                    full_repo_path.as_slice(),
                    cwd_prefix,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

/// Refuse a submodule subcommand that git2 cannot make recoverable.
///
/// # Errors
///
/// Always returns an [`Error::UnsupportedRepository`] explaining why installed Git must be used.
#[must_use]
pub fn refuse(action: &str) -> Error {
    let reason = if action == "foreach" {
        "it runs arbitrary commands inside nested repositories"
    } else {
        "it deletes nested repository content that git2 cannot restore"
    };
    Error::UnsupportedRepository(format!(
        "`git2 submodule {action}` is not supported because {reason}; use `git submodule {action}` directly"
    ))
}

/// Add a submodule and record the superproject mutation when the view changes.
///
/// Local source URLs execute natively without invoking `git`; remote URLs delegate transport to
/// Git. Nested repository contents stay outside recovery views (D029), so `git2 undo` restores the
/// superproject and removes newly created absorbed worktrees while leaving `.git/modules/<name>`.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, arguments are unsafe, the target path or its
/// module directory already exists, a pending transaction exists, or cloning/updating fails.
pub fn add(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    add_in(repo.workdir(), repo, args)
}

/// Add a submodule with the caller's working directory.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, arguments are unsafe, the target path or its
/// module directory already exists, a pending transaction exists, or cloning/updating fails.
pub fn add_in(cwd: &Path, repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    add_in_with_hook(cwd, repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn add_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    add_in_with_hook(repo.workdir(), repo, args, hook)
}

#[doc(hidden)]
pub fn add_in_with_hook(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    validate_tokens(args)?;
    let parsed = parse_add_args(cwd, repo.workdir(), args)?;
    let target = AddTarget {
        path: parsed.path.clone(),
        name: parsed.name.clone(),
    };
    ensure_add_targets_absent(repo, &target, parsed.force)?;
    let created_paths = vec![CreatedPath {
        path: target.path.clone(),
        absolute: false,
        kind: CreatedKind::SubmoduleWorktree,
        expected_head: None,
    }];

    let cfg_bytes = read_config_bytes(&repo.common_dir().join("config"))?;
    let cfg = parse_config_bytes(&cfg_bytes)?;
    let base_remote = default_superproject_base(repo, &cfg);
    let resolved_url = resolve_submodule_url(base_remote.as_slice(), parsed.url.as_slice());

    let mut command_args = Vec::with_capacity(args.len() + 2);
    command_args.push(OsString::from("submodule"));
    command_args.push(OsString::from("add"));
    command_args.extend(args.iter().cloned());

    if let Some(source_path) = classify_local_source(resolved_url.as_slice()) {
        let recorded = network::format_delegated_argv("submodule", &command_args);
        let repo_workdir = repo.workdir().to_path_buf();
        let repo_git_dir = repo.git_dir().to_path_buf();
        let repo_common_dir = repo.common_dir().to_path_buf();
        let format = repo.object_format();

        return delegate::run_native_with_conflict_journal(
            repo,
            "submodule",
            recorded,
            false,
            created_paths,
            hook,
            move || match execute_local_add(
                &repo_workdir,
                &repo_git_dir,
                &repo_common_dir,
                format,
                &source_path,
                &parsed,
                resolved_url.as_slice(),
            ) {
                Ok(()) => Ok(DelegatedExit::Success),
                Err(error) => Ok(DelegatedExit::Failed(error.to_string())),
            },
        );
    }

    let command = delegate::DelegateCommand {
        kind: "submodule".to_owned(),
        args: command_args,
        cwd: Some(cwd.to_path_buf()),
        quiet: parsed.quiet,
        interactive: false,
        conflict_capable: false,
        revisions_to_verify: Vec::new(),
    };
    delegate::run_delegated_command_with_paths(repo, &command, created_paths, hook)
}

/// Update registered submodules and record the superproject mutation when the view changes.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, arguments or `.gitmodules`/`.git/config` URLs
/// are unsafe (`ext::`), any targeted checked-out submodule is dirty, a pending transaction exists,
/// or cloning/checkout fails.
pub fn update(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    update_in(repo.workdir(), repo, args)
}

/// Update registered submodules with the caller's working directory.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, arguments or `.gitmodules`/`.git/config` URLs
/// are unsafe (`ext::`), any targeted checked-out submodule is dirty, a pending transaction exists,
/// or cloning/checkout fails.
pub fn update_in(cwd: &Path, repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    update_in_with_hook(cwd, repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn update_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    update_in_with_hook(repo.workdir(), repo, args, hook)
}

#[doc(hidden)]
pub fn update_in_with_hook(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    validate_tokens(args)?;
    let parsed = parse_update_args(cwd, repo.workdir(), args);
    let targets = update_targets_with_paths(repo, &parsed.pathspecs)?;
    ensure_gitmodules_urls_safe(
        repo.workdir(),
        repo.common_dir(),
        &targets,
        parsed.recursive,
    )?;
    ensure_submodules_clean(repo.workdir(), &targets)?;

    let mut command_args = Vec::with_capacity(args.len() + 2);
    command_args.push(OsString::from("submodule"));
    command_args.push(OsString::from("update"));
    command_args.extend(args.iter().cloned());

    if can_run_update_locally(repo, &targets, &parsed)? {
        let recorded = network::format_delegated_argv("submodule", &command_args);
        let workdir = repo.workdir().to_path_buf();
        let common_dir = repo.common_dir().to_path_buf();
        let format = repo.object_format();
        let parsed_clone = parsed.clone();

        return delegate::run_native_with_conflict_journal(
            repo,
            "submodule",
            recorded,
            true,
            Vec::new(),
            hook,
            move || match execute_local_update(
                &workdir,
                &common_dir,
                format,
                &targets,
                &parsed_clone,
            ) {
                Ok(()) => Ok(DelegatedExit::Success),
                Err(error) => Ok(DelegatedExit::Failed(error.to_string())),
            },
        );
    }

    let command = delegate::DelegateCommand {
        kind: "submodule".to_owned(),
        args: command_args,
        cwd: Some(cwd.to_path_buf()),
        quiet: parsed.quiet,
        interactive: false,
        conflict_capable: true,
        revisions_to_verify: Vec::new(),
    };
    delegate::run_delegated_command_with_paths(repo, &command, Vec::new(), hook)
}

#[derive(Debug, Clone)]
struct ParsedAddArgs {
    url: BString,
    path: BString,
    name: BString,
    branch: Option<BString>,
    force: bool,
    quiet: bool,
    has_unsupported_local_flags: bool,
}

fn parse_add_args(cwd: &Path, worktree: &Path, args: &[OsString]) -> Result<ParsedAddArgs> {
    let mut quiet = false;
    let mut force = false;
    let mut explicit_name: Option<BString> = None;
    let mut branch: Option<BString> = None;
    let mut unsupported_local = false;
    let mut after_barrier = false;
    let mut positionals: Vec<&OsStr> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_os_str();
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--quiet") || short_option(arg, b'q') {
                quiet = true;
            } else if long_option(arg, "--force") || short_option(arg, b'f') {
                force = true;
            } else if long_option(arg, "--progress") || long_option(arg, "--dissociate") {
                // Local clones ignore progress and don't use alternates.
            } else if let Some(val) = long_option_value(bytes, b"--name") {
                explicit_name = Some(val);
            } else if bytes == b"--name" {
                let Some(next) = args.get(i + 1) else {
                    return Err(Error::UnsupportedRepository(
                        "`submodule add --name` requires a value".to_owned(),
                    ));
                };
                explicit_name = Some(BString::from(next.as_bytes()));
                i += 2;
                continue;
            } else if let Some(val) = long_option_value(bytes, b"--branch") {
                branch = Some(val);
            } else if bytes == b"--branch" || bytes == b"-b" {
                let Some(next) = args.get(i + 1) else {
                    return Err(Error::UnsupportedRepository(
                        "`submodule add --branch` requires a value".to_owned(),
                    ));
                };
                branch = Some(BString::from(next.as_bytes()));
                i += 2;
                continue;
            } else if let Some(rest) = bytes.strip_prefix(b"-b") {
                branch = Some(BString::from(rest));
            } else if add_option_takes_value(arg) || add_short_option_takes_value(arg) {
                unsupported_local = true;
                i += 2;
                continue;
            } else {
                unsupported_local = true;
            }
            i += 1;
            continue;
        }
        positionals.push(arg);
        i += 1;
    }

    let Some(url_os) = positionals.first() else {
        return Err(Error::UnsupportedRepository(
            "missing submodule repository URL in `submodule add`".to_owned(),
        ));
    };
    let raw_url = BString::from(url_os.as_bytes());
    let path = match positionals.get(1) {
        Some(raw) => normalize_add_path(cwd, worktree, raw.as_bytes()),
        None => repo_leaf_name(url_os.as_bytes()).ok_or_else(|| {
            Error::UnsupportedRepository(
                "could not derive a submodule path from the URL".to_owned(),
            )
        })?,
    };
    checked_split(path.as_slice())?;
    let name = explicit_name.unwrap_or_else(|| path.clone());
    checked_split(name.as_slice())?;

    Ok(ParsedAddArgs {
        url: raw_url,
        path,
        name,
        branch,
        force,
        quiet,
        has_unsupported_local_flags: unsupported_local,
    })
}

fn long_option_value(bytes: &[u8], prefix: &[u8]) -> Option<BString> {
    let rest = bytes.strip_prefix(prefix)?;
    rest.strip_prefix(b"=").map(BString::from)
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct ParsedUpdateArgs {
    init: bool,
    recursive: bool,
    remote: bool,
    no_fetch: bool,
    quiet: bool,
    requires_delegation: bool,
    pathspecs: Vec<BString>,
}

fn parse_update_args(cwd: &Path, workdir: &Path, args: &[OsString]) -> ParsedUpdateArgs {
    let mut init = false;
    let mut recursive = false;
    let mut remote = false;
    let mut no_fetch = false;
    let mut quiet = false;
    let mut requires_delegation = false;
    let mut after_barrier = false;
    let mut skip_value = false;
    let mut raw_paths = Vec::new();

    for arg in args {
        let bytes = arg.as_bytes();
        if after_barrier {
            raw_paths.push(arg.clone());
            continue;
        }
        if skip_value {
            skip_value = false;
            continue;
        }
        if bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if bytes.starts_with(b"--") {
            if long_option(arg, "--init") {
                init = true;
            } else if long_option(arg, "--recursive") {
                recursive = true;
            } else if long_option(arg, "--remote") {
                remote = true;
            } else if long_option(arg, "--force") || long_option(arg, "--checkout") {
                // Handled natively.
            } else if long_option(arg, "--no-fetch") {
                no_fetch = true;
            } else if long_option(arg, "--quiet") {
                quiet = true;
            } else if long_option(arg, "--merge")
                || long_option(arg, "--rebase")
                || bytes.starts_with(b"--depth")
                || bytes.starts_with(b"--reference")
                || bytes.starts_with(b"--jobs")
            {
                requires_delegation = true;
                if update_option_takes_value(arg.as_os_str()) {
                    skip_value = true;
                }
            } else if update_option_takes_value(arg.as_os_str()) {
                skip_value = true;
            }
            continue;
        }
        if bytes.starts_with(b"-") && bytes.len() > 1 {
            if short_option(arg, b'q') {
                quiet = true;
            } else if short_option(arg, b'N') {
                no_fetch = true;
            } else if short_option_takes_next(arg, b'j') {
                skip_value = true;
            }
            continue;
        }
        raw_paths.push(arg.clone());
    }

    let cwd_prefix = cwd_prefix_relative_to_workdir(workdir, cwd);
    let pathspecs = normalize_pathspecs(&cwd_prefix, &raw_paths);
    ParsedUpdateArgs {
        init,
        recursive,
        remote,
        no_fetch,
        quiet,
        requires_delegation,
        pathspecs,
    }
}

fn execute_local_add(
    repo_workdir: &Path,
    repo_git_dir: &Path,
    repo_common_dir: &Path,
    format: ObjectFormat,
    source_path: &Path,
    parsed: &ParsedAddArgs,
    resolved_url: &[u8],
) -> Result<()> {
    if parsed.has_unsupported_local_flags {
        return Err(Error::UnsupportedRepository(
            "unsupported option for local `git2 submodule add`".to_owned(),
        ));
    }
    let module_dir = repo_common_dir
        .join("modules")
        .join(Path::new(OsStr::from_bytes(parsed.name.as_slice())));
    let sub_workdir = repo_workdir.join(Path::new(OsStr::from_bytes(parsed.path.as_slice())));

    let target_oid = clone_or_fetch_local_module(
        source_path,
        &module_dir,
        &sub_workdir,
        resolved_url,
        parsed.branch.as_deref().map(Vec::as_slice),
        None,
        format,
        !parsed.force,
    )?;

    let gitmodules_path = repo_workdir.join(".gitmodules");
    let mut gm_updates: Vec<ConfigUpdate<'_>> = vec![
        (
            "submodule",
            Some(parsed.name.as_slice()),
            "path",
            parsed.path.as_slice(),
        ),
        (
            "submodule",
            Some(parsed.name.as_slice()),
            "url",
            parsed.url.as_slice(),
        ),
    ];
    if let Some(branch) = parsed.branch.as_ref() {
        gm_updates.push((
            "submodule",
            Some(parsed.name.as_slice()),
            "branch",
            branch.as_slice(),
        ));
    }
    set_config_values_locked(&gitmodules_path, &gm_updates)?;

    set_config_values_locked(
        &repo_common_dir.join("config"),
        &[
            (
                "submodule",
                Some(parsed.name.as_slice()),
                "url",
                resolved_url,
            ),
            ("submodule", Some(parsed.name.as_slice()), "active", b"true"),
        ],
    )?;

    let gm_bytes = fs::read(&gitmodules_path)?;
    let store = ObjectStore::open(repo_common_dir)?;
    let gm_oid = store.write(&RawObject {
        kind: ObjectKind::Blob,
        data: gm_bytes,
    })?;

    stage_gitmodules_and_gitlink(
        repo_workdir,
        repo_git_dir,
        format,
        gm_oid,
        parsed.path.as_slice(),
        target_oid,
    )
}

fn stage_gitmodules_and_gitlink(
    workdir: &Path,
    git_dir: &Path,
    format: ObjectFormat,
    gm_oid: GitOid,
    gitlink_path: &[u8],
    gitlink_oid: GitOid,
) -> Result<()> {
    let repo = LocalRepository::discover_allowing_in_progress(workdir)?;
    let existing = fs::read(git_dir.join("index"));
    let base = match existing {
        Ok(bytes) => decode_index_in(&bytes, format)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            gix::index::State::new(format.to_gix())
        }
        Err(err) => return Err(err.into()),
    };

    let gitmodules_key = BString::from(".gitmodules");
    let gitlink_key = BString::from(gitlink_path);

    let mut next = gix::index::State::new(format.to_gix());
    for entry in base.entries() {
        let p = entry.path(&base);
        if p == gitmodules_key.as_slice() || p == gitlink_key.as_slice() {
            continue;
        }
        next.dangerously_push_entry(entry.stat, entry.id, entry.flags, entry.mode, p);
    }

    let gm_stat = index_stat_for_path(&workdir.join(".gitmodules"));
    let gm_blob_id = gix::ObjectId::from_bytes_or_panic(gm_oid.as_slice());
    next.dangerously_push_entry(
        gm_stat,
        gm_blob_id,
        gix::index::entry::Flags::empty(),
        gix::index::entry::Mode::FILE,
        gitmodules_key.as_bstr(),
    );

    let gitlink_stat =
        index_stat_for_path(&workdir.join(Path::new(OsStr::from_bytes(gitlink_path))));
    let gitlink_commit_id = gix::ObjectId::from_bytes_or_panic(gitlink_oid.as_slice());
    next.dangerously_push_entry(
        gitlink_stat,
        gitlink_commit_id,
        gix::index::entry::Flags::empty(),
        gix::index::entry::Mode::COMMIT,
        gitlink_key.as_bstr(),
    );

    let bytes = serialize_index_for(&repo, &mut next, None)?;
    write_file_locked(&git_dir.join("index"), &bytes)
}

fn index_stat_for_path(path: &Path) -> gix::index::entry::Stat {
    gix::index::fs::Metadata::from_path_no_follow(path)
        .ok()
        .and_then(|meta| gix::index::entry::Stat::from_fs(&meta).ok())
        .unwrap_or_default()
}

fn can_run_update_locally(
    repo: &LocalRepository,
    targets: &[BString],
    parsed: &ParsedUpdateArgs,
) -> Result<bool> {
    if parsed.requires_delegation {
        return Ok(false);
    }
    let entries = parse_gitmodules_entries(repo.workdir())?;
    let cfg_bytes = read_config_bytes(&repo.common_dir().join("config"))?;
    let cfg = parse_config_bytes(&cfg_bytes)?;
    let base_remote = default_superproject_base(repo, &cfg);
    let gitlinks = read_index_gitlink_states(repo)?;

    for path in targets {
        let Some(GitlinkIndexState::Committed(pinned_oid)) = gitlinks.get(path) else {
            return Ok(false);
        };
        let entry = entries.iter().find(|e| e.path == *path);
        let name = entry.map_or(path.as_slice(), |e| e.name.as_slice());
        let cfg_url = config_submodule_url(&cfg, name)
            .or_else(|| config_submodule_url(&cfg, path.as_slice()));
        let effective_url = if let Some(u) = cfg_url {
            Some(resolve_submodule_url(base_remote.as_slice(), u.as_slice()))
        } else if parsed.init {
            entry.and_then(|e| {
                e.url
                    .as_ref()
                    .map(|u| resolve_submodule_url(base_remote.as_slice(), u.as_slice()))
            })
        } else {
            None
        };
        let Some(url) = effective_url else {
            // Uninitialized without `--init`: Git skips it cleanly with no network needed.
            continue;
        };

        let is_local = classify_local_source(url.as_slice()).is_some();
        let mod_dir = repo
            .common_dir()
            .join("modules")
            .join(Path::new(OsStr::from_bytes(name)));
        let has_pinned_locally = !parsed.remote
            && mod_dir.is_dir()
            && ObjectStore::open(&mod_dir).is_ok_and(|s| s.read(*pinned_oid).is_ok());

        if !is_local && !has_pinned_locally && !parsed.no_fetch {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_lines)]
fn execute_local_update(
    workdir: &Path,
    common_dir: &Path,
    format: ObjectFormat,
    targets: &[BString],
    parsed: &ParsedUpdateArgs,
) -> Result<()> {
    let repo = LocalRepository::discover_allowing_in_progress(workdir)?;
    let entries = parse_gitmodules_entries(workdir)?;
    let cfg_bytes = read_config_bytes(&common_dir.join("config"))?;
    let cfg = parse_config_bytes(&cfg_bytes)?;
    let base_remote = default_superproject_base(&repo, &cfg);
    let gitlinks = read_index_gitlink_states(&repo)?;

    for path in targets {
        let Some(GitlinkIndexState::Committed(pinned_oid)) = gitlinks.get(path) else {
            continue;
        };
        let entry = entries.iter().find(|e| e.path == *path);
        let name = entry.map_or_else(|| path.clone(), |e| e.name.clone());
        checked_split(name.as_slice())?;

        let mut cfg_url = config_submodule_url(&cfg, name.as_slice())
            .or_else(|| config_submodule_url(&cfg, path.as_slice()));
        if cfg_url.is_none() && parsed.init {
            let Some(raw_url) = entry.and_then(|e| e.url.as_ref()) else {
                return Err(Error::UnsupportedRepository(format!(
                    "no url found for submodule path {path:?} in `.gitmodules`"
                )));
            };
            reject_ext_url_in_gitmodules(raw_url.as_slice(), "submodule update --init")?;
            let resolved = resolve_submodule_url(base_remote.as_slice(), raw_url.as_slice());
            reject_ext_url_in_config(resolved.as_slice(), "submodule update --init")?;
            set_config_values_locked(
                &common_dir.join("config"),
                &[
                    (
                        "submodule",
                        Some(name.as_slice()),
                        "url",
                        resolved.as_slice(),
                    ),
                    ("submodule", Some(name.as_slice()), "active", b"true"),
                ],
            )?;
            cfg_url = Some(resolved);
        }

        let Some(cfg_url) = cfg_url else {
            continue;
        };
        reject_ext_url_in_config(cfg_url.as_slice(), "submodule update")?;
        let resolved_url = resolve_submodule_url(base_remote.as_slice(), cfg_url.as_slice());

        let module_dir = common_dir
            .join("modules")
            .join(Path::new(OsStr::from_bytes(name.as_slice())));
        let sub_workdir = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));

        let need_fetch = parsed.remote
            || !module_dir.is_dir()
            || ObjectStore::open(&module_dir)
                .ok()
                .is_none_or(|s| s.read(*pinned_oid).is_err());

        let desired_branch = entry.and_then(|e| e.branch.as_deref()).map(Vec::as_slice);
        if need_fetch && !parsed.no_fetch {
            let Some(source_path) = classify_local_source(resolved_url.as_slice()) else {
                return Err(Error::UnsupportedRepository(format!(
                    "cannot update remote submodule {path:?} without remote transport"
                )));
            };
            let forced_oid = if parsed.remote {
                None
            } else {
                Some(*pinned_oid)
            };
            clone_or_fetch_local_module(
                &source_path,
                &module_dir,
                &sub_workdir,
                resolved_url.as_slice(),
                desired_branch,
                forced_oid,
                format,
                false,
            )?;
        } else {
            update_existing_module_checkout(&module_dir, &sub_workdir, format, *pinned_oid)?;
        }

        if parsed.recursive {
            let sub_repo = LocalRepository::discover_allowing_in_progress(&sub_workdir)?;
            let nested_targets = index_gitlinks(&sub_repo)?;
            ensure_gitmodules_urls_safe(
                &sub_workdir,
                sub_repo.common_dir(),
                &nested_targets,
                true,
            )?;
            ensure_submodules_clean(&sub_workdir, &nested_targets)?;
            if !nested_targets.is_empty() {
                execute_local_update(
                    &sub_workdir,
                    sub_repo.common_dir(),
                    sub_repo.object_format(),
                    &nested_targets,
                    parsed,
                )?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn clone_or_fetch_local_module(
    source_path: &Path,
    module_dir: &Path,
    sub_workdir: &Path,
    remote_url: &[u8],
    branch: Option<&[u8]>,
    detach_oid: Option<GitOid>,
    expected_format: ObjectFormat,
    create_initial_branch_head: bool,
) -> Result<GitOid> {
    if !source_path.exists() {
        return Err(Error::UnsupportedRepository(format!(
            "submodule source repository {} does not exist",
            source_path.display()
        )));
    }
    let source_gix = gix::open(source_path).map_err(|err| Error::Gix(err.to_string()))?;
    let source_format = ObjectFormat::from_gix(source_gix.object_hash())?;
    if source_format != expected_format {
        return Err(Error::UnsupportedRepository(
            "submodule object format does not match superproject".to_owned(),
        ));
    }

    fs::create_dir_all(sub_workdir)?;
    init_bare_module_dir(module_dir, sub_workdir, remote_url, expected_format)?;
    copy_git_objects_recursive(source_gix.common_dir(), &module_dir.join("objects"))?;

    let (branch_refs, tag_refs, source_head_branch, source_head_oid) =
        collect_gix_source_refs(&source_gix, source_format)?;

    for (ref_suffix, oid) in &branch_refs {
        let mut ref_rel = PathBuf::from("refs/remotes/origin");
        ref_rel.push(Path::new(OsStr::from_bytes(ref_suffix.as_slice())));
        write_loose_ref_file(module_dir, &ref_rel, *oid)?;
    }
    for (tag_suffix, oid) in &tag_refs {
        let mut ref_rel = PathBuf::from("refs/tags");
        ref_rel.push(Path::new(OsStr::from_bytes(tag_suffix.as_slice())));
        write_loose_ref_file(module_dir, &ref_rel, *oid)?;
    }

    let resolved_tip = if let Some(oid) = detach_oid {
        oid
    } else if let Some(b) = branch {
        branch_refs
            .iter()
            .find(|(name, _)| name.as_slice() == b)
            .map(|(_, oid)| *oid)
            .ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "branch {:?} not found in submodule source",
                    BString::from(b)
                ))
            })?
    } else if let Some(head_oid) = source_head_oid {
        head_oid
    } else {
        return Err(Error::UnsupportedRepository(
            "submodule source repository has an unborn HEAD".to_owned(),
        ));
    };

    let head_branch = branch
        .map(BString::from)
        .or_else(|| source_head_branch.clone());
    if create_initial_branch_head
        && detach_oid.is_none()
        && let Some(ref b) = head_branch
    {
        let mut ref_rel = PathBuf::from("refs/heads");
        ref_rel.push(Path::new(OsStr::from_bytes(b.as_slice())));
        write_loose_ref_file(module_dir, &ref_rel, resolved_tip)?;
        let mut merge_ref = Vec::from(b"refs/heads/".as_slice());
        merge_ref.extend_from_slice(b.as_slice());
        set_config_values_locked(
            &module_dir.join("config"),
            &[
                ("branch", Some(b.as_slice()), "remote", b"origin"),
                ("branch", Some(b.as_slice()), "merge", merge_ref.as_slice()),
            ],
        )?;
        let mut head_line = Vec::from(b"ref: refs/heads/".as_slice());
        head_line.extend_from_slice(b.as_slice());
        head_line.push(b'\n');
        write_file_locked(&module_dir.join("HEAD"), &head_line)?;
    } else {
        let head_line = format!("{resolved_tip}\n").into_bytes();
        write_file_locked(&module_dir.join("HEAD"), &head_line)?;
    }

    update_existing_module_checkout(module_dir, sub_workdir, expected_format, resolved_tip)
}

type RefList = Vec<(BString, GitOid)>;

fn collect_gix_source_refs(
    repo: &gix::Repository,
    format: ObjectFormat,
) -> Result<(RefList, RefList, Option<BString>, Option<GitOid>)> {
    let mut branches = Vec::new();
    let mut tags = Vec::new();
    let all_refs = repo
        .references()
        .map_err(|err| Error::Gix(err.to_string()))?;
    for item in all_refs.all().map_err(|err| Error::Gix(err.to_string()))? {
        let mut reference = item.map_err(|err| Error::Gix(err.to_string()))?;
        let full = reference.name().as_bstr().to_vec();
        let Ok(id) = reference.peel_to_id() else {
            continue;
        };
        let oid = GitOid::from_raw(id.as_bytes(), format)?;
        if let Some(short) = full.strip_prefix(b"refs/heads/") {
            branches.push((BString::from(short), oid));
        } else if let Some(short) = full.strip_prefix(b"refs/tags/") {
            tags.push((BString::from(short), oid));
        }
    }

    let head = repo.head().map_err(|err| Error::Gix(err.to_string()))?;
    let head_branch = head
        .referent_name()
        .and_then(|name| name.as_bstr().strip_prefix(b"refs/heads/"))
        .map(BString::from);
    let head_oid = repo
        .head_id()
        .ok()
        .map(|id| GitOid::from_raw(id.as_bytes(), format))
        .transpose()?;

    Ok((branches, tags, head_branch, head_oid))
}

fn init_bare_module_dir(
    module_dir: &Path,
    sub_workdir: &Path,
    remote_url: &[u8],
    format: ObjectFormat,
) -> Result<()> {
    fs::create_dir_all(module_dir.join("objects/info"))?;
    fs::create_dir_all(module_dir.join("objects/pack"))?;
    fs::create_dir_all(module_dir.join("refs/heads"))?;
    fs::create_dir_all(module_dir.join("refs/tags"))?;
    fs::create_dir_all(module_dir.join("refs/remotes/origin"))?;

    let cfg_path = module_dir.join("config");
    let wt_rel = relative_path(module_dir, sub_workdir);
    let wt_bytes = wt_rel.as_os_str().as_bytes();
    let filemode = if probe_filemode(module_dir) {
        b"true".as_slice()
    } else {
        b"false".as_slice()
    };
    let fmt_val = match format {
        ObjectFormat::Sha1 => b"0".as_slice(),
        ObjectFormat::Sha256 => b"1".as_slice(),
    };
    let mut updates: Vec<ConfigUpdate<'_>> = vec![
        ("core", None, "repositoryformatversion", fmt_val),
        ("core", None, "filemode", filemode),
        ("core", None, "bare", b"false"),
        ("core", None, "logallrefupdates", b"true"),
        ("core", None, "worktree", wt_bytes),
        ("remote", Some(b"origin"), "url", remote_url),
        (
            "remote",
            Some(b"origin"),
            "fetch",
            b"+refs/heads/*:refs/remotes/origin/*",
        ),
    ];
    if format == ObjectFormat::Sha256 {
        updates.push(("extensions", None, "objectformat", b"sha256"));
    }
    set_config_values_locked(&cfg_path, &updates)?;

    if !module_dir.join("HEAD").exists() {
        write_file_locked(&module_dir.join("HEAD"), b"ref: refs/heads/main\n")?;
    }
    Ok(())
}

fn update_existing_module_checkout(
    module_dir: &Path,
    sub_workdir: &Path,
    format: ObjectFormat,
    target_oid: GitOid,
) -> Result<GitOid> {
    fs::create_dir_all(sub_workdir)?;
    let existing_index_paths: BTreeSet<BString> = fs::read(module_dir.join("index"))
        .ok()
        .and_then(|bytes| decode_index_in(&bytes, format).ok())
        .map(|idx| {
            idx.entries()
                .iter()
                .filter(|e| e.mode != gix::index::entry::Mode::COMMIT)
                .map(|e| BString::from(e.path(&idx).to_vec()))
                .collect()
        })
        .unwrap_or_default();

    let head_path = module_dir.join("HEAD");
    if head_path.exists() {
        let head_matches = fs::read(&head_path).is_ok_and(|bytes| {
            let trimmed = trim_newline(&bytes);
            if let Some(target_ref) = trimmed.strip_prefix(b"ref: ") {
                let ref_path = module_dir.join(Path::new(OsStr::from_bytes(target_ref)));
                fs::read(ref_path)
                    .ok()
                    .and_then(|b| format.parse_hex(trim_newline(&b)).ok())
                    == Some(target_oid)
            } else {
                format.parse_hex(trimmed).ok() == Some(target_oid)
            }
        });
        if !head_matches {
            let line = format!("{target_oid}\n").into_bytes();
            write_file_locked(&head_path, &line)?;
        }
    } else {
        let line = format!("{target_oid}\n").into_bytes();
        write_file_locked(&head_path, &line)?;
    }

    if !existing_index_paths.is_empty() {
        let objects = ObjectStore::open(module_dir)?;
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let commit_bytes = reader.read_expected(target_oid, ObjectKind::Commit)?;
        let tree_oid = Commit::parse(&commit_bytes)?.tree;
        let mut target_entries = BTreeMap::new();
        let mut target_gitlinks = BTreeMap::new();
        flatten_tree(
            &mut reader,
            tree_oid,
            b"",
            &mut target_entries,
            &mut target_gitlinks,
        )?;
        let root = CheckedRoot::open(sub_workdir)?;
        for old_path in existing_index_paths {
            if !target_entries.contains_key(&old_path) {
                let _ = root.remove_entry(old_path.as_slice());
            }
        }
    }

    crate::worktree::checkout_commit_into_worktree(
        sub_workdir,
        module_dir,
        module_dir,
        format,
        target_oid,
    )?;

    let git_marker = sub_workdir.join(".git");
    let rel_module = relative_path(sub_workdir, module_dir);
    let mut marker_bytes = Vec::from(b"gitdir: ".as_slice());
    marker_bytes.extend_from_slice(rel_module.as_os_str().as_bytes());
    marker_bytes.push(b'\n');
    write_dot_git_marker_atomic(&git_marker, &marker_bytes)?;

    Ok(target_oid)
}

fn write_dot_git_marker_atomic(marker_path: &Path, content: &[u8]) -> Result<()> {
    match fs::symlink_metadata(marker_path) {
        Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
            return Err(Error::UnsupportedRepository(format!(
                "refusing to overwrite non-file `.git` at {}",
                marker_path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let parent = marker_path
        .parent()
        .ok_or_else(|| Error::UnsupportedRepository("missing parent for `.git`".to_owned()))?;
    for attempt in 0_u32..32 {
        let tmp = parent.join(format!(".git.tmp.{}.{attempt}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(content).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&tmp);
                    return Err(err.into());
                }
                drop(file);
                if let Err(err) = fs::rename(&tmp, marker_path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(err.into());
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(Error::UnsupportedRepository(
        "could not allocate temporary file for `.git` marker".to_owned(),
    ))
}

fn copy_git_objects_recursive(src_common: &Path, dst_objects: &Path) -> Result<()> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::from([src_common.join("objects")]);
    while let Some(src_objects) = queue.pop_front() {
        let Ok(canon) = fs::canonicalize(&src_objects) else {
            continue;
        };
        if !visited.insert(canon) {
            continue;
        }
        copy_object_store_contents(&src_objects, dst_objects)?;

        let alternates = src_objects.join("info/alternates");
        if let Ok(alt_bytes) = fs::read(&alternates) {
            for line in alt_bytes.split(|&b| b == b'\n') {
                let line = trim_newline(line);
                if line.is_empty() || line.starts_with(b"#") {
                    continue;
                }
                let p = Path::new(OsStr::from_bytes(line));
                let resolved = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    src_objects.join(p)
                };
                queue.push_back(resolved);
            }
        }
    }
    Ok(())
}

fn copy_object_store_contents(src_objects: &Path, dst_objects: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(src_objects) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        if name_bytes == b"pack" && entry.file_type()?.is_dir() {
            copy_pack_dir(&entry.path(), &dst_objects.join("pack"))?;
        } else if name_bytes.len() == 2
            && name_bytes.iter().all(u8::is_ascii_hexdigit)
            && entry.file_type()?.is_dir()
        {
            let dst_fanout = dst_objects.join(&name);
            fs::create_dir_all(&dst_fanout)?;
            for obj in fs::read_dir(entry.path())? {
                let obj = obj?;
                if !obj.file_type()?.is_file() {
                    continue;
                }
                let dst_file = dst_fanout.join(obj.file_name());
                if !dst_file.exists() {
                    let bytes = fs::read(obj.path())?;
                    write_new_file_if_absent(&dst_file, &bytes)?;
                }
            }
        }
    }
    Ok(())
}

fn copy_pack_dir(src_pack: &Path, dst_pack: &Path) -> Result<()> {
    fs::create_dir_all(dst_pack)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(src_pack)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(entry.file_name());
        }
    }
    files.sort_by_key(|name| {
        let b = name.as_bytes();
        if b.ends_with(b".pack") {
            (0_u8, name.clone())
        } else {
            (1_u8, name.clone())
        }
    });
    for name in files {
        let dst = dst_pack.join(&name);
        if !dst.exists() {
            let bytes = fs::read(src_pack.join(&name))?;
            write_new_file_if_absent(&dst, &bytes)?;
        }
    }
    Ok(())
}

fn write_new_file_if_absent(dst: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dst.parent().ok_or_else(|| {
        Error::UnsupportedRepository("object path has no parent directory".to_owned())
    })?;
    let tmp = parent.join(format!(
        ".tmp.{}.{}",
        std::process::id(),
        dst.file_name().unwrap_or_default().to_string_lossy()
    ));
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, bytes)?;
    match fs::rename(&tmp, dst) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            if dst.exists() {
                Ok(())
            } else {
                Err(err.into())
            }
        }
    }
}

fn write_loose_ref_file(git_dir: &Path, ref_rel: &Path, oid: GitOid) -> Result<()> {
    let full = git_dir.join(ref_rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    write_file_locked(&full, format!("{oid}\n").as_bytes())
}

fn write_file_locked(target: &Path, bytes: &[u8]) -> Result<()> {
    let mut lock_os = target.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                Error::UnsupportedRepository(format!(
                    "Unable to create '{}': File exists.",
                    lock_path.display()
                ))
            } else {
                err.into()
            }
        })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&lock_path);
        return Err(err.into());
    }
    drop(file);
    if let Err(err) = fs::rename(&lock_path, target) {
        let _ = fs::remove_file(&lock_path);
        return Err(err.into());
    }
    Ok(())
}

fn parse_gitmodules_entries(workdir: &Path) -> Result<Vec<SubmoduleEntry>> {
    let path = workdir.join(".gitmodules");
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let file = parse_config_bytes(&bytes)?;

    let mut entries = Vec::new();
    for section in file.sections_by_name("submodule").into_iter().flatten() {
        let Some(name) = section.header().subsection_name() else {
            continue;
        };
        let Some(raw_path) = section.value("path") else {
            continue;
        };
        let path_norm = normalize_target(raw_path.as_ref());
        let url = section.value("url").map(|v| BString::from(v.to_vec()));
        let branch = section.value("branch").map(|v| BString::from(v.to_vec()));
        entries.push(SubmoduleEntry {
            name: BString::from(name.to_vec()),
            path: path_norm,
            url,
            branch,
        });
    }
    Ok(entries)
}

fn read_config_bytes(path: &Path) -> Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

fn parse_config_bytes(bytes: &[u8]) -> Result<gix::config::File<'_>> {
    gix::config::File::from_bytes_no_includes(
        bytes,
        gix::config::file::Metadata::api(),
        gix::config::file::init::Options::default(),
    )
    .map_err(|err| Error::Gix(err.to_string()))
}

fn config_submodule_url(cfg: &gix::config::File<'_>, name: &[u8]) -> Option<BString> {
    if let Ok(sub) = std::str::from_utf8(name) {
        cfg.raw_value_by("submodule", Some(sub.into()), "url")
            .ok()
            .map(|v| BString::from(v.to_vec()))
    } else {
        for section in cfg.sections_by_name("submodule").into_iter().flatten() {
            if section
                .header()
                .subsection_name()
                .is_some_and(|s| <BStr as AsRef<[u8]>>::as_ref(s) == name)
                && let Some(val) = section.value("url")
            {
                return Some(BString::from(val.to_vec()));
            }
        }
        None
    }
}

fn default_superproject_base(repo: &LocalRepository, cfg: &gix::config::File<'_>) -> BString {
    if let Ok(url) = cfg.raw_value_by("remote", Some("origin".into()), "url") {
        return BString::from(url.to_vec());
    }
    BString::from(repo.workdir().as_os_str().as_bytes())
}

fn module_default_remote(module_dir: &Path, mod_cfg: &gix::config::File<'_>) -> BString {
    if let Ok(head_bytes) = fs::read(module_dir.join("HEAD"))
        && let Some(target) = trim_newline(&head_bytes).strip_prefix(b"ref: refs/heads/")
        && let Ok(branch) = std::str::from_utf8(target)
        && let Ok(remote) = mod_cfg.raw_value_by("branch", Some(branch.into()), "remote")
    {
        return BString::from(remote.to_vec());
    }
    BString::from("origin")
}

fn resolve_submodule_url(base: &[u8], raw_url: &[u8]) -> BString {
    if !(raw_url.starts_with(b"./") || raw_url.starts_with(b"../")) {
        return BString::from(raw_url);
    }
    if let Some(rest) = base.strip_prefix(b"file://") {
        let mut p = PathBuf::from(OsStr::from_bytes(rest));
        p.push(Path::new(OsStr::from_bytes(raw_url)));
        let norm = normalize_lexical_path(&p);
        let mut out = Vec::from(b"file://".as_slice());
        out.extend_from_slice(norm.as_os_str().as_bytes());
        return BString::from(out);
    }
    let mut p = PathBuf::from(OsStr::from_bytes(base));
    p.push(Path::new(OsStr::from_bytes(raw_url)));
    let joined = normalize_lexical_path(&p);
    BString::from(joined.as_os_str().as_bytes())
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut parts: Vec<OsString> = Vec::new();
    let mut is_abs = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => is_abs = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() && parts.last().is_some_and(|p| p != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push(OsString::from(".."));
                }
            }
            Component::Normal(s) => parts.push(s.to_os_string()),
            Component::Prefix(p) => parts.push(p.as_os_str().to_os_string()),
        }
    }
    let mut out = if is_abs {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    for part in parts {
        out.push(part);
    }
    out
}

fn is_ext_url(url: &[u8]) -> bool {
    url.len() >= 5 && url[..5].eq_ignore_ascii_case(b"ext::")
}

fn reject_ext_url_in_gitmodules(url: &[u8], action: &str) -> Result<()> {
    if is_ext_url(url) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing unsafe `ext::` URL {:?} in `.gitmodules` during `{action}`",
            BString::from(url)
        )));
    }
    Ok(())
}

fn reject_ext_url_in_config(url: &[u8], action: &str) -> Result<()> {
    if is_ext_url(url) {
        return Err(Error::UnsupportedRepository(format!(
            "transport 'ext' not allowed for {:?} during `{action}`",
            BString::from(url)
        )));
    }
    Ok(())
}

fn ensure_gitmodules_urls_safe(
    workdir: &Path,
    common_dir: &Path,
    targets: &[BString],
    recursive: bool,
) -> Result<()> {
    let entries = parse_gitmodules_entries(workdir)?;
    let cfg_bytes = read_config_bytes(&common_dir.join("config"))?;
    let cfg = parse_config_bytes(&cfg_bytes)?;

    for entry in &entries {
        if let Some(url) = entry.url.as_ref() {
            reject_ext_url_in_gitmodules(url.as_slice(), "submodule update")?;
        }
        if let Some(url) = config_submodule_url(&cfg, entry.name.as_slice()) {
            reject_ext_url_in_config(url.as_slice(), "submodule update")?;
        }
    }
    for path in targets {
        if let Some(url) = config_submodule_url(&cfg, path.as_slice()) {
            reject_ext_url_in_config(url.as_slice(), "submodule update")?;
        }
        if recursive {
            let sub_dir = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));
            if fs::symlink_metadata(sub_dir.join(".git")).is_ok()
                && let Ok(sub_repo) = LocalRepository::discover_allowing_in_progress(&sub_dir)
                && let Ok(nested) = index_gitlinks(&sub_repo)
            {
                ensure_gitmodules_urls_safe(&sub_dir, sub_repo.common_dir(), &nested, true)?;
            }
        }
    }
    Ok(())
}

fn classify_local_source(url: &[u8]) -> Option<PathBuf> {
    if is_ext_url(url) {
        return None;
    }
    if let Some(rest) = url.strip_prefix(b"file://") {
        let stripped = if let Some(after_host) = rest.strip_prefix(b"localhost/") {
            let mut v = Vec::with_capacity(1 + after_host.len());
            v.push(b'/');
            v.extend_from_slice(after_host);
            v
        } else {
            rest.to_vec()
        };
        let decoded = percent_decode(&stripped);
        return Some(PathBuf::from(OsStr::from_bytes(&decoded)));
    }
    if url.starts_with(b"/") || url.starts_with(b"./") || url.starts_with(b"../") {
        return Some(PathBuf::from(OsStr::from_bytes(url)));
    }
    if url.find(b"://").is_some() {
        return None;
    }
    let first_colon = url.iter().position(|&b| b == b':');
    let first_slash = url.iter().position(|&b| b == b'/');
    if let Some(colon) = first_colon
        && first_slash.is_none_or(|slash| colon < slash)
    {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(url)))
}

fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitlinkIndexState {
    Committed(GitOid),
    Unmerged,
}

fn read_index_gitlink_states(
    repo: &LocalRepository,
) -> Result<BTreeMap<BString, GitlinkIndexState>> {
    let Some(bytes) = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
    else {
        return Ok(BTreeMap::new());
    };
    let index = decode_index_in(&bytes, repo.object_format())?;
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        if entry.mode != gix::index::entry::Mode::COMMIT {
            continue;
        }
        let path = BString::from(entry.path(&index).to_vec());
        if entry.stage_raw() != 0 {
            map.insert(path, GitlinkIndexState::Unmerged);
        } else {
            let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
            map.entry(path).or_insert(GitlinkIndexState::Committed(oid));
        }
    }
    Ok(map)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AddTarget {
    path: BString,
    name: BString,
}

fn normalize_add_path(cwd: &Path, worktree: &Path, raw: &[u8]) -> BString {
    let candidate = Path::new(OsStr::from_bytes(raw));
    if !candidate.is_absolute()
        && let Ok(canon_wt) = fs::canonicalize(worktree)
        && let Ok(canon_cwd) = fs::canonicalize(cwd)
        && let Ok(rel_cwd) = canon_cwd.strip_prefix(&canon_wt)
        && !rel_cwd.as_os_str().is_empty()
    {
        let joined = rel_cwd.join(candidate);
        let norm = normalize_lexical_path(&joined);
        return normalize_target(norm.as_os_str().as_bytes());
    }
    normalize_target(raw)
}

fn repo_leaf_name(repository: &[u8]) -> Option<BString> {
    let trimmed = trim_slashes(repository);
    let after_colon = trimmed
        .rsplit(|&byte| byte == b':' || byte == b'/')
        .next()?;
    let leaf = after_colon.strip_suffix(b".git").unwrap_or(after_colon);
    if leaf.is_empty() {
        return None;
    }
    Some(BString::from(leaf.to_vec()))
}

fn ensure_add_targets_absent(
    repo: &LocalRepository,
    target: &AddTarget,
    force: bool,
) -> Result<()> {
    let worktree = repo.workdir();
    if CheckedRoot::open(worktree)?
        .entry_kind(target.path.as_slice())?
        .is_some()
    {
        return Err(Error::UnsupportedRepository(format!(
            "submodule path {:?} already exists; git2 submodule add only records submodules it creates from nothing",
            BString::from(target.path.as_slice())
        )));
    }
    let mut modules = BString::from("modules/");
    modules.extend_from_slice(target.name.as_slice());
    if repo.meta_root()?.entry_kind(modules.as_slice())?.is_some() && !force {
        return Err(Error::UnsupportedRepository(format!(
            "module directory {:?} already exists; pass `--force` to reuse it, or remove it manually",
            BString::from(modules.as_slice())
        )));
    }
    Ok(())
}

fn validate_tokens(args: &[OsString]) -> Result<()> {
    for arg in args {
        let bytes = arg.as_bytes();
        if bytes.contains(&0) {
            return Err(Error::UnsupportedRepository(
                "submodule arguments cannot contain NUL bytes".to_owned(),
            ));
        }
        network::reject_ext_protocol_os(arg)?;
        if bytes.find(b"refs/git2").is_some() || bytes.find(b".git/git2").is_some() {
            return Err(Error::UnsupportedRepository(format!(
                "submodule argument {:?} cannot reference private `.git/git2` or `refs/git2` state",
                BString::from(bytes)
            )));
        }
    }
    Ok(())
}

fn update_targets_with_paths(
    repo: &LocalRepository,
    requested: &[BString],
) -> Result<Vec<BString>> {
    let gitlinks = index_gitlinks(repo)?;
    if requested.is_empty() {
        return Ok(gitlinks);
    }
    let mut targets = Vec::new();
    for path in gitlinks {
        if requested
            .iter()
            .any(|target| matches_target(target.as_slice(), path.as_slice()))
        {
            targets.push(path);
        }
    }
    Ok(targets)
}

fn add_option_takes_value(arg: &OsStr) -> bool {
    ["--branch", "--name", "--reference", "--depth"]
        .iter()
        .any(|opt| long_option_takes_next(arg, opt))
}

fn add_short_option_takes_value(arg: &OsStr) -> bool {
    short_option_takes_next(arg, b'b')
}

fn update_option_takes_value(arg: &OsStr) -> bool {
    ["--reference", "--depth", "--jobs"]
        .iter()
        .any(|opt| long_option_takes_next(arg, opt))
}

fn normalize_target(raw: &[u8]) -> BString {
    let trimmed = raw.strip_prefix(b"./").unwrap_or(raw);
    BString::from(trim_slashes(trimmed).to_vec())
}

fn trim_slashes(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    &bytes[..end]
}

fn matches_target(target: &[u8], path: &[u8]) -> bool {
    target == path
        || (!target.is_empty()
            && path.starts_with(target)
            && path.get(target.len()).copied() == Some(b'/'))
}

fn cwd_prefix_relative_to_workdir(workdir: &Path, cwd: &Path) -> BString {
    if let (Ok(canon_wt), Ok(canon_cwd)) = (fs::canonicalize(workdir), fs::canonicalize(cwd))
        && let Ok(rel) = canon_cwd.strip_prefix(&canon_wt)
        && !rel.as_os_str().is_empty()
    {
        return normalize_target(rel.as_os_str().as_bytes());
    }
    BString::default()
}

fn normalize_pathspecs(cwd_prefix: &[u8], raw_paths: &[OsString]) -> Vec<BString> {
    raw_paths
        .iter()
        .map(|arg| {
            let norm = normalize_target(arg.as_bytes());
            if cwd_prefix.is_empty() || arg.as_bytes().starts_with(b"/") {
                norm
            } else {
                join_display_prefix(cwd_prefix, norm.as_slice())
            }
        })
        .collect()
}

fn join_display_prefix(prefix: &[u8], rel: &[u8]) -> BString {
    if prefix.is_empty() {
        return BString::from(rel);
    }
    if rel.is_empty() {
        return BString::from(prefix);
    }
    let mut out = Vec::with_capacity(prefix.len() + 1 + rel.len());
    out.extend_from_slice(prefix);
    out.push(b'/');
    out.extend_from_slice(rel);
    BString::from(out)
}

fn strip_cwd_prefix(full_path: &[u8], cwd_prefix: &[u8]) -> BString {
    if cwd_prefix.is_empty() {
        return BString::from(full_path);
    }
    if let Some(rest) = full_path.strip_prefix(cwd_prefix)
        && let Some(stripped) = rest.strip_prefix(b"/")
    {
        return BString::from(stripped);
    }
    BString::from(full_path)
}

fn matches_any_pathspec(pathspecs: &[BString], full_path: &[u8], display_path: &[u8]) -> bool {
    if pathspecs.is_empty() {
        return true;
    }
    pathspecs.iter().any(|spec| {
        matches_target(spec.as_slice(), full_path) || matches_target(spec.as_slice(), display_path)
    })
}

fn index_gitlinks(repo: &LocalRepository) -> Result<Vec<BString>> {
    let Some(bytes) = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
    else {
        return Ok(Vec::new());
    };
    let index = decode_index_in(&bytes, repo.object_format())?;
    Ok(restore::gitlink_set(Some(&index)).into_iter().collect())
}

/// Refuse an `update` or `add` rollback when a targeted checked-out submodule is dirty.
pub(crate) fn ensure_submodules_clean(workdir: &Path, targets: &[BString]) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    for path in targets {
        check_submodule_tree_clean(workdir, path.as_slice(), path.as_slice())?;
    }
    Ok(())
}

fn check_submodule_tree_clean(
    parent_workdir: &Path,
    rel_path: &[u8],
    report_path: &[u8],
) -> Result<()> {
    let sub_dir = parent_workdir.join(Path::new(OsStr::from_bytes(rel_path)));
    match fs::symlink_metadata(&sub_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::UnsupportedRepository(format!(
                "submodule path {:?} is a symlink; refusing to inspect or update it",
                BString::from(report_path)
            )));
        }
        Ok(metadata) if !metadata.is_dir() => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    if fs::symlink_metadata(sub_dir.join(".git")).is_err() {
        return Ok(());
    }

    let sub_repo = LocalRepository::discover_allowing_in_progress(&sub_dir).map_err(|error| {
        Error::UnsupportedRepository(format!(
            "could not inspect submodule {:?}: {error}",
            BString::from(report_path)
        ))
    })?;
    let report = sub_repo.status_with_options(StatusOptions {
        find_renames: false,
        rename_threshold: None,
        untracked: UntrackedMode::Normal,
        ignored: IgnoreMode::No,
    })?;
    if !report.is_clean() {
        return Err(Error::UnsupportedRepository(format!(
            "submodule {:?} has uncommitted changes; nested worktree contents are not captured, so a submodule update could overwrite them. Commit, stash, or clean the submodule first",
            BString::from(report_path)
        )));
    }

    // Check nested gitlinks explicitly (`--ignore-submodules=none` semantics) even if `.gitmodules`
    // in the submodule sets `ignore = all` or `ignore = dirty`.
    let nested_links = index_gitlinks(&sub_repo)?;
    if !nested_links.is_empty() {
        let index_states = read_index_gitlink_states(&sub_repo)?;
        for nested in nested_links {
            if let Some(GitlinkIndexState::Committed(pinned)) = index_states.get(&nested)
                && let Some(head) = status::submodule_head_oid(&sub_dir, nested.as_slice())?
                && head != *pinned
            {
                return Err(Error::UnsupportedRepository(format!(
                    "submodule {:?} has uncommitted changes; nested worktree contents are not captured, so a submodule update could overwrite them. Commit, stash, or clean the submodule first",
                    BString::from(report_path)
                )));
            }
            check_submodule_tree_clean(&sub_dir, nested.as_slice(), report_path)?;
        }
    }
    Ok(())
}

/// Gitlink paths present in `after` but absent from `before`.
pub(crate) fn added_gitlinks(
    store: &RecoveryStore,
    before: ContentId,
    after: ContentId,
) -> Result<Vec<BString>> {
    let before = view_gitlinks(store, before)?;
    let after = view_gitlinks(store, after)?;
    Ok(after.difference(&before).cloned().collect())
}

fn view_gitlinks(store: &RecoveryStore, view_id: ContentId) -> Result<BTreeSet<BString>> {
    let view = store.read_view(view_id)?;
    let Some(index_id) = view.index else {
        return Ok(BTreeSet::new());
    };
    let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
    let index = decode_index_in(&bytes, view.object_format)?;
    Ok(restore::gitlink_set(Some(&index)))
}

/// Pair each created worktree path with the module directory name recorded in `.gitmodules`.
///
/// `--name` lets a submodule's module directory differ from its worktree path; fall back to the
/// path when the file is absent or a section cannot be found.
pub(crate) fn module_locations(workdir: &Path, paths: &[BString]) -> Vec<(BString, BString)> {
    let names = read_module_names(workdir);
    paths
        .iter()
        .map(|path| {
            let name = names
                .get(path.as_slice())
                .cloned()
                .unwrap_or_else(|| path.clone());
            (path.clone(), name)
        })
        .collect()
}

fn read_module_names(workdir: &Path) -> BTreeMap<BString, BString> {
    let Ok(bytes) = fs::read(workdir.join(".gitmodules")) else {
        return BTreeMap::new();
    };
    let Ok(file) = gix::config::File::from_bytes_no_includes(
        &bytes,
        gix::config::file::Metadata::api(),
        gix::config::file::init::Options::default(),
    ) else {
        return BTreeMap::new();
    };
    let mut names = BTreeMap::new();
    for section in file.sections_by_name("submodule").into_iter().flatten() {
        let Some(name) = section.header().subsection_name() else {
            continue;
        };
        let Some(path) = section.value("path") else {
            continue;
        };
        names.insert(BString::from(path.to_vec()), BString::from(name.to_vec()));
    }
    names
}

/// Validate that each created worktree uses the absorbed `.git`-file layout.
///
/// A non-absorbed worktree keeps its own `.git` directory, so deleting the worktree would destroy
/// nested history. Refuse before any undo/rollback mutation. The module directory itself is never
/// deleted: it holds all nested history and survives both operations.
pub(crate) fn ensure_removable_submodule_worktrees(
    workdir: &Path,
    common_dir: &Path,
    artifacts: &[(BString, BString)],
) -> Result<()> {
    for (path, name) in artifacts {
        validate_absorbed_submodule_worktree(workdir, common_dir, path, name)?;
    }
    Ok(())
}

/// Validate a submodule worktree that the delegated record proved did not exist before `add`.
///
/// Returns true when the worktree exists and is safe to remove. The absorbed `.git` marker must
/// point below the common `.git/modules/` directory so nested history survives.
pub(crate) fn validate_created_submodule(
    workdir: &Path,
    common: &Path,
    path: &BString,
) -> Result<bool> {
    checked_split(path.as_slice())?;
    let target = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: it is not a directory",
            BString::from(path.as_slice())
        )));
    }
    if fs::read_dir(&target)?.next().is_none() {
        return Ok(true);
    }
    let marker = target.join(".git");
    let marker_metadata = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(module) = expected_module_path(workdir, common, path)
                && module.is_dir()
                && crate::worktree::checkout_is_disposable_with_git_dir(&target, &module)?
            {
                return Ok(true);
            }
            return Err(Error::UnsupportedRepository(format!(
                "refusing to remove {:?} during rollback: it has no `.git` marker, so nested history cannot be proven safe. Check that the directory contains no files you need, then delete it and run the rollback again",
                BString::from(path.as_slice())
            )));
        }
        Err(error) => return Err(error.into()),
    };
    if !marker_metadata.is_file() || marker_metadata.file_type().is_symlink() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` entry is not an absorbed file",
            BString::from(path.as_slice())
        )));
    }
    let bytes = fs::read(&marker)?;
    let rest = bytes.strip_prefix(b"gitdir: ").ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file does not use the absorbed `gitdir:` form",
            BString::from(path.as_slice())
        ))
    })?;
    let value = rest.strip_suffix(b"\n").unwrap_or(rest);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file names an invalid Git directory",
            BString::from(path.as_slice())
        )));
    }
    let relative = PathBuf::from(OsStr::from_bytes(value));
    let resolved = if relative.is_absolute() {
        relative
    } else {
        target.join(relative)
    };
    let actual = fs::canonicalize(&resolved).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file points at an unavailable Git directory",
            BString::from(path.as_slice())
        ))
    })?;
    let expected_path = expected_module_path(workdir, common, path).ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: git2 cannot determine the module directory this submodule path should use",
            BString::from(path.as_slice())
        ))
    })?;
    let expected = fs::canonicalize(&expected_path).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: expected nested history in {:?}, which is unavailable",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        ))
    })?;
    if actual != expected {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file must point at {:?} so nested history survives",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        )));
    }
    if !crate::worktree::checkout_is_disposable(&target)? {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: it holds local changes or commits that are not safely elsewhere; save what you need, delete the directory, and run the rollback again",
            BString::from(path.as_slice())
        )));
    }
    Ok(true)
}

/// Resolve the Git directory that owns a submodule's objects.
///
/// A checked-out submodule's `.git` marker points at `.git/modules/<name>`; a deinitialized
/// one has no marker, so fall back to the module directory recorded in `.gitmodules`.
pub(crate) fn module_git_dir(workdir: &Path, common: &Path, path: &[u8]) -> Option<PathBuf> {
    let submodule = workdir.join(Path::new(OsStr::from_bytes(path)));
    if let Ok(Some((git_dir, _common))) = status::submodule_git_dirs(&submodule) {
        return Some(git_dir);
    }
    expected_module_path(workdir, common, &BString::from(path)).filter(|dir| dir.is_dir())
}

fn expected_module_path(workdir: &Path, common: &Path, path: &BString) -> Option<PathBuf> {
    let (_, name) = module_locations(workdir, std::slice::from_ref(path))
        .into_iter()
        .next()?;
    if checked_split(name.as_slice()).is_err() {
        return None;
    }
    Some(
        common
            .join("modules")
            .join(Path::new(OsStr::from_bytes(name.as_slice()))),
    )
}

/// Remove a validated created submodule worktree; `.git/modules/<name>` is kept.
pub(crate) fn remove_created_submodule(workdir: &Path, path: &BString) -> Result<()> {
    let root = CheckedRoot::open(workdir)?;
    if root.entry_kind(path.as_slice())?.is_some() {
        root.remove_tree_no_follow(path.as_slice())?;
    }
    Ok(())
}

/// Remove only the created submodule worktree directories; `.git/modules/<name>` is kept.
pub(crate) fn remove_created_submodule_worktrees(
    workdir: &Path,
    common_dir: &Path,
    artifacts: &[(BString, BString)],
) -> Result<()> {
    let root = CheckedRoot::open(workdir)?;
    for (path, name) in artifacts {
        validate_absorbed_submodule_worktree(workdir, common_dir, path, name)?;
        if root.entry_kind(path.as_slice())?.is_some() {
            root.remove_tree_no_follow(path.as_slice())?;
        }
    }
    Ok(())
}

fn validate_absorbed_submodule_worktree(
    workdir: &Path,
    common_dir: &Path,
    path: &BString,
    name: &BString,
) -> Result<()> {
    checked_split(path.as_slice())?;
    let target = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: it is no longer the submodule worktree created by `submodule add`",
            BString::from(path.as_slice())
        )));
    }
    let git_marker = target.join(".git");
    let marker_metadata = match fs::symlink_metadata(&git_marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::UnsupportedRepository(format!(
                "refusing to remove {:?}: it has no `.git` marker, so git2 cannot prove its nested history lives in `.git/modules`",
                BString::from(path.as_slice())
            )));
        }
        Err(error) => return Err(error.into()),
    };
    if !marker_metadata.is_file() || marker_metadata.file_type().is_symlink() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` entry is not an absorbed file. A `.git` directory keeps nested history only inside the worktree, so removing it would destroy unrecoverable commits",
            BString::from(path.as_slice())
        )));
    }
    if marker_metadata.len() > MAX_FIELD_BYTES as u64 {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` marker is unexpectedly large",
            BString::from(path.as_slice())
        )));
    }
    let bytes = fs::read(&git_marker)?;
    let rest = bytes.strip_prefix(b"gitdir: ").ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file does not use the absorbed `gitdir:` form",
            BString::from(path.as_slice())
        ))
    })?;
    let value = rest.strip_suffix(b"\n").unwrap_or(rest);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file names an invalid Git directory",
            BString::from(path.as_slice())
        )));
    }
    let relative = PathBuf::from(OsStr::from_bytes(value));
    let resolved = if relative.is_absolute() {
        relative
    } else {
        target.join(relative)
    };
    let actual = fs::canonicalize(&resolved).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file points at an unavailable Git directory",
            BString::from(path.as_slice())
        ))
    })?;
    let expected_path = common_dir
        .join("modules")
        .join(Path::new(OsStr::from_bytes(name.as_slice())));
    let expected = fs::canonicalize(&expected_path).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: expected nested history in {:?}, which is unavailable",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        ))
    })?;
    if actual != expected {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file must point at {:?} so nested history survives",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        )));
    }
    Ok(())
}

fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let from_abs = if from.is_absolute() {
        from.to_path_buf()
    } else {
        cwd.join(from)
    };
    let to_abs = if to.is_absolute() {
        to.to_path_buf()
    } else {
        cwd.join(to)
    };
    let from = fs::canonicalize(&from_abs).unwrap_or_else(|_| normalize_lexical_path(&from_abs));
    let to = fs::canonicalize(&to_abs).unwrap_or_else(|_| normalize_lexical_path(&to_abs));
    let from_parts: Vec<Component<'_>> = from.components().collect();
    let to_parts: Vec<Component<'_>> = to.components().collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..from_parts.len() {
        rel.push("..");
    }
    for part in &to_parts[common..] {
        rel.push(part.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel
    }
}
