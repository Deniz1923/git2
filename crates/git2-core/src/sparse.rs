//! Sparse-checkout cone evaluation for skip-worktree policy.
//!
//! git2 does not support sparse indexes, but an ordinary index can carry `SKIP_WORKTREE`
//! flags written by `git sparse-checkout`. When a mutation adds new paths, Git marks paths
//! outside the cone as skip-worktree and leaves them absent from the worktree. Mutations
//! must mirror that instead of materializing the file and dropping the flag.

use std::collections::BTreeSet;
use std::fs;

use bstr::{BStr, BString, ByteSlice};
use gix::ignore::glob::pattern::Case;
use gix::ignore::search::Ignore;

use crate::Result;
use crate::repository::LocalRepository;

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
    let sparse_file = repo.git_dir().join("info").join("sparse-checkout");
    let patterns = match fs::read(&sparse_file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(skipped),
        Err(error) => return Err(error.into()),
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
