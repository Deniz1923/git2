//! Native `git2 rev-parse` without spawning `git`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use bstr::ByteSlice;

use crate::context;
use crate::object::{GitOid, ObjectFormat};
use crate::options::long_option;
use crate::recovery::RefStorage;
use crate::refs;
use crate::repository::LocalRepository;
use crate::store::ObjectStore;
use crate::{Error, Result};

/// Run `git2 rev-parse` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut verify = false;
    let mut quiet = false;
    let mut short: Option<Option<usize>> = None;
    let mut abbrev_ref: Option<&str> = None;
    let mut symbolic = false;
    let mut symbolic_full_name = false;
    let mut revs_only = false;
    let mut no_revs = false;
    let mut queries: Vec<Query> = Vec::new();
    let mut rev_args: Vec<OsString> = Vec::new();
    let mut after_barrier = false;
    let mut after_end_of_options = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && !after_end_of_options && bytes == b"--end-of-options" {
            after_end_of_options = true;
            i += 1;
            continue;
        }
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && !after_end_of_options && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 rev-parse [<options>] [<args>...]")?;
            return Ok(129);
        }
        if !after_barrier && !after_end_of_options && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-q" || long_option(arg, "--quiet") {
                quiet = true;
            } else if long_option(arg, "--verify") {
                verify = true;
            } else if long_option(arg, "--symbolic-full-name") {
                symbolic_full_name = true;
            } else if long_option(arg, "--symbolic") {
                symbolic = true;
            } else if long_option(arg, "--revs-only") {
                revs_only = true;
            } else if long_option(arg, "--no-revs") {
                no_revs = true;
            } else if bytes == b"--short" {
                short = Some(None);
            } else if let Some(rest) = bytes.strip_prefix(b"--short=") {
                let n = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| {
                        Error::UnsupportedRepository("invalid `--short` length".to_owned())
                    })?;
                short = Some(Some(n));
            } else if bytes == b"--abbrev-ref" {
                abbrev_ref = Some("loose");
            } else if let Some(rest) = bytes.strip_prefix(b"--abbrev-ref=") {
                abbrev_ref = Some(std::str::from_utf8(rest).unwrap_or("loose"));
            } else if long_option(arg, "--show-toplevel") {
                queries.push(Query::ShowToplevel);
            } else if long_option(arg, "--show-prefix") {
                queries.push(Query::ShowPrefix);
            } else if long_option(arg, "--show-cdup") {
                queries.push(Query::ShowCdup);
            } else if long_option(arg, "--git-dir") {
                queries.push(Query::GitDir);
            } else if long_option(arg, "--git-common-dir") {
                queries.push(Query::GitCommonDir);
            } else if long_option(arg, "--absolute-git-dir") {
                queries.push(Query::AbsoluteGitDir);
            } else if long_option(arg, "--is-inside-work-tree") {
                queries.push(Query::IsInsideWorkTree);
            } else if long_option(arg, "--is-inside-git-dir") {
                queries.push(Query::IsInsideGitDir);
            } else if long_option(arg, "--is-bare-repository") {
                queries.push(Query::IsBare);
            } else if long_option(arg, "--is-shallow-repository") {
                queries.push(Query::IsShallow);
            } else if long_option(arg, "--show-object-format") {
                queries.push(Query::ObjectFormat);
            } else if long_option(arg, "--show-ref-format") {
                queries.push(Query::RefFormat);
            } else if long_option(arg, "--show-superproject-working-tree") {
                queries.push(Query::SuperprojectWorkingTree);
            } else if bytes == b"--git-path" {
                let Some(next) = args.get(i + 1) else {
                    let mut err = std::io::stderr().lock();
                    writeln!(err, "fatal: option `--git-path` requires a value")?;
                    return Ok(128);
                };
                queries.push(Query::GitPath(next.clone()));
                i += 1;
            } else if let Some(rest) = bytes.strip_prefix(b"--git-path=") {
                queries.push(Query::GitPath(OsStr::from_bytes(rest).to_os_string()));
            } else if long_option(arg, "--sq-quote") {
                let mut out = std::io::stdout().lock();
                for (k, val) in args.iter().skip(i + 1).enumerate() {
                    if k > 0 {
                        out.write_all(b" ")?;
                    }
                    write_sq_quoted(&mut out, val.as_bytes())?;
                }
                out.write_all(b"\n")?;
                return Ok(0);
            } else if !revs_only {
                let mut out = std::io::stdout().lock();
                out.write_all(bytes)?;
                out.write_all(b"\n")?;
            }
            i += 1;
            continue;
        }
        rev_args.push(arg.clone());
        i += 1;
    }

    let repo = match LocalRepository::discover(cwd) {
        Ok(repo) => repo,
        Err(err) => {
            if !quiet {
                let mut err_out = std::io::stderr().lock();
                writeln!(err_out, "fatal: not a git repository: {err}")?;
            }
            return Ok(128);
        }
    };

    let mut out = std::io::stdout().lock();
    let mut buf: Vec<u8> = Vec::new();

    for q in &queries {
        match q {
            Query::GitDir => {
                let rendered = display_git_dir(cwd, &repo);
                buf.extend_from_slice(rendered.as_os_str().as_bytes());
                buf.push(b'\n');
            }
            Query::GitCommonDir => {
                let rendered = relative_or_abs(cwd, repo.common_dir());
                buf.extend_from_slice(rendered.as_os_str().as_bytes());
                buf.push(b'\n');
            }
            Query::AbsoluteGitDir => {
                let abs = fs::canonicalize(repo.git_dir())
                    .unwrap_or_else(|_| repo.git_dir().to_path_buf());
                buf.extend_from_slice(abs.as_os_str().as_bytes());
                buf.push(b'\n');
            }
            Query::ShowToplevel => {
                let abs = fs::canonicalize(repo.workdir())
                    .unwrap_or_else(|_| repo.workdir().to_path_buf());
                buf.extend_from_slice(abs.as_os_str().as_bytes());
                buf.push(b'\n');
            }
            Query::ShowPrefix => {
                let prefix = show_prefix(cwd, repo.workdir());
                buf.extend_from_slice(prefix.as_bytes());
                buf.push(b'\n');
            }
            Query::ShowCdup => {
                let cdup = show_cdup(cwd, repo.workdir());
                buf.extend_from_slice(cdup.as_bytes());
                buf.push(b'\n');
            }
            Query::IsInsideWorkTree => {
                let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
                let canon_wt = fs::canonicalize(repo.workdir())
                    .unwrap_or_else(|_| repo.workdir().to_path_buf());
                let canon_gd = fs::canonicalize(repo.git_dir())
                    .unwrap_or_else(|_| repo.git_dir().to_path_buf());
                let inside = canon_cwd.starts_with(&canon_wt) && !canon_cwd.starts_with(&canon_gd);
                buf.extend_from_slice(if inside { b"true\n" } else { b"false\n" });
            }
            Query::IsInsideGitDir => {
                let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
                let canon_gd = fs::canonicalize(repo.git_dir())
                    .unwrap_or_else(|_| repo.git_dir().to_path_buf());
                let inside = canon_cwd.starts_with(&canon_gd);
                buf.extend_from_slice(if inside { b"true\n" } else { b"false\n" });
            }
            Query::IsBare => {
                buf.extend_from_slice(b"false\n");
            }
            Query::IsShallow => {
                let shallow = repo.common_dir().join("shallow").is_file();
                buf.extend_from_slice(if shallow { b"true\n" } else { b"false\n" });
            }
            Query::ObjectFormat => {
                let fmt = match repo.object_format() {
                    ObjectFormat::Sha1 => b"sha1\n".as_slice(),
                    ObjectFormat::Sha256 => b"sha256\n".as_slice(),
                };
                buf.extend_from_slice(fmt);
            }
            Query::RefFormat => {
                let fmt = match repo.ref_storage() {
                    RefStorage::Files => b"files\n".as_slice(),
                    RefStorage::Reftable => b"reftable\n".as_slice(),
                };
                buf.extend_from_slice(fmt);
            }
            Query::GitPath(sub) => {
                let resolved = resolve_git_path(&repo, sub.as_os_str());
                let rel = relative_or_abs(cwd, &resolved);
                buf.extend_from_slice(rel.as_os_str().as_bytes());
                buf.push(b'\n');
            }
            Query::SuperprojectWorkingTree => {
                if let Some(super_wt) = find_superproject_workdir(repo.workdir()) {
                    buf.extend_from_slice(super_wt.as_os_str().as_bytes());
                    buf.push(b'\n');
                }
            }
        }
    }

    if verify {
        if rev_args.len() != 1 {
            if !quiet {
                let mut err_out = std::io::stderr().lock();
                writeln!(err_out, "fatal: Needed a single revision")?;
            }
            return Ok(if quiet { 1 } else { 128 });
        }
        let raw = &rev_args[0];
        let spec = String::from_utf8_lossy(raw.as_bytes());
        if let Some(refname) = resolve_symbolic_for_rev(
            &repo,
            raw.as_bytes(),
            symbolic,
            symbolic_full_name,
            abbrev_ref,
        )? {
            out.write_all(&buf)?;
            out.write_all(&refname)?;
            out.write_all(b"\n")?;
            return Ok(0);
        }
        let Ok(oid) = refs::resolve_revision_oid(&repo, &spec, false) else {
            if !quiet {
                let mut err_out = std::io::stderr().lock();
                writeln!(err_out, "fatal: Needed a single revision")?;
            }
            return Ok(if quiet { 1 } else { 128 });
        };
        let hex = format_oid(&repo, oid, short)?;
        out.write_all(&buf)?;
        out.write_all(hex.as_bytes())?;
        out.write_all(b"\n")?;
        return Ok(0);
    }

    if !no_revs {
        for raw in &rev_args {
            let bytes = raw.as_bytes();
            let spec = String::from_utf8_lossy(bytes);
            if let Some(refname) =
                resolve_symbolic_for_rev(&repo, bytes, symbolic, symbolic_full_name, abbrev_ref)?
            {
                buf.extend_from_slice(&refname);
                buf.push(b'\n');
                continue;
            }
            if bytes.contains(&b'.')
                && let Ok(set) = refs::resolve_revision_set(&repo, &[&spec])
            {
                for oid in set.include {
                    buf.extend_from_slice(format_oid(&repo, oid, short)?.as_bytes());
                    buf.push(b'\n');
                }
                for oid in set.exclude {
                    buf.push(b'^');
                    buf.extend_from_slice(format_oid(&repo, oid, short)?.as_bytes());
                    buf.push(b'\n');
                }
                continue;
            }
            let Ok(oid) = refs::resolve_revision_oid(&repo, &spec, false) else {
                if !quiet {
                    let mut err_out = std::io::stderr().lock();
                    writeln!(
                        err_out,
                        "fatal: ambiguous argument '{spec}': unknown revision or path not in the working tree."
                    )?;
                }
                return Ok(if quiet { 1 } else { 128 });
            };
            let hex = format_oid(&repo, oid, short)?;
            buf.extend_from_slice(hex.as_bytes());
            buf.push(b'\n');
        }
    }

    out.write_all(&buf)?;
    Ok(0)
}

#[derive(Debug, Clone)]
enum Query {
    ShowToplevel,
    ShowPrefix,
    ShowCdup,
    GitDir,
    GitCommonDir,
    AbsoluteGitDir,
    IsInsideWorkTree,
    IsInsideGitDir,
    IsBare,
    IsShallow,
    ObjectFormat,
    RefFormat,
    GitPath(OsString),
    SuperprojectWorkingTree,
}

fn display_git_dir(cwd: &Path, repo: &LocalRepository) -> PathBuf {
    let ctx = context::global();
    if let Some(explicit) = ctx.git_dir() {
        return explicit.to_path_buf();
    }
    if let Some(env_gd) = std::env::var_os("GIT_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_gd);
    }
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canon_wt =
        fs::canonicalize(repo.workdir()).unwrap_or_else(|_| repo.workdir().to_path_buf());
    if canon_cwd == canon_wt && repo.git_dir() == canon_wt.join(".git") {
        return PathBuf::from(".git");
    }
    repo.git_dir().to_path_buf()
}

fn relative_or_abs(from: &Path, to: &Path) -> PathBuf {
    let canon_from = fs::canonicalize(from).unwrap_or_else(|_| from.to_path_buf());
    let canon_to = fs::canonicalize(to).unwrap_or_else(|_| to.to_path_buf());
    if canon_from == canon_to {
        return PathBuf::from(".");
    }
    if let Ok(rel) = canon_to.strip_prefix(&canon_from) {
        return rel.to_path_buf();
    }
    let from_comps: Vec<Component<'_>> = canon_from.components().collect();
    let to_comps: Vec<Component<'_>> = canon_to.components().collect();
    let mut common = 0_usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }
    if common <= 1 {
        return canon_to;
    }
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &to_comps[common..] {
        rel.push(comp.as_os_str());
    }
    rel
}

fn show_prefix(cwd: &Path, workdir: &Path) -> String {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canon_wt = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let Ok(rel) = canon_cwd.strip_prefix(&canon_wt) else {
        return String::new();
    };
    if rel.as_os_str().is_empty() {
        return String::new();
    }
    let mut s = rel.to_string_lossy().into_owned();
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

fn show_cdup(cwd: &Path, workdir: &Path) -> String {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canon_wt = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let Ok(rel) = canon_cwd.strip_prefix(&canon_wt) else {
        return String::new();
    };
    let count = rel.components().count();
    "../".repeat(count)
}

fn resolve_git_path(repo: &LocalRepository, sub: &OsStr) -> PathBuf {
    let bytes = sub.as_bytes();
    let is_per_worktree = bytes == b"HEAD"
        || bytes == b"index"
        || bytes.starts_with(b"index.")
        || bytes == b"logs/HEAD"
        || bytes.starts_with(b"refs/worktree")
        || bytes.starts_with(b"refs/bisect")
        || bytes.starts_with(b"refs/rewritten")
        || bytes.starts_with(b"BISECT_")
        || bytes.starts_with(b"MERGE_")
        || bytes.starts_with(b"CHERRY_PICK_")
        || bytes.starts_with(b"REVERT_")
        || bytes.starts_with(b"rebase-apply")
        || bytes.starts_with(b"rebase-merge")
        || bytes.starts_with(b"sequencer")
        || bytes.starts_with(b"worktrees/");
    if is_per_worktree {
        repo.git_dir().join(sub)
    } else {
        repo.common_dir().join(sub)
    }
}

fn find_superproject_workdir(workdir: &Path) -> Option<PathBuf> {
    let dot_git = workdir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let bytes = fs::read(&dot_git).ok()?;
    let target = bytes.strip_prefix(b"gitdir:")?.trim();
    let resolved = {
        let p = PathBuf::from(OsStr::from_bytes(target));
        if p.is_absolute() { p } else { workdir.join(p) }
    };
    let canon = fs::canonicalize(&resolved).ok()?;
    // Absorbed submodules live under `<super>/.git/modules/...`.
    for anc in canon.ancestors() {
        if anc.file_name() == Some(OsStr::new("modules"))
            && let Some(dot_git_parent) = anc.parent()
            && dot_git_parent.file_name() == Some(OsStr::new(".git"))
            && let Some(super_wt) = dot_git_parent.parent()
        {
            return Some(super_wt.to_path_buf());
        }
    }
    None
}

fn resolve_symbolic_for_rev(
    repo: &LocalRepository,
    raw: &[u8],
    symbolic: bool,
    symbolic_full_name: bool,
    abbrev_ref: Option<&str>,
) -> Result<Option<Vec<u8>>> {
    if !symbolic && !symbolic_full_name && abbrev_ref.is_none() {
        return Ok(None);
    }
    let full = if raw == b"HEAD" {
        match repo.logical_head_bytes() {
            Ok(bytes) => {
                let trimmed = crate::reset::trim_newline(&bytes);
                if let Some(target) = trimmed.strip_prefix(b"ref: ") {
                    Some(target.to_vec())
                } else if abbrev_ref.is_some() {
                    Some(b"HEAD".to_vec())
                } else {
                    None
                }
            }
            Err(_) => None,
        }
    } else if raw.starts_with(b"refs/") {
        if repo.logical_metadata(raw)?.is_some() {
            Some(raw.to_vec())
        } else {
            None
        }
    } else {
        let candidates = [
            [b"refs/heads/".as_slice(), raw].concat(),
            [b"refs/tags/".as_slice(), raw].concat(),
            [b"refs/remotes/".as_slice(), raw].concat(),
        ];
        let mut found = None;
        for cand in candidates {
            if repo.logical_metadata(&cand)?.is_some() {
                found = Some(cand);
                break;
            }
        }
        found
    };

    let Some(full) = full else {
        return Ok(None);
    };

    if abbrev_ref.is_some() {
        let shortened = full
            .strip_prefix(b"refs/heads/")
            .or_else(|| full.strip_prefix(b"refs/tags/"))
            .or_else(|| full.strip_prefix(b"refs/remotes/"))
            .unwrap_or(&full);
        return Ok(Some(shortened.to_vec()));
    }
    if symbolic_full_name || symbolic {
        return Ok(Some(full));
    }
    Ok(None)
}

#[allow(clippy::option_option)]
pub(crate) fn format_oid(
    repo: &LocalRepository,
    oid: GitOid,
    short: Option<Option<usize>>,
) -> Result<String> {
    let Some(opt_len) = short else {
        return Ok(oid.to_string());
    };
    let len = match opt_len {
        Some(n) => n.max(4),
        None => configured_abbrev_len(repo),
    };
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    Ok(reader.unique_prefix(oid, len))
}

pub(crate) fn configured_abbrev_len(repo: &LocalRepository) -> usize {
    if let Some(val) = context::global().config_override(b"core.abbrev") {
        let s = val.to_str_lossy();
        if let Ok(n) = s.parse::<usize>() {
            return n.max(4);
        }
    }
    if let Some(n) = repo.inner.config_snapshot().integer("core.abbrev")
        && let Ok(u) = usize::try_from(n)
    {
        return u.max(4);
    }
    7
}

fn write_sq_quoted(out: &mut impl std::io::Write, bytes: &[u8]) -> Result<()> {
    out.write_all(b"'")?;
    for &b in bytes {
        if b == b'\'' {
            out.write_all(b"'\\''")?;
        } else {
            out.write_all(&[b])?;
        }
    }
    out.write_all(b"'")?;
    Ok(())
}
