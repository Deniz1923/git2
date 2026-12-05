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
    let Some(patterns) = SparsePatterns::load(repo.git_dir(), repo.ignore_case())? else {
        return Ok(skipped);
    };
    // A target file at the path of an excluded directory (for example a commit replacing
    // `pruned/` with a file `pruned`) inherits that directory's exclusion. Only paths that
    // were directories in the live index may use the directory-only cone patterns.
    let live_dirs: BTreeSet<Vec<u8>> = live_index.map_or_else(BTreeSet::new, |index| {
        let mut dirs = BTreeSet::new();
        for entry in index.entries() {
            let path = entry.path(index);
            let mut current: &[u8] = path.as_ref();
            if let Some(stripped) = current.strip_suffix(b"/") {
                dirs.insert(stripped.to_vec());
                current = stripped;
            }
            while let Some(slash) = current.rfind_byte(b'/') {
                current = &current[..slash];
                dirs.insert(current.to_vec());
            }
        }
        dirs
    });
    for candidate in candidates {
        if patterns.is_outside_path(candidate.as_bstr())
            || (live_dirs.contains(candidate.as_slice())
                && patterns.is_outside_dir(candidate.as_bstr()))
        {
            skipped.insert(candidate);
        }
    }
    Ok(skipped)
}

/// Parsed `info/sparse-checkout` patterns, reusable for many cone checks.
///
/// Discovery and index writes consult every sparse-directory entry and every collapsed
/// candidate; parsing the pattern file once keeps that work linear in the number of paths
/// instead of rereading the file for each one.
pub(crate) struct SparsePatterns {
    search: gix::ignore::Search,
    case: Case,
    empty: bool,
}

impl SparsePatterns {
    /// Parse the sparse-checkout file, or return `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but cannot be read.
    pub(crate) fn load(git_dir: &std::path::Path, ignore_case: bool) -> Result<Option<Self>> {
        let Some((patterns, sparse_file)) = read_patterns(git_dir)? else {
            return Ok(None);
        };
        let empty = patterns.iter().all(u8::is_ascii_whitespace);
        let mut search = gix::ignore::Search::default();
        if !empty {
            search.add_patterns_buffer(&patterns, &sparse_file, None, Ignore::default());
        }
        Ok(Some(Self {
            search,
            case: if ignore_case {
                Case::Fold
            } else {
                Case::Sensitive
            },
            empty,
        }))
    }

    /// True when a directory (without a trailing slash) is outside the cone.
    pub(crate) fn is_outside_dir(&self, dir: &BStr) -> bool {
        // An empty file includes nothing in cone mode, so every directory is excluded.
        self.empty || outside_cone_dir(&self.search, dir, self.case)
    }

    /// True when a file path is outside the cone.
    ///
    /// A plain file is matched as a file: a top-level file such as `root.txt` stays in the
    /// cone even though the directory-only `!/*/` pattern would exclude a directory of the
    /// same name. Callers that know the path used to be a directory consult
    /// [`Self::is_outside_dir`] separately.
    pub(crate) fn is_outside_path(&self, path: &BStr) -> bool {
        self.empty || outside_cone(&self.search, path, self.case)
    }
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
