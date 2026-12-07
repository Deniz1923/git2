//! Native byte-safe `git2 grep` without spawning `git`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

use bstr::BString;
use regex::bytes::Regex;

use crate::color::ColorWhen;
use crate::diff::AttrResolver;
use crate::object::{GitOid, ObjectKind, Tree};
use crate::options::long_option;
use crate::pathspec::{self, Pathspec};
use crate::plumbing::check_ignore::{self, IgnoreMatcher};
use crate::plumbing::ls_files::quote_git_path;
use crate::repository::{self, LocalRepository};
use crate::store::ObjectStore;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternMode {
    Basic,
    Extended,
    Fixed,
    Perl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryMode {
    Notice,
    Skip,
    Text,
}

#[derive(Debug, Clone)]
enum Expr {
    Pat(usize),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone)]
enum Tok {
    Pat(usize),
    And,
    Or,
    Not,
    LParen,
    RParen,
}

/// Run `git2 grep` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut mode = PatternMode::Basic;
    let mut ignore_case = false;
    let mut word_regexp = false;
    let mut invert_match = false;
    let mut line_number = false;
    let mut column_number = false;
    let mut count_only = false;
    let mut files_with_matches = false;
    let mut files_without_match = false;
    let mut no_filename = false;
    let mut force_filename = false;
    let mut quiet = false;
    let mut only_matching = false;
    let mut nul = false;
    let mut cached = false;
    let mut untracked = false;
    let mut no_index = false;
    let mut all_match = false;
    let mut binary_mode = BinaryMode::Notice;
    let mut before_ctx = 0_usize;
    let mut after_ctx = 0_usize;
    let mut color_choice: Option<ColorWhen> = None;
    let mut open_pager: Option<Option<OsString>> = None;

    let mut raw_tokens: Vec<Tok> = Vec::new();
    let mut raw_patterns: Vec<Vec<u8>> = Vec::new();
    let mut positionals: Vec<OsString> = Vec::new();
    let mut path_args: Vec<OsString> = Vec::new();
    let after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            path_args.extend(args[i + 1..].iter().cloned());
            break;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(
                err,
                "usage: git2 grep [<options>] [-e] <pattern> [<rev>...] [--] [<path>...]"
            )?;
            return Ok(129);
        }
        if !after_barrier && bytes == b"(" {
            raw_tokens.push(Tok::LParen);
            i += 1;
            continue;
        }
        if !after_barrier && bytes == b")" {
            raw_tokens.push(Tok::RParen);
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-E" || long_option(arg, "--extended-regexp") {
                mode = PatternMode::Extended;
            } else if bytes == b"-G" || long_option(arg, "--basic-regexp") {
                mode = PatternMode::Basic;
            } else if bytes == b"-F" || long_option(arg, "--fixed-strings") {
                mode = PatternMode::Fixed;
            } else if bytes == b"-P" || long_option(arg, "--perl-regexp") {
                mode = PatternMode::Perl;
            } else if bytes == b"-i" || long_option(arg, "--ignore-case") {
                ignore_case = true;
            } else if bytes == b"-w" || long_option(arg, "--word-regexp") {
                word_regexp = true;
            } else if bytes == b"-v" || long_option(arg, "--invert-match") {
                invert_match = true;
            } else if bytes == b"-n" || long_option(arg, "--line-number") {
                line_number = true;
            } else if long_option(arg, "--column") {
                column_number = true;
            } else if bytes == b"-c" || long_option(arg, "--count") {
                count_only = true;
            } else if bytes == b"-l"
                || long_option(arg, "--files-with-matches")
                || long_option(arg, "--name-only")
            {
                files_with_matches = true;
            } else if bytes == b"-L" || long_option(arg, "--files-without-match") {
                files_without_match = true;
            } else if bytes == b"-h" {
                no_filename = true;
            } else if bytes == b"-H" {
                force_filename = true;
            } else if bytes == b"-q" || long_option(arg, "--quiet") {
                quiet = true;
            } else if bytes == b"-o" || long_option(arg, "--only-matching") {
                only_matching = true;
            } else if bytes == b"-z" || long_option(arg, "--null") {
                nul = true;
            } else if bytes == b"-I" {
                binary_mode = BinaryMode::Skip;
            } else if bytes == b"-a" || long_option(arg, "--text") {
                binary_mode = BinaryMode::Text;
            } else if long_option(arg, "--cached") {
                cached = true;
            } else if long_option(arg, "--untracked") {
                untracked = true;
            } else if long_option(arg, "--no-index") {
                no_index = true;
            } else if long_option(arg, "--all-match") {
                all_match = true;
            } else if bytes == b"--and" {
                raw_tokens.push(Tok::And);
            } else if bytes == b"--or" {
                raw_tokens.push(Tok::Or);
            } else if bytes == b"--not" {
                raw_tokens.push(Tok::Not);
            } else if bytes == b"--color" {
                color_choice = Some(ColorWhen::Always);
            } else if long_option(arg, "--no-color") {
                color_choice = Some(ColorWhen::Never);
            } else if let Some(rest) = bytes.strip_prefix(b"--color=") {
                color_choice = Some(match rest {
                    b"always" => ColorWhen::Always,
                    b"never" => ColorWhen::Never,
                    _ => ColorWhen::Auto,
                });
            } else if bytes == b"-O" || bytes == b"--open-files-in-pager" {
                open_pager = Some(None);
            } else if let Some(rest) = bytes.strip_prefix(b"--open-files-in-pager=") {
                open_pager = Some(Some(OsStr::from_bytes(rest).to_os_string()));
            } else if bytes == b"-e" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(2);
                };
                let idx = raw_patterns.len();
                raw_patterns.push(next.as_bytes().to_vec());
                raw_tokens.push(Tok::Pat(idx));
                i += 1;
            } else if bytes == b"-f" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(2);
                };
                let content = fs::read(if Path::new(next).is_absolute() {
                    Path::new(next).to_path_buf()
                } else {
                    cwd.join(next)
                })?;
                for line in content.split(|&b| b == b'\n') {
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    if line.is_empty() {
                        continue;
                    }
                    let idx = raw_patterns.len();
                    raw_patterns.push(line.to_vec());
                    if idx > 0 {
                        raw_tokens.push(Tok::Or);
                    }
                    raw_tokens.push(Tok::Pat(idx));
                }
                i += 1;
            } else if let Some(n) = parse_context_flag(arg, args, &mut i, "-A", "--after-context")?
            {
                after_ctx = n;
            } else if let Some(n) = parse_context_flag(arg, args, &mut i, "-B", "--before-context")?
            {
                before_ctx = n;
            } else if let Some(n) = parse_context_flag(arg, args, &mut i, "-C", "--context")? {
                before_ctx = n;
                after_ctx = n;
            } else if bytes.len() > 2 && !bytes.starts_with(b"--") {
                // Clustered short flags (e.g. `-ni`, `-ln`).
                for &ch in &bytes[1..] {
                    match ch {
                        b'E' => mode = PatternMode::Extended,
                        b'G' => mode = PatternMode::Basic,
                        b'F' => mode = PatternMode::Fixed,
                        b'P' => mode = PatternMode::Perl,
                        b'i' => ignore_case = true,
                        b'w' => word_regexp = true,
                        b'v' => invert_match = true,
                        b'n' => line_number = true,
                        b'c' => count_only = true,
                        b'l' => files_with_matches = true,
                        b'L' => files_without_match = true,
                        b'h' => no_filename = true,
                        b'H' => force_filename = true,
                        b'q' => quiet = true,
                        b'o' => only_matching = true,
                        b'z' => nul = true,
                        b'I' => binary_mode = BinaryMode::Skip,
                        b'a' => binary_mode = BinaryMode::Text,
                        _ => {
                            let mut err = std::io::stderr().lock();
                            writeln!(err, "error: unknown option `-{}'", char::from(ch))?;
                            return Ok(129);
                        }
                    }
                }
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "error: unknown option `{}`", arg.to_string_lossy())?;
                return Ok(129);
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }

    if raw_patterns.is_empty() {
        let Some(first) = positionals.first() else {
            let mut err = std::io::stderr().lock();
            writeln!(err, "fatal: no pattern given")?;
            return Ok(128);
        };
        raw_patterns.push(first.as_bytes().to_vec());
        raw_tokens.push(Tok::Pat(0));
        positionals.remove(0);
    }

    let regexes: Vec<Regex> = raw_patterns
        .iter()
        .map(|p| compile_pattern(p, mode, ignore_case, word_regexp))
        .collect::<Result<Vec<_>>>()?;

    let expr = parse_expr(&raw_tokens)?;

    if no_index {
        return run_no_index(
            cwd,
            &positionals,
            &path_args,
            &regexes,
            &expr,
            invert_match,
            line_number,
            column_number,
            count_only,
            files_with_matches,
            files_without_match,
            no_filename,
            force_filename,
            quiet,
            only_matching,
            nul,
            binary_mode,
            before_ctx,
            after_ctx,
            all_match,
            color_choice,
        );
    }

    let repo = LocalRepository::discover(cwd)?;
    // Disambiguate remaining positionals (revs vs pathspecs when `--` wasn't passed).
    let mut tree_revs: Vec<String> = Vec::new();
    for pos in positionals {
        if path_args.is_empty() && !cached && !untracked {
            let s = String::from_utf8_lossy(pos.as_bytes());
            if crate::refs::resolve_revision_oid(&repo, &s, false).is_ok() {
                tree_revs.push(s.into_owned());
                continue;
            }
        }
        path_args.push(pos);
    }

    let cwd_prefix = pathspec::cwd_prefix(repo.workdir(), cwd)?;
    let cwd_prefix_bytes = cwd_prefix.as_os_str().as_bytes();
    let spec = Pathspec::parse(repo.workdir(), cwd, &path_args)?;

    let use_color = resolve_grep_color(&repo, color_choice);
    let raw_index_opt = repo
        .meta_root()?
        .read_file_raw(b"index", crate::recovery::MAX_CAS_BYTES as u64)?
        .map(|bytes| repository::decode_index_in(&bytes, repo.object_format()))
        .transpose()?;
    let index_state = raw_index_opt
        .as_ref()
        .map(|idx| repository::expand_index_from_git_dir(repo.git_dir(), idx))
        .transpose()?
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let mut attrs = AttrResolver::new(&repo.inner, &index_state);

    let mut targets: Vec<SearchTarget> = Vec::new();
    if !tree_revs.is_empty() {
        let objects = ObjectStore::open(repo.git_dir())?;
        let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
        for rev in &tree_revs {
            let tree_oid = crate::diff::tree_oid_for_revision(&repo, &mut reader, rev)?;
            let mut entries = Vec::new();
            collect_tree_entries(&mut reader, tree_oid, b"", &spec, &mut entries)?;
            for (rel, blob_oid) in entries {
                targets.push(SearchTarget {
                    prefix_label: Some(rev.as_bytes().to_vec()),
                    rel_path: rel,
                    source: TargetSource::Blob(blob_oid),
                });
            }
        }
    } else if cached {
        for entry in index_state.entries() {
            let rel = BString::from(entry.path(&index_state));
            if !spec.matches(rel.as_slice(), false) {
                continue;
            }
            if entry.mode == gix::index::entry::Mode::COMMIT {
                continue;
            }
            let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
            targets.push(SearchTarget {
                prefix_label: None,
                rel_path: rel,
                source: TargetSource::Blob(oid),
            });
        }
    } else {
        let mut tracked_set = BTreeSet::new();
        for entry in index_state.entries() {
            let rel = BString::from(entry.path(&index_state));
            tracked_set.insert(rel.clone());
            if !spec.matches(rel.as_slice(), false) {
                continue;
            }
            if entry.mode == gix::index::entry::Mode::COMMIT {
                continue;
            }
            let full_fs = repo.workdir().join(OsStr::from_bytes(rel.as_slice()));
            if fs::symlink_metadata(&full_fs).is_ok_and(|m| m.is_file()) {
                targets.push(SearchTarget {
                    prefix_label: None,
                    rel_path: rel,
                    source: TargetSource::File(full_fs),
                });
            }
        }
        if untracked {
            let matcher = IgnoreMatcher::load_for_repo(&repo)?;
            let mut work_files = Vec::new();
            walk_dir_files(repo.workdir(), b"", &mut work_files)?;
            for (rel, full_fs) in work_files {
                if tracked_set.contains(&rel) {
                    continue;
                }
                if check_ignore::find_ignore_match(&matcher, rel.as_slice(), false)
                    .is_some_and(|m| !m.is_negated)
                {
                    continue;
                }
                if !spec.matches(rel.as_slice(), false) {
                    continue;
                }
                targets.push(SearchTarget {
                    prefix_label: None,
                    rel_path: rel,
                    source: TargetSource::File(full_fs),
                });
            }
        }
    }

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;

    let show_filename = !no_filename || force_filename;

    let mut matched_files: Vec<OsString> = Vec::new();
    let mut any_match = false;
    let mut out = std::io::stdout().lock();

    for target in targets {
        let content = match &target.source {
            TargetSource::File(p) => match fs::read(p) {
                Ok(b) => b,
                Err(_) => continue,
            },
            TargetSource::Blob(oid) => match reader.read_expected(*oid, ObjectKind::Blob) {
                Ok(b) => b,
                Err(_) => continue,
            },
        };

        let is_binary = attrs.binary(target.rel_path.as_slice()).unwrap_or(false)
            || content[..content.len().min(8000)].contains(&0);
        if is_binary && binary_mode == BinaryMode::Skip {
            continue;
        }

        let display_rel = if cwd_prefix_bytes.is_empty() {
            target.rel_path.as_slice()
        } else {
            target
                .rel_path
                .strip_prefix(cwd_prefix_bytes)
                .unwrap_or(target.rel_path.as_slice())
        };
        let display_name = if let Some(prefix) = &target.prefix_label {
            [prefix.as_slice(), b":", display_rel].concat()
        } else {
            display_rel.to_vec()
        };

        let file_matched = search_file_bytes(
            &mut out,
            &display_name,
            &content,
            is_binary && binary_mode == BinaryMode::Notice,
            &regexes,
            &expr,
            invert_match,
            line_number,
            column_number,
            count_only,
            files_with_matches,
            files_without_match,
            show_filename,
            quiet,
            only_matching,
            nul,
            before_ctx,
            after_ctx,
            all_match,
            use_color,
        )?;
        if file_matched {
            any_match = true;
            if let TargetSource::File(p) = &target.source {
                matched_files.push(p.as_os_str().to_os_string());
            }
            if quiet {
                return Ok(0);
            }
        }
    }

    if any_match && let Some(pager_opt) = open_pager {
        let cmd_str = pager_opt.unwrap_or_else(|| OsString::from("less"));
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("{} \"$@\"", cmd_str.to_string_lossy()))
            .arg("sh")
            .args(&matched_files)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let status = cmd.status()?;
        return Ok(status.code().unwrap_or(1));
    }

    Ok(i32::from(!any_match))
}

#[derive(Debug)]
struct SearchTarget {
    prefix_label: Option<Vec<u8>>,
    rel_path: BString,
    source: TargetSource,
}

#[derive(Debug)]
enum TargetSource {
    File(std::path::PathBuf),
    Blob(crate::object::GitOid),
}

fn collect_tree_entries(
    reader: &mut crate::store::BoundedReader,
    tree_oid: crate::object::GitOid,
    prefix: &[u8],
    spec: &Pathspec,
    out: &mut Vec<(BString, crate::object::GitOid)>,
) -> Result<()> {
    let raw = reader.read_expected(tree_oid, ObjectKind::Tree)?;
    let tree = Tree::parse_in(&raw, tree_oid.format())?;
    for entry in tree.entries {
        let full = if prefix.is_empty() {
            entry.name.to_vec()
        } else {
            [prefix, b"/", entry.name.as_slice()].concat()
        };
        if entry.mode == crate::object::TreeMode::Directory {
            collect_tree_entries(reader, entry.oid, &full, spec, out)?;
        } else if entry.mode != crate::object::TreeMode::Gitlink && spec.matches(&full, false) {
            out.push((BString::from(full), entry.oid));
        }
    }
    Ok(())
}

fn walk_dir_files(
    dir: &Path,
    rel: &[u8],
    out: &mut Vec<(BString, std::path::PathBuf)>,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        if name.as_bytes() == b".git" {
            continue;
        }
        let child_rel = if rel.is_empty() {
            name.as_bytes().to_vec()
        } else {
            [rel, b"/", name.as_bytes()].concat()
        };
        let ft = entry.file_type()?;
        if ft.is_dir() {
            walk_dir_files(&entry.path(), &child_rel, out)?;
        } else if ft.is_file() {
            out.push((BString::from(child_rel), entry.path()));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn run_no_index(
    cwd: &Path,
    positionals: &[OsString],
    path_args: &[OsString],
    regexes: &[Regex],
    expr: &Expr,
    invert_match: bool,
    line_number: bool,
    column_number: bool,
    count_only: bool,
    files_with_matches: bool,
    files_without_match: bool,
    no_filename: bool,
    force_filename: bool,
    quiet: bool,
    only_matching: bool,
    nul: bool,
    binary_mode: BinaryMode,
    before_ctx: usize,
    after_ctx: usize,
    all_match: bool,
    color_choice: Option<ColorWhen>,
) -> Result<i32> {
    let mut roots: Vec<OsString> = positionals.to_vec();
    roots.extend(path_args.iter().cloned());
    if roots.is_empty() {
        roots.push(OsString::from("."));
    }
    let mut files = Vec::new();
    for root in roots {
        let p = if Path::new(&root).is_absolute() {
            Path::new(&root).to_path_buf()
        } else {
            cwd.join(&root)
        };
        if p.is_file() {
            files.push((BString::from(root.as_bytes()), p));
        } else if p.is_dir() {
            walk_dir_files(&p, root.as_bytes(), &mut files)?;
        }
    }
    let use_color = color_choice == Some(ColorWhen::Always);
    let _ = force_filename;
    let show_filename = !no_filename;
    let mut out = std::io::stdout().lock();
    let mut any_match = false;
    for (rel, full) in files {
        let Ok(content) = fs::read(&full) else {
            continue;
        };
        let is_binary = content[..content.len().min(8000)].contains(&0);
        if is_binary && binary_mode == BinaryMode::Skip {
            continue;
        }
        let matched = search_file_bytes(
            &mut out,
            rel.as_slice(),
            &content,
            is_binary && binary_mode == BinaryMode::Notice,
            regexes,
            expr,
            invert_match,
            line_number,
            column_number,
            count_only,
            files_with_matches,
            files_without_match,
            show_filename,
            quiet,
            only_matching,
            nul,
            before_ctx,
            after_ctx,
            all_match,
            use_color,
        )?;
        if matched {
            any_match = true;
            if quiet {
                return Ok(0);
            }
        }
    }
    Ok(i32::from(!any_match))
}

#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines
)]
fn search_file_bytes(
    out: &mut impl std::io::Write,
    display_name: &[u8],
    content: &[u8],
    binary_notice: bool,
    regexes: &[Regex],
    expr: &Expr,
    invert_match: bool,
    line_number: bool,
    column_number: bool,
    count_only: bool,
    files_with_matches: bool,
    files_without_match: bool,
    show_filename: bool,
    quiet: bool,
    only_matching: bool,
    nul: bool,
    before_ctx: usize,
    after_ctx: usize,
    all_match: bool,
    use_color: bool,
) -> Result<bool> {
    if binary_notice {
        let mut seen_pats = vec![false; regexes.len()];
        let matched = split_lines_no_trailing_empty(content)
            .into_iter()
            .any(|line| eval_expr_with_seen(expr, regexes, line, &mut seen_pats))
            ^ invert_match;
        if matched {
            if !quiet && !files_without_match {
                if files_with_matches {
                    write_display_path(out, display_name, nul)?;
                    out.write_all(if nul { b"\0" } else { b"\n" })?;
                } else {
                    out.write_all(b"Binary file ")?;
                    write_display_path(out, display_name, nul)?;
                    out.write_all(b" matches\n")?;
                }
            }
            return Ok(true);
        }
        if files_without_match && !quiet {
            write_display_path(out, display_name, nul)?;
            out.write_all(if nul { b"\0" } else { b"\n" })?;
        }
        return Ok(false);
    }

    let lines = split_lines_no_trailing_empty(content);
    let mut line_hits = Vec::with_capacity(lines.len());
    let mut seen_pats = vec![false; regexes.len()];

    for &line in &lines {
        let raw_hit = eval_expr_with_seen(expr, regexes, line, &mut seen_pats);
        line_hits.push(raw_hit ^ invert_match);
    }

    let file_matches = if all_match {
        seen_pats.iter().all(|&s| s) && line_hits.iter().any(|&h| h)
    } else {
        line_hits.iter().any(|&h| h)
    };

    if files_without_match {
        if !file_matches && !quiet {
            write_display_path(out, display_name, nul)?;
            out.write_all(if nul { b"\0" } else { b"\n" })?;
        }
        return Ok(!file_matches);
    }

    if !file_matches {
        return Ok(false);
    }
    if quiet {
        return Ok(true);
    }
    if files_with_matches {
        write_display_path(out, display_name, nul)?;
        out.write_all(if nul { b"\0" } else { b"\n" })?;
        return Ok(true);
    }

    let match_count = line_hits.iter().filter(|&&h| h).count();
    if count_only {
        if show_filename {
            write_display_path(out, display_name, nul)?;
            out.write_all(if nul { b"\0" } else { b":" })?;
        }
        writeln!(out, "{match_count}")?;
        return Ok(true);
    }

    let mut include = vec![false; lines.len()];
    for (idx, &hit) in line_hits.iter().enumerate() {
        if hit {
            let start = idx.saturating_sub(before_ctx);
            let end = (idx + after_ctx).min(lines.len().saturating_sub(1));
            for slot in &mut include[start..=end] {
                *slot = true;
            }
        }
    }

    for (idx, (&line, &inc)) in lines.iter().zip(include.iter()).enumerate() {
        if !inc {
            continue;
        }
        let is_hit = line_hits[idx];
        let sep = if nul {
            b"\0".as_slice()
        } else if is_hit {
            b":".as_slice()
        } else {
            b"-".as_slice()
        };

        if only_matching && is_hit && !invert_match {
            for re in regexes {
                for m in re.find_iter(line) {
                    write_line_prefix(
                        out,
                        display_name,
                        show_filename,
                        line_number,
                        if column_number {
                            Some(m.start() + 1)
                        } else {
                            None
                        },
                        idx + 1,
                        sep,
                        nul,
                    )?;
                    if use_color {
                        out.write_all(b"\x1b[1;31m")?;
                        out.write_all(m.as_bytes())?;
                        out.write_all(b"\x1b[m")?;
                    } else {
                        out.write_all(m.as_bytes())?;
                    }
                    out.write_all(b"\n")?;
                }
            }
            continue;
        }

        let col = if column_number && is_hit && !invert_match {
            regexes
                .iter()
                .filter_map(|re| re.find(line).map(|m| m.start() + 1))
                .min()
        } else {
            None
        };
        write_line_prefix(
            out,
            display_name,
            show_filename,
            line_number,
            col,
            idx + 1,
            sep,
            nul,
        )?;
        if use_color && is_hit && !invert_match {
            write_colored_line(out, line, regexes)?;
        } else {
            out.write_all(line)?;
        }
        out.write_all(b"\n")?;
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn write_line_prefix(
    out: &mut impl std::io::Write,
    display_name: &[u8],
    show_filename: bool,
    line_number: bool,
    column: Option<usize>,
    line_idx: usize,
    sep: &[u8],
    nul: bool,
) -> Result<()> {
    if show_filename {
        write_display_path(out, display_name, nul)?;
        out.write_all(sep)?;
    }
    if line_number {
        write!(out, "{line_idx}")?;
        out.write_all(sep)?;
    }
    if let Some(c) = column {
        write!(out, "{c}")?;
        out.write_all(sep)?;
    }
    Ok(())
}

fn write_display_path(out: &mut impl std::io::Write, path: &[u8], nul: bool) -> Result<()> {
    if nul {
        out.write_all(path)?;
    } else {
        out.write_all(&quote_git_path(path))?;
    }
    Ok(())
}

fn write_colored_line(out: &mut impl std::io::Write, line: &[u8], regexes: &[Regex]) -> Result<()> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for re in regexes {
        for m in re.find_iter(line) {
            if m.start() < m.end() {
                ranges.push((m.start(), m.end()));
            }
        }
    }
    ranges.sort_unstable();
    let mut pos = 0;
    for (s, e) in ranges {
        if s < pos {
            continue;
        }
        out.write_all(&line[pos..s])?;
        out.write_all(b"\x1b[1;31m")?;
        out.write_all(&line[s..e])?;
        out.write_all(b"\x1b[m")?;
        pos = e;
    }
    out.write_all(&line[pos..])?;
    Ok(())
}

fn split_lines_no_trailing_empty(content: &[u8]) -> Vec<&[u8]> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&[u8]> = content.split(|&b| b == b'\n').collect();
    if content.ends_with(b"\n") {
        lines.pop();
    }
    lines
}

fn resolve_grep_color(_repo: &LocalRepository, explicit: Option<ColorWhen>) -> bool {
    let when = explicit.unwrap_or(ColorWhen::Auto);
    match when {
        ColorWhen::Always => true,
        ColorWhen::Never => false,
        ColorWhen::Auto => std::io::IsTerminal::is_terminal(&std::io::stdout()),
    }
}

fn parse_context_flag(
    arg: &OsString,
    args: &[OsString],
    i: &mut usize,
    short: &str,
    long: &str,
) -> Result<Option<usize>> {
    let bytes = arg.as_bytes();
    if bytes == short.as_bytes() || bytes == long.as_bytes() {
        let Some(next) = args.get(*i + 1) else {
            return Err(Error::UnsupportedRepository(format!(
                "option `{long}` requires a number"
            )));
        };
        let n = next
            .to_string_lossy()
            .parse::<usize>()
            .map_err(|_| Error::UnsupportedRepository(format!("invalid `{long}` value")))?;
        *i += 1;
        return Ok(Some(n));
    }
    if let Some(rest) = bytes.strip_prefix(short.as_bytes())
        && rest.iter().all(u8::is_ascii_digit)
        && !rest.is_empty()
    {
        let n = std::str::from_utf8(rest)
            .unwrap_or("0")
            .parse::<usize>()
            .unwrap_or(0);
        return Ok(Some(n));
    }
    let eq_prefix = [long.as_bytes(), b"="].concat();
    if let Some(rest) = bytes.strip_prefix(eq_prefix.as_slice()) {
        let n = std::str::from_utf8(rest)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or_else(|| Error::UnsupportedRepository(format!("invalid `{long}` value")))?;
        return Ok(Some(n));
    }
    Ok(None)
}

fn compile_pattern(
    raw: &[u8],
    mode: PatternMode,
    ignore_case: bool,
    word_regexp: bool,
) -> Result<Regex> {
    let mut pat = match mode {
        PatternMode::Fixed => regex::escape(&bytes_to_regex_escaped(raw)),
        PatternMode::Extended | PatternMode::Perl => bytes_to_regex_escaped(raw),
        PatternMode::Basic => translate_bre(&bytes_to_regex_escaped(raw)),
    };
    if word_regexp {
        pat = format!(r"\b(?:{pat})\b");
    }
    let mut builder = regex::bytes::RegexBuilder::new(&pat);
    builder.case_insensitive(ignore_case);
    builder.unicode(false);
    builder
        .build()
        .map_err(|e| Error::UnsupportedRepository(format!("invalid grep pattern: {e}")))
}

fn bytes_to_regex_escaped(raw: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b < 0x80 {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}

fn translate_bre(bre: &str) -> String {
    let mut out = String::with_capacity(bre.len());
    let chars: Vec<char> = bre.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if matches!(next, '(' | ')' | '{' | '}' | '+' | '?' | '|') {
                out.push(next);
            } else {
                out.push('\\');
                out.push(next);
            }
            i += 2;
            continue;
        }
        if matches!(c, '(' | ')' | '{' | '}' | '+' | '?' | '|') {
            out.push('\\');
        }
        out.push(c);
        i += 1;
    }
    out
}

fn parse_expr(tokens: &[Tok]) -> Result<Expr> {
    // Implicit OR between adjacent pattern atoms when no boolean operator was provided.
    let mut normalized: Vec<Tok> = Vec::new();
    for tok in tokens {
        if let Some(prev) = normalized.last()
            && matches!(prev, Tok::Pat(_) | Tok::RParen)
            && matches!(tok, Tok::Pat(_) | Tok::Not | Tok::LParen)
        {
            normalized.push(Tok::Or);
        }
        normalized.push(tok.clone());
    }
    let mut pos = 0;
    parse_or(&normalized, &mut pos)
}

fn parse_or(toks: &[Tok], pos: &mut usize) -> Result<Expr> {
    let mut lhs = parse_and(toks, pos)?;
    while matches!(toks.get(*pos), Some(Tok::Or)) {
        *pos += 1;
        let rhs = parse_and(toks, pos)?;
        lhs = Expr::Or(Box::new(lhs), Box::new(rhs));
    }
    Ok(lhs)
}

fn parse_and(toks: &[Tok], pos: &mut usize) -> Result<Expr> {
    let mut lhs = parse_unary(toks, pos)?;
    while matches!(toks.get(*pos), Some(Tok::And)) {
        *pos += 1;
        let rhs = parse_unary(toks, pos)?;
        lhs = Expr::And(Box::new(lhs), Box::new(rhs));
    }
    Ok(lhs)
}

fn parse_unary(toks: &[Tok], pos: &mut usize) -> Result<Expr> {
    if matches!(toks.get(*pos), Some(Tok::Not)) {
        *pos += 1;
        return Ok(Expr::Not(Box::new(parse_unary(toks, pos)?)));
    }
    parse_primary(toks, pos)
}

fn parse_primary(toks: &[Tok], pos: &mut usize) -> Result<Expr> {
    match toks.get(*pos) {
        Some(Tok::Pat(idx)) => {
            *pos += 1;
            Ok(Expr::Pat(*idx))
        }
        Some(Tok::LParen) => {
            *pos += 1;
            let inner = parse_or(toks, pos)?;
            if !matches!(toks.get(*pos), Some(Tok::RParen)) {
                return Err(Error::UnsupportedRepository(
                    "unmatched `(` in grep expression".to_owned(),
                ));
            }
            *pos += 1;
            Ok(inner)
        }
        _ => Err(Error::UnsupportedRepository(
            "malformed grep boolean expression".to_owned(),
        )),
    }
}

fn eval_expr_with_seen(expr: &Expr, regexes: &[Regex], line: &[u8], seen: &mut [bool]) -> bool {
    match expr {
        Expr::Pat(idx) => {
            let hit = regexes[*idx].is_match(line);
            if hit {
                seen[*idx] = true;
            }
            hit
        }
        Expr::Not(inner) => !eval_expr_with_seen(inner, regexes, line, seen),
        Expr::And(a, b) => {
            let la = eval_expr_with_seen(a, regexes, line, seen);
            let lb = eval_expr_with_seen(b, regexes, line, seen);
            la && lb
        }
        Expr::Or(a, b) => {
            let la = eval_expr_with_seen(a, regexes, line, seen);
            let lb = eval_expr_with_seen(b, regexes, line, seen);
            la || lb
        }
    }
}
