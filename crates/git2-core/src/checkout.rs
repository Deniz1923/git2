//! Ref-side helpers for the strict `git2 checkout` compatibility shim.
//!
//! The shim itself lives in the CLI and forwards to `switch`/`restore`. These helpers only answer
//! the questions needed to disambiguate a single checkout argument without touching any state.

use crate::Result;
use crate::refs;
use crate::repository::LocalRepository;

/// Return true when `refs/heads/<name>` exists in this repository.
///
/// # Errors
///
/// Returns an error if the repository metadata cannot be read.
pub fn local_branch_exists(repo: &LocalRepository, name: &str) -> Result<bool> {
    let meta = repo.meta_root()?;
    let branches = refs::read_refs_with_prefix(&meta, b"refs/heads/", repo.object_format())?;
    Ok(branches
        .keys()
        .any(|branch| branch.as_slice() == name.as_bytes()))
}

/// Return the remote-tracking refs whose final component matches `name`.
///
/// For `foo`, a ref `refs/remotes/origin/foo` is returned as `origin/foo`. Callers use this to
/// refuse Git's DWIM "create a local tracking branch" behavior.
///
/// # Errors
///
/// Returns an error if the repository metadata cannot be read or a ref is malformed.
pub fn remote_tracking_matches(repo: &LocalRepository, name: &str) -> Result<Vec<String>> {
    let meta = repo.meta_root()?;
    let remotes = refs::read_refs_with_prefix(&meta, b"refs/remotes/", repo.object_format())?;
    let suffix = format!("/{name}");
    let mut matches = Vec::new();
    for remote in remotes.keys() {
        let bytes = remote.as_slice();
        if bytes.ends_with(suffix.as_bytes())
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            matches.push(text.to_owned());
        }
    }
    matches.sort();
    Ok(matches)
}

/// Return the current branch short name from `.git/HEAD`, or `None` when detached.
///
/// # Errors
///
/// Returns an error if `HEAD` exists but cannot be read.
pub fn current_branch_name(repo: &LocalRepository) -> Result<Option<String>> {
    let bytes = std::fs::read(repo.git_dir().join("HEAD"))?;
    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let Some(target) = trimmed.strip_prefix(b"ref: refs/heads/") else {
        return Ok(None);
    };
    Ok(std::str::from_utf8(target).ok().map(str::to_owned))
}

/// Return the branch name from the most recent `checkout: moving from ... to ...` HEAD reflog
/// entry, or `None` when the previous checkout was detached or no such entry exists.
///
/// # Errors
///
/// Returns an error if the HEAD reflog exists but cannot be read.
pub fn previous_branch_name(repo: &LocalRepository) -> Result<Option<String>> {
    let path = repo.git_dir().join("logs").join("HEAD");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for line in bytes.split(|&byte| byte == b'\n').rev() {
        let Some(tab) = line.iter().position(|&byte| byte == b'\t') else {
            continue;
        };
        let message = &line[tab + 1..];
        let Some(rest) = message.strip_prefix(b"checkout: moving from ") else {
            continue;
        };
        let Some(to) = rest.windows(4).position(|window| window == b" to ") else {
            continue;
        };
        let from = &rest[..to];
        let Ok(name) = std::str::from_utf8(from) else {
            return Ok(None);
        };
        if name.is_empty() {
            return Ok(None);
        }
        return Ok(Some(name.to_owned()));
    }
    Ok(None)
}
