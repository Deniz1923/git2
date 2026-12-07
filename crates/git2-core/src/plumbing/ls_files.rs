//! Native `git2 ls-files` without spawning `git`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;

use crate::object::{ObjectKind, hash_object_in};
use crate::options::long_option;
use crate::pathspec::{self, Pathspec};
use crate::plumbing::check_ignore::{self, IgnoreMatcher};
use crate::repository::{self, LocalRepository};
use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

type LsFileRow = (Option<&'static str>, Option<(u32, String, u8)>, BString);

/// Run `git2 ls-files` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut cached = false;
    let mut deleted = false;
    let mut modified = false;
    let mut others = false;
    let mut ignored = false;
    let mut unmerged = false;
    let mut stage = false;
    let mut show_tags = false;
    let mut exclude_standard = false;
    let mut error_unmatch = false;
    let mut full_name = false;
    let mut sparse = false;
    let mut nul = false;
    let mut abbrev: Option<usize> = None;
    let mut extra_excludes: Vec<Vec<u8>> = Vec::new();
    let mut raw_paths: Vec<OsString> = Vec::new();
    let mut after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 ls-files [<options>] [<file>...]")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-c" || long_option(arg, "--cached") {
                cached = true;
            } else if bytes == b"-d" || long_option(arg, "--deleted") {
                deleted = true;
            } else if bytes == b"-m" || long_option(arg, "--modified") {
                modified = true;
            } else if bytes == b"-o" || long_option(arg, "--others") {
                others = true;
            } else if bytes == b"-i" || long_option(arg, "--ignored") {
                ignored = true;
            } else if bytes == b"-u" || long_option(arg, "--unmerged") {
                unmerged = true;
            } else if bytes == b"-s" || long_option(arg, "--stage") {
                stage = true;
            } else if bytes == b"-t" {
                show_tags = true;
            } else if bytes == b"-z" {
                nul = true;
            } else if long_option(arg, "--exclude-standard") {
                exclude_standard = true;
            } else if long_option(arg, "--error-unmatch") {
                error_unmatch = true;
            } else if long_option(arg, "--full-name") {
                full_name = true;
            } else if long_option(arg, "--sparse") {
                sparse = true;
            } else if bytes == b"--abbrev" {
                abbrev = Some(7);
            } else if let Some(rest) = bytes.strip_prefix(b"--abbrev=") {
                abbrev = Some(
                    std::str::from_utf8(rest)
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or_else(|| {
                            Error::UnsupportedRepository("invalid --abbrev".to_owned())
                        })?,
                );
            } else if let Some(pat) = bytes.strip_prefix(b"--exclude=") {
                extra_excludes.push(pat.to_vec());
            } else if bytes == b"-x" || bytes == b"--exclude" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(129);
                };
                extra_excludes.push(next.as_bytes().to_vec());
                i += 1;
            } else if let Some(file) = bytes.strip_prefix(b"--exclude-from=") {
                if let Ok(content) = fs::read(OsStr::from_bytes(file)) {
                    for line in content.split(|&b| b == b'\n') {
                        let line = line.strip_suffix(b"\r").unwrap_or(line);
                        if !line.is_empty() && !line.starts_with(b"#") {
                            extra_excludes.push(line.to_vec());
                        }
                    }
                }
            } else if bytes == b"-X" || bytes == b"--exclude-from" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(129);
                };
                if let Ok(content) = fs::read(next) {
                    for line in content.split(|&b| b == b'\n') {
                        let line = line.strip_suffix(b"\r").unwrap_or(line);
                        if !line.is_empty() && !line.starts_with(b"#") {
                            extra_excludes.push(line.to_vec());
                        }
                    }
                }
                i += 1;
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "error: unknown option `{}`", arg.to_string_lossy())?;
                return Ok(129);
            }
            i += 1;
            continue;
        }
        raw_paths.push(arg.clone());
        i += 1;
    }

    if !cached && !deleted && !modified && !others && !unmerged && !stage {
        cached = true;
    }

    let repo = LocalRepository::discover(cwd)?;
    let cwd_prefix = pathspec::cwd_prefix(repo.workdir(), cwd)?;
    let cwd_prefix_bytes = cwd_prefix.as_os_str().as_bytes();
    let spec = Pathspec::parse(repo.workdir(), cwd, &raw_paths)?;

    let raw_index = match repo
        .meta_root()?
        .read_file_raw(b"index", crate::recovery::MAX_CAS_BYTES as u64)?
    {
        Some(bytes) => Some(repository::decode_index_in(&bytes, repo.object_format())?),
        None => None,
    };
    let index = match raw_index {
        Some(idx) if !sparse => Some(repository::expand_index_from_git_dir(repo.git_dir(), &idx)?),
        other => other,
    };

    let mut items: Vec<LsFileRow> = Vec::new();
    let mut tracked_set: BTreeSet<BString> = BTreeSet::new();

    if let Some(idx) = &index {
        for entry in idx.entries() {
            let path = BString::from(entry.path(idx));
            tracked_set.insert(path.clone());
            if !spec.matches(path.as_slice(), false) {
                continue;
            }
            let st = u8::try_from(entry.stage_raw()).unwrap_or(0);
            let mode = entry.mode.bits();
            let oid_hex = {
                let full = entry.id.to_hex().to_string();
                match abbrev {
                    Some(n) => full[..full.len().min(n.max(4))].to_owned(),
                    None => full,
                }
            };

            if unmerged {
                if st > 0 {
                    items.push((show_tags.then_some("M"), Some((mode, oid_hex, st)), path));
                }
                continue;
            }

            if (cached || stage) && !deleted && !modified && !ignored {
                let tag = if st > 0 { "M" } else { "H" };
                items.push((
                    show_tags.then_some(tag),
                    stage.then_some((mode, oid_hex.clone(), st)),
                    path.clone(),
                ));
            } else {
                let full_fs = repo.workdir().join(OsStr::from_bytes(path.as_slice()));
                let meta = fs::symlink_metadata(&full_fs).ok();
                if deleted && meta.is_none() {
                    items.push((
                        show_tags.then_some("R"),
                        stage.then_some((mode, oid_hex.clone(), st)),
                        path.clone(),
                    ));
                }
                if modified && let Some(m) = &meta {
                    let is_mod = entry_is_modified(&repo, &full_fs, m, entry)?;
                    if is_mod {
                        items.push((
                            show_tags.then_some("C"),
                            stage.then_some((mode, oid_hex.clone(), st)),
                            path.clone(),
                        ));
                    }
                }
            }
        }
    }

    if others {
        let matcher = if exclude_standard {
            Some(IgnoreMatcher::load_for_repo(&repo)?)
        } else {
            None
        };
        let mut untracked = Vec::new();
        walk_worktree(repo.workdir(), b"", &mut untracked)?;
        for (rel, is_dir) in untracked {
            if is_dir || tracked_set.contains(&rel) {
                continue;
            }
            if !spec.matches(rel.as_slice(), false) {
                continue;
            }
            let is_excluded = matcher
                .as_ref()
                .and_then(|m| check_ignore::find_ignore_match(m, rel.as_slice(), false))
                .is_some_and(|m| !m.is_negated)
                || extra_excludes
                    .iter()
                    .any(|pat| super::describe::wildmatch(pat, rel.as_slice()));
            if (ignored && is_excluded) || (!ignored && !is_excluded) {
                items.push((show_tags.then_some("?"), None, rel));
            }
        }
    }

    if error_unmatch && !raw_paths.is_empty() && items.is_empty() {
        let mut err = std::io::stderr().lock();
        writeln!(
            err,
            "error: pathspec '{}' did not match any file(s) known to git",
            raw_paths[0].to_string_lossy()
        )?;
        return Ok(1);
    }

    let mut out = std::io::stdout().lock();
    for (tag, stage_info, rel) in items {
        let display = if full_name {
            rel.as_slice()
        } else if !cwd_prefix_bytes.is_empty() {
            let mut p = cwd_prefix_bytes;
            if !p.ends_with(b"/") {
                p = cwd_prefix_bytes;
            }
            rel.strip_prefix(p).unwrap_or(rel.as_slice())
        } else {
            rel.as_slice()
        };
        if let Some(t) = tag {
            write!(out, "{t} ")?;
        }
        if let Some((mode, oid_hex, st)) = stage_info {
            write!(out, "{mode:06o} {oid_hex} {st}\t")?;
        }
        if nul {
            out.write_all(display)?;
            out.write_all(b"\0")?;
        } else {
            let quoted = quote_git_path(display);
            out.write_all(&quoted)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(0)
}

fn entry_is_modified(
    repo: &LocalRepository,
    full_fs: &Path,
    meta: &fs::Metadata,
    entry: &gix::index::Entry,
) -> Result<bool> {
    let actual_bytes = if meta.file_type().is_symlink() {
        fs::read_link(full_fs)?
            .into_os_string()
            .into_encoded_bytes()
    } else if meta.is_file() {
        fs::read(full_fs)?
    } else {
        return Ok(false);
    };
    let actual_oid = hash_object_in(ObjectKind::Blob, &actual_bytes, repo.object_format());
    let expected_oid = crate::object::GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
    Ok(actual_oid != expected_oid)
}

fn walk_worktree(dir: &Path, rel: &[u8], out: &mut Vec<(BString, bool)>) -> Result<()> {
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
            walk_worktree(&entry.path(), &child_rel, out)?;
        } else {
            out.push((BString::from(child_rel), false));
        }
    }
    Ok(())
}

/// Quote a path using Git's C-style quoting when non-ASCII or control chars are present.
pub(crate) fn quote_git_path(bytes: &[u8]) -> Vec<u8> {
    let needs_quote = bytes
        .iter()
        .any(|&b| b < 0x20 || b == 0x7f || b >= 0x80 || b == b'\\' || b == b'"');
    if !needs_quote {
        return bytes.to_vec();
    }
    let _ = escape_path_bytes; // keep helper linkage
    let mut out = Vec::with_capacity(bytes.len() + 4);
    out.push(b'"');
    for &b in bytes {
        match b {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'"' => out.extend_from_slice(b"\\\""),
            0x20..=0x7e => out.push(b),
            other => {
                // Git uses 3-digit octal escapes inside double quotes (`\377`).
                let d0 = b'0' + (other >> 6);
                let d1 = b'0' + ((other >> 3) & 7);
                let d2 = b'0' + (other & 7);
                out.push(b'\\');
                out.push(d0);
                out.push(d1);
                out.push(d2);
            }
        }
    }
    out.push(b'"');
    out
}
