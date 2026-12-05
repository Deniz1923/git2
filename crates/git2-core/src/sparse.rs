//! Sparse-checkout cone evaluation for skip-worktree and sparse-index policy.
//!
//! An index can carry `SKIP_WORKTREE` flags written by `git sparse-checkout`, and with
//! `index.sparse` in cone mode it can also collapse whole excluded directories into
//! sparse-directory entries. When a mutation adds new paths, Git marks paths outside the
//! cone as skip-worktree and leaves them absent from the worktree; mutations must mirror
//! that instead of materializing the file and dropping the flag.

use std::collections::BTreeSet;
use std::fs;

use bstr::{BStr, BString, ByteSlice};
use gix::ignore::glob::pattern::Case;
use gix::ignore::search::Ignore;

use crate::Result;
use crate::repository::LocalRepository;

/// Return true when sparse checkout is enabled in cone mode.
///
/// Git treats `core.sparseCheckoutCone` as enabled unless it is explicitly disabled, and a
/// sparse index is only valid with cone mode.
pub(crate) fn cone_mode(config: &gix::config::Snapshot<'_>) -> bool {
    config.boolean("core.sparseCheckout") == Some(true)
        && config.boolean("core.sparseCheckoutCone") != Some(false)
}

/// Return true when git2 should write a sparse index for this repository.
pub(crate) fn sparse_index_write_enabled(config: &gix::config::Snapshot<'_>) -> bool {
    config.boolean("index.sparse") == Some(true) && cone_mode(config)
}

/// Compute the skip-worktree paths that should apply to a target tree or index.
///
/// The result is the union of paths already flagged `SKIP_WORKTREE` in `live_index` and
/// candidate paths excluded by `.git/info/sparse-checkout`. It is used when rebuilding an
/// index and when deciding which target blobs need a worktree write, so a newly added path
/// outside the cone stays absent and keeps its flag.
///
/// # Errors
///
/// Returns an error if the sparse-checkout file exists but cannot be read.
pub(crate) fn effective_skip_paths(
    repo: &LocalRepository,
    live_index: Option<&gix::index::State>,
    candidates: impl IntoIterator<Item = BString>,
) -> Result<BTreeSet<BString>> {
    let mut skipped: BTreeSet<BString> = live_index.map_or_else(BTreeSet::new, |index| {
        index
            .entries()
            .iter()
            .filter(|entry| {
                entry
                    .flags
                    .contains(gix::index::entry::Flags::SKIP_WORKTREE)
            })
            .map(|entry| BString::from(entry.path(index).to_vec()))
            .collect()
    });
    if repo.inner.config_snapshot().boolean("core.sparseCheckout") != Some(true) {
        return Ok(skipped);
    }
    let Some((patterns, sparse_file)) = read_patterns(repo.git_dir())? else {
        return Ok(skipped);
    };
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let mut search = gix::ignore::Search::default();
    search.add_patterns_buffer(&patterns, &sparse_file, None, Ignore::default());
    for candidate in candidates {
        if outside_cone(&search, candidate.as_bstr(), case) {
            skipped.insert(candidate);
        }
    }
    Ok(skipped)
}

/// Return true when `dir` (without a trailing slash) is outside the cone-mode checkout.
///
/// Sparse-directory entries are only valid for excluded directories. The sparse-checkout
/// file is required for a sparse index, so a missing file reports "not outside" and lets the
/// caller refuse the entry instead of silently accepting it.
pub(crate) fn sparse_dir_outside_cone(
    git_dir: &std::path::Path,
    ignore_case: bool,
    dir: &BStr,
) -> Result<bool> {
    let Some((patterns, sparse_file)) = read_patterns(git_dir)? else {
        return Ok(false);
    };
    let case = if ignore_case {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let mut search = gix::ignore::Search::default();
    search.add_patterns_buffer(&patterns, &sparse_file, None, Ignore::default());
    Ok(outside_cone_dir(&search, dir, case))
}

fn read_patterns(git_dir: &std::path::Path) -> Result<Option<(Vec<u8>, std::path::PathBuf)>> {
    let sparse_file = git_dir.join("info").join("sparse-checkout");
    match fs::read(&sparse_file) {
        Ok(bytes) => Ok(Some((bytes, sparse_file))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Check the directory itself before falling back to its ancestors. A positive pattern is
/// authoritative for the directory: nested cone inclusions re-include an excluded subtree.
fn outside_cone_dir(search: &gix::ignore::Search, dir: &BStr, case: Case) -> bool {
    if let Some(matched) = search.pattern_matching_relative_path(dir, Some(true), case) {
        return matched.pattern.is_negative();
    }
    let mut current = dir;
    while let Some(slash) = current.rfind_byte(b'/') {
        current = &current[..slash];
        if search
            .pattern_matching_relative_path(current.as_bstr(), Some(true), case)
            .is_some_and(|matched| matched.pattern.is_negative())
        {
            return true;
        }
    }
    false
}

/// True when a path itself, or any of its ancestor directories, is excluded by a negative
/// sparse-checkout pattern. Cone patterns exclude a whole directory with a trailing `/`, so
/// ancestor directories must be checked as directories.
fn outside_cone(search: &gix::ignore::Search, path: &BStr, case: Case) -> bool {
    if search
        .pattern_matching_relative_path(path, None, case)
        .is_some_and(|matched| matched.pattern.is_negative())
    {
        return true;
    }
    let mut current = path;
    while let Some(slash) = current.rfind_byte(b'/') {
        current = &current[..slash];
        if search
            .pattern_matching_relative_path(current.as_bstr(), Some(true), case)
            .is_some_and(|matched| matched.pattern.is_negative())
        {
            return true;
        }
    }
    false
}
