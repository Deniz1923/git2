//! Native read-only `git2 reflog` (`show`, `list`, `exists`) without spawning `git`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;

use crate::options::long_option;
use crate::recovery::RefStorage;
use crate::reflog;
use crate::reftable;
use crate::repository::LocalRepository;
use crate::store::ObjectStore;
use crate::{Error, Result};

/// Run read-only `git2 reflog` in `cwd`.
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut subcmd = "show";
    let mut rest_start = 0;

    for (idx, arg) in args.iter().enumerate() {
        let bytes = arg.as_bytes();
        if bytes == b"-h" || bytes == b"--help" {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 reflog [show|list|exists] [<options>]")?;
            return Ok(129);
        }
        if !bytes.starts_with(b"-") {
            match bytes {
                b"show" => {
                    subcmd = "show";
                    rest_start = idx + 1;
                }
                b"list" => {
                    subcmd = "list";
                    rest_start = idx + 1;
                }
                b"exists" => {
                    subcmd = "exists";
                    rest_start = idx + 1;
                }
                _ => {
                    subcmd = "show";
                    rest_start = idx;
                }
            }
            break;
        }
    }

    let repo = LocalRepository::discover(cwd)?;
    let rest = &args[rest_start..];
    match subcmd {
        "list" => run_list(&repo),
        "exists" => run_exists(&repo, rest),
        _ => run_show(&repo, args, rest),
    }
}

fn run_list(repo: &LocalRepository) -> Result<i32> {
    let mut names = BTreeSet::new();
    match repo.ref_storage() {
        RefStorage::Files => {
            let logs_dir = repo.common_dir().join("logs");
            if logs_dir.is_dir() {
                collect_log_files(&logs_dir, b"", &mut names)?;
            }
            if repo.layout().is_linked() && repo.git_dir().join("logs/HEAD").is_file() {
                names.insert(BString::from(b"HEAD".as_slice()));
            }
        }
        RefStorage::Reftable => {
            let stack = reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
            for name in stack.logs.keys() {
                names.insert(name.clone());
            }
        }
    }
    let mut out = std::io::stdout().lock();
    for name in names {
        out.write_all(name.as_slice())?;
        out.write_all(b"\n")?;
    }
    Ok(0)
}

fn collect_log_files(dir: &Path, prefix: &[u8], out: &mut BTreeSet<BString>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        let rel = if prefix.is_empty() {
            name_bytes.to_vec()
        } else {
            [prefix, b"/", name_bytes].concat()
        };
        if entry.file_type()?.is_dir() {
            collect_log_files(&entry.path(), &rel, out)?;
        } else if entry.file_type()?.is_file() {
            out.insert(BString::from(rel));
        }
    }
    Ok(())
}

fn run_exists(repo: &LocalRepository, rest: &[OsString]) -> Result<i32> {
    let Some(raw) = rest.iter().find(|a| !a.as_bytes().starts_with(b"-")) else {
        let mut err = std::io::stderr().lock();
        writeln!(err, "usage: git2 reflog exists <ref>")?;
        return Ok(129);
    };
    let full = resolve_ref_name_for_reflog(repo, raw.as_bytes())?;
    let exists = reflog::read_reflog(repo, full.as_slice())?.is_some_and(|e| !e.is_empty());
    Ok(i32::from(!exists))
}

#[allow(clippy::too_many_lines)]
fn run_show(repo: &LocalRepository, full_args: &[OsString], _rest: &[OsString]) -> Result<i32> {
    let mut max_count: Option<usize> = None;
    let mut target_ref: Option<OsString> = None;
    let mut all = false;
    let mut i = 0;
    let mut after_barrier = false;
    let skip_subcmd = full_args.first().is_some_and(|a| a.as_bytes() == b"show");
    if skip_subcmd {
        i = 1;
    }

    while i < full_args.len() {
        let arg = &full_args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"--all" {
                all = true;
            } else if bytes == b"-n" || long_option(arg, "--max-count") {
                if let Some(next) = full_args.get(i + 1)
                    && let Ok(n) = next.to_string_lossy().parse::<usize>()
                {
                    max_count = Some(n);
                    i += 1;
                }
            } else if let Some(rest) = bytes.strip_prefix(b"-n")
                && let Ok(n) = std::str::from_utf8(rest).unwrap_or("").parse::<usize>()
            {
                max_count = Some(n);
            } else if let Some(rest) = bytes.strip_prefix(b"-")
                && rest.iter().all(u8::is_ascii_digit)
                && let Ok(n) = std::str::from_utf8(rest).unwrap_or("").parse::<usize>()
            {
                max_count = Some(n);
            }
            i += 1;
            continue;
        }
        if target_ref.is_none() {
            target_ref = Some(arg.clone());
        }
        i += 1;
    }

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    let abbrev = super::rev_parse::configured_abbrev_len(repo);

    if all {
        let mut names = BTreeSet::new();
        match repo.ref_storage() {
            RefStorage::Files => {
                let logs_dir = repo.common_dir().join("logs");
                if logs_dir.is_dir() {
                    collect_log_files(&logs_dir, b"", &mut names)?;
                }
            }
            RefStorage::Reftable => {
                let stack = reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
                for name in stack.logs.keys() {
                    names.insert(name.clone());
                }
            }
        }
        let mut out = std::io::stdout().lock();
        let mut printed = 0_usize;
        for refname in names {
            let Some(entries) = reflog::read_reflog(repo, refname.as_slice())? else {
                continue;
            };
            let display_ref = short_reflog_display(refname.as_slice());
            for (idx, entry) in entries.iter().enumerate() {
                if max_count.is_some_and(|limit| printed >= limit) {
                    return Ok(0);
                }
                let hex = reader.unique_prefix(entry.new_oid, abbrev);
                write!(out, "{hex} ")?;
                out.write_all(display_ref)?;
                write!(out, "@{{{idx}}}: ")?;
                out.write_all(entry.message.as_slice())?;
                out.write_all(b"\n")?;
                printed += 1;
            }
        }
        return Ok(0);
    }

    let raw_target = target_ref
        .as_ref()
        .map_or(b"HEAD".as_slice(), |s| s.as_bytes());
    let full = resolve_ref_name_for_reflog(repo, raw_target)?;
    let display_ref = if raw_target == b"HEAD" {
        b"HEAD".as_slice()
    } else {
        short_reflog_display(full.as_slice())
    };
    let entries = reflog::read_reflog(repo, full.as_slice())?.unwrap_or_default();
    let mut out = std::io::stdout().lock();
    for (idx, entry) in entries.iter().enumerate() {
        if max_count.is_some_and(|limit| idx >= limit) {
            break;
        }
        let hex = reader.unique_prefix(entry.new_oid, abbrev);
        write!(out, "{hex} ")?;
        out.write_all(display_ref)?;
        write!(out, "@{{{idx}}}: ")?;
        out.write_all(entry.message.as_slice())?;
        out.write_all(b"\n")?;
    }
    Ok(0)
}

fn short_reflog_display(full: &[u8]) -> &[u8] {
    full.strip_prefix(b"refs/heads/")
        .or_else(|| full.strip_prefix(b"refs/remotes/"))
        .or_else(|| full.strip_prefix(b"refs/tags/"))
        .unwrap_or(full)
}

fn resolve_ref_name_for_reflog(repo: &LocalRepository, raw: &[u8]) -> Result<BString> {
    if raw == b"HEAD" || raw.starts_with(b"refs/") {
        return Ok(BString::from(raw));
    }
    for prefix in [
        b"refs/heads/".as_slice(),
        b"refs/remotes/".as_slice(),
        b"refs/tags/".as_slice(),
    ] {
        let candidate = [prefix, raw].concat();
        if repo.logical_metadata(&candidate)?.is_some()
            || reflog::read_reflog(repo, &candidate)?.is_some()
        {
            return Ok(BString::from(candidate));
        }
    }
    Err(Error::UnsupportedRepository(format!(
        "unknown reflog target {:?}",
        BString::from(raw)
    )))
}
