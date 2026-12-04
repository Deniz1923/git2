//! Shared Git pathspec parsing and matching.
//!
//! A [`Pathspec`] is parsed from byte-wise user arguments relative to the current directory
//! inside the worktree. It owns Git's magic and wildcard semantics (`:(top)`, `:(exclude)`,
//! `:(literal)`, `:(glob)`, `:(icase)`, and their combinations) and tracks which positive
//! patterns matched at least one path so commands can emit Git's unmatched-pathspec errors.

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BStr, BString, ByteSlice};
use gix::pathspec::search::MatchKind;
use gix::pathspec::{Defaults, Search, SearchMode};

use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

#[derive(Debug, Clone)]
enum EntryKind {
    Search(RefCell<Search>),
    /// A nil or empty pattern that matches everything, optionally limited to a prefix directory.
    All {
        prefix: Option<BString>,
    },
}

#[derive(Debug, Clone)]
struct Entry {
    arg: BString,
    excluded: bool,
    matched: Cell<bool>,
    /// The pattern matched a directory prefix (Git's `MATCHED_RECURSIVELY`).
    recursive: Cell<bool>,
    kind: EntryKind,
}

fn prefix_matches(prefix: Option<&BString>, path: &[u8]) -> bool {
    prefix.is_none_or(|prefix| {
        let prefix = prefix.as_slice();
        path == prefix || path.starts_with(prefix) && path.get(prefix.len()) == Some(&b'/')
    })
}

/// A parsed set of Git pathspec patterns.
///
/// An empty pathspec matches every repository-relative path, mirroring "no paths given" in
/// commands. Positive patterns must match at least once for [`Self::unmatched`] to stay empty;
/// an exclude-only pathspec matches everything it does not exclude.
#[derive(Debug, Clone, Default)]
pub struct Pathspec {
    entries: Vec<Entry>,
    any_positive: bool,
}

impl Pathspec {
    /// Parse `args` as user pathspecs relative to `cwd` inside `workdir`.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty or NUL-containing argument, an unknown pathspec magic or
    /// attribute filter, a path that escapes the worktree, or a literal `.git` path.
    pub fn parse(workdir: &Path, cwd: &Path, args: &[OsString]) -> Result<Self> {
        let canonical_root = workdir.canonicalize()?;
        let cwd_rel = cwd_prefix(&canonical_root, cwd)?;
        let defaults =
            Defaults::from_environment(&mut |name| std::env::var_os(name)).unwrap_or_default();

        let mut entries = Vec::with_capacity(args.len());
        for arg in args {
            let bytes = arg.as_bytes();
            if bytes.is_empty() || bytes.contains(&0) {
                return Err(Error::UnsupportedRepository(format!(
                    "invalid empty or NUL path argument {}",
                    escape_path_bytes(bytes)
                )));
            }
            let mut pattern = gix::pathspec::parse(bytes, defaults).map_err(|error| {
                Error::UnsupportedRepository(format!(
                    "invalid pathspec {}: {error}",
                    escape_path_bytes(bytes)
                ))
            })?;
            if !pattern.attributes.is_empty() {
                return Err(Error::UnsupportedRepository(format!(
                    "attribute pathspecs are not supported: {}",
                    escape_path_bytes(bytes)
                )));
            }
            let excluded = pattern.is_excluded();
            pattern
                .normalize(&cwd_rel, &canonical_root)
                .map_err(|error| match error {
                    gix::pathspec::normalize::Error::AbsolutePathOutsideOfWorktree { .. }
                    | gix::pathspec::normalize::Error::OutsideOfWorktree { .. } => {
                        Error::UnsupportedRepository(format!(
                            "pathspec {} escapes repository worktree",
                            escape_path_bytes(bytes)
                        ))
                    }
                })?;
            refuse_git_metadata(&pattern, bytes)?;
            let kind = if pattern.always_matches() {
                // gix represents `.` and `:` as nil patterns whose common-prefix fast path can
                // reject real paths, so handle match-all patterns explicitly. A pattern only
                // normalizes to nil/empty when it covers the whole worktree (`.` at the root or
                // enough `..` components to reach it).
                EntryKind::All { prefix: None }
            } else {
                let search =
                    Search::from_specs([pattern], None, &canonical_root).map_err(|error| {
                        Error::UnsupportedRepository(format!(
                            "invalid pathspec {}: {error}",
                            escape_path_bytes(bytes)
                        ))
                    })?;
                EntryKind::Search(RefCell::new(search))
            };
            entries.push(Entry {
                arg: BString::from(bytes),
                excluded,
                matched: Cell::new(false),
                recursive: Cell::new(false),
                kind,
            });
        }
        let any_positive = entries.iter().any(|entry| !entry.excluded);
        Ok(Self {
            entries,
            any_positive,
        })
    }

    /// Return true when no patterns were supplied, in which case every path matches.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return true when the repository-relative `path` is selected by this pathspec.
    #[must_use]
    pub fn matches(&self, path: &[u8], is_dir: bool) -> bool {
        if self.entries.is_empty() {
            return true;
        }
        let mut positive = false;
        let mut excluded = false;
        for entry in &self.entries {
            let found = match &entry.kind {
                EntryKind::All { prefix } => prefix_matches(prefix.as_ref(), path)
                    .then_some((entry.excluded, MatchKind::Always)),
                EntryKind::Search(search) => {
                    // Git matches directory names with a trailing slash, so a pattern such as
                    // `*.txt` does not match the directory `logs.txt` while `logs*` does.
                    let with_slash;
                    let relative = if is_dir && !path.is_empty() && !path.ends_with(b"/") {
                        let mut bytes = path.to_vec();
                        bytes.push(b'/');
                        with_slash = BString::from(bytes);
                        with_slash.as_bstr()
                    } else {
                        BStr::new(path)
                    };
                    let mut search = search.borrow_mut();
                    search
                        .pattern_matching_relative_path(
                            relative,
                            Some(is_dir),
                            &mut |_, _, _, _| false,
                        )
                        .map(|matched| (matched.is_excluded(), matched.kind))
                }
            };
            let Some((is_excluded, kind)) = found else {
                continue;
            };
            if entry.excluded {
                excluded |= is_excluded;
            } else {
                positive = true;
                entry.matched.set(true);
                if matches!(kind, MatchKind::Prefix | MatchKind::Always) {
                    entry.recursive.set(true);
                }
            }
        }
        if self.any_positive {
            positive && !excluded
        } else {
            !excluded
        }
    }

    /// Return true when a pattern could still match `path` or something below it.
    #[must_use]
    pub fn could_match_dir(&self, path: &[u8]) -> bool {
        if self.entries.is_empty() {
            return true;
        }
        self.entries.iter().any(|entry| match &entry.kind {
            EntryKind::All { prefix } => prefix_matches(prefix.as_ref(), path),
            EntryKind::Search(search) => search
                .borrow()
                .can_match_relative_path(BStr::new(path), Some(true)),
        })
    }

    /// Return true when at least one pattern is not an exclusion.
    #[must_use]
    pub(crate) fn has_positive(&self) -> bool {
        self.any_positive
    }

    /// Iterate over positive patterns that have not matched any path so far.
    pub fn unmatched(&self) -> impl Iterator<Item = &BString> {
        self.entries
            .iter()
            .filter(|entry| !entry.excluded && !entry.matched.get())
            .map(|entry| &entry.arg)
    }

    /// Iterate over patterns in their original order with match state.
    ///
    /// Each item is `(argument, matched, matched-recursively)`. Excluded patterns never report a
    /// recursive match, mirroring Git's `seen[]` handling for `git rm`'s `-r` check.
    pub(crate) fn entry_results(&self) -> impl Iterator<Item = (&BString, bool, bool)> {
        self.entries
            .iter()
            .filter(|entry| !entry.excluded)
            .map(|entry| (&entry.arg, entry.matched.get(), entry.recursive.get()))
    }
}

/// Resolve `cwd` relative to the repository worktree.
///
/// When the caller selected the worktree explicitly (`--work-tree` or `GIT_WORK_TREE`), Git accepts
/// a current directory outside it and interprets pathspecs relative to the worktree root.
pub(crate) fn cwd_prefix(canonical_root: &Path, cwd: &Path) -> Result<std::path::PathBuf> {
    let canonical_cwd = cwd.canonicalize()?;
    match canonical_cwd.strip_prefix(canonical_root) {
        Ok(relative) => Ok(relative.to_path_buf()),
        Err(_) if explicit_worktree() => Ok(std::path::PathBuf::new()),
        Err(_) => Err(Error::UnsupportedRepository(
            "current directory is outside repository worktree".to_owned(),
        )),
    }
}

fn explicit_worktree() -> bool {
    crate::context::global().work_tree().is_some()
        || std::env::var_os("GIT_WORK_TREE").is_some_and(|value| !value.is_empty())
}

/// Return true when `arg` contains pathspec syntax that Git treats as a path even when the
/// literal path does not exist (wildcards or magic prefixes).
#[must_use]
pub fn looks_like_pathspec(arg: &OsStr) -> bool {
    let bytes = arg.as_bytes();
    bytes.iter().any(|byte| matches!(byte, b'*' | b'?' | b'['))
        || matches!(bytes, [b':', b'(' | b'!' | b'^' | b'/', ..])
}

fn refuse_git_metadata(pattern: &gix::pathspec::Pattern, raw: &[u8]) -> Result<()> {
    let path: &[u8] = pattern.path();
    let literal = pattern.search_mode == SearchMode::Literal
        || !path.iter().any(|byte| matches!(byte, b'*' | b'?' | b'['));
    if !literal {
        return Ok(());
    }
    if path == b".git".as_slice() || path.starts_with(b".git/") {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to use internal Git metadata path {}",
            escape_path_bytes(raw)
        )));
    }
    Ok(())
}

/// Resolve literal CLI paths to repository-relative bytes relative to `cwd`.
///
/// # Errors
///
/// Returns an error if a path is empty, contains NUL, escapes the worktree, or resolves inside
/// the `.git` metadata directory.
pub(crate) fn resolve_literal_args(
    workdir: &Path,
    cwd: &Path,
    paths: &[OsString],
) -> Result<Vec<BString>> {
    let canonical_root = workdir.canonicalize()?;
    let cwd_rel = cwd_prefix(&canonical_root, cwd)?;
    let cwd_components: Vec<&[u8]> = cwd_rel
        .as_os_str()
        .as_bytes()
        .split(|&b| b == b'/')
        .filter(|part| !part.is_empty())
        .collect();

    let mut out = Vec::with_capacity(paths.len());
    for raw in paths {
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.contains(&0) {
            return Err(Error::UnsupportedRepository(format!(
                "invalid empty or NUL path argument {}",
                escape_path_bytes(bytes)
            )));
        }
        let rel = normalize_literal_path(workdir, &canonical_root, &cwd_components, bytes)?;
        if rel.as_slice() == b".git" || rel.starts_with(b".git/") {
            return Err(Error::UnsupportedRepository(format!(
                "refusing to stage internal Git metadata path {}",
                escape_path_bytes(rel.as_slice())
            )));
        }
        out.push(rel);
    }
    Ok(out)
}

fn normalize_literal_path(
    workdir: &Path,
    canonical_root: &Path,
    cwd_components: &[&[u8]],
    raw: &[u8],
) -> Result<BString> {
    let mut stack: Vec<Vec<u8>> = if raw.starts_with(b"/") {
        let stripped = strip_workdir_prefix(raw, workdir.as_os_str().as_bytes())
            .or_else(|| strip_workdir_prefix(raw, canonical_root.as_os_str().as_bytes()))
            .ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "path {} is outside repository worktree",
                    escape_path_bytes(raw)
                ))
            })?;
        let mut init = Vec::new();
        for comp in stripped.split(|&b| b == b'/') {
            if !comp.is_empty() {
                push_normalized(&mut init, comp, raw)?;
            }
        }
        return Ok(join_components(&init));
    } else {
        cwd_components.iter().map(|c| c.to_vec()).collect()
    };

    for comp in raw.split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." {
            continue;
        }
        push_normalized(&mut stack, comp, raw)?;
    }
    Ok(join_components(&stack))
}

fn strip_workdir_prefix<'a>(path: &'a [u8], root: &[u8]) -> Option<&'a [u8]> {
    let trimmed_root = root.strip_suffix(b"/").unwrap_or(root);
    let rest = path.strip_prefix(trimmed_root)?;
    if rest.is_empty() {
        Some(b"")
    } else {
        rest.strip_prefix(b"/")
    }
}

fn push_normalized(stack: &mut Vec<Vec<u8>>, comp: &[u8], raw: &[u8]) -> Result<()> {
    if comp == b"." || comp.is_empty() {
        return Ok(());
    }
    if comp == b".." {
        if stack.pop().is_none() {
            return Err(Error::UnsupportedRepository(format!(
                "path {} escapes repository worktree",
                escape_path_bytes(raw)
            )));
        }
        return Ok(());
    }
    stack.push(comp.to_vec());
    Ok(())
}

fn join_components(components: &[Vec<u8>]) -> BString {
    let mut out = Vec::new();
    for (index, component) in components.iter().enumerate() {
        if index != 0 {
            out.push(b'/');
        }
        out.extend_from_slice(component);
    }
    BString::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn parse(dir: &Path, cwd: &Path, args: &[&str]) -> Pathspec {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        Pathspec::parse(dir, cwd, &args).unwrap()
    }

    #[test]
    fn empty_dot_and_parent_arguments_follow_git() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(
            Pathspec::parse(root, root, &[OsString::new()]).is_err(),
            "empty pattern must be refused"
        );

        let dot = parse(root, root, &["."]);
        assert!(dot.matches(b"a", false));
        assert!(dot.matches(b"dir/b", false));

        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        assert!(Pathspec::parse(root, root, &[OsString::from("..")]).is_err());
        let parent = parse(root, &sub, &[".."]);
        assert!(parent.matches(b"top.txt", false));
        assert!(parent.matches(b"sub/inner.txt", false));
    }

    #[test]
    fn git_metadata_and_unknown_magic_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(Pathspec::parse(root, root, &[OsString::from(".git/config")]).is_err());
        let err = Pathspec::parse(root, root, &[OsString::from(":(bogus)file")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("bogus"), "{err}");
        assert!(Pathspec::parse(root, root, &[OsString::from(":(attr:foo)file")]).is_err());
    }

    #[test]
    fn wildcards_exclusion_and_magic_match_like_git() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();

        let shell = parse(root, root, &["*.rs"]);
        assert!(shell.matches(b"main.rs", false));
        assert!(shell.matches(b"src/lib.rs", false), "default * crosses /");
        assert!(!shell.matches(b"main.txt", false));

        let glob = parse(root, root, &[":(glob)src/**/*.rs"]);
        assert!(glob.matches(b"src/lib.rs", false));
        assert!(glob.matches(b"src/nested/lib.rs", false));
        assert!(!glob.matches(b"src/nested/lib.txt", false));

        let exclude = parse(root, root, &[":!*.md"]);
        assert!(exclude.matches(b"main.rs", false));
        assert!(!exclude.matches(b"README.md", false));

        let combined = parse(root, root, &[":(exclude)dir", ":(exclude)other"]);
        assert!(combined.matches(b"keep.txt", false));
        assert!(!combined.matches(b"dir/file.txt", false));
        assert!(!combined.matches(b"other/file.txt", false));

        fs::create_dir(root.join("sub")).unwrap();
        let top = parse(root, &root.join("sub"), &[":/top.txt"]);
        assert!(top.matches(b"top.txt", false));
        assert!(!top.matches(b"sub/top.txt", false));

        let literal = parse(root, root, &[":(literal)a*b"]);
        assert!(literal.matches(b"a*b", false));
        assert!(!literal.matches(b"axb", false));

        let icase = parse(root, root, &[":(icase)readme.MD"]);
        assert!(icase.matches(b"README.md", false));
    }

    #[test]
    fn leading_directories_and_unmatched_tracking_are_per_pattern() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let specs = parse(root, root, &["dir", "*.rs"]);
        assert!(specs.matches(b"dir/a/b", false));
        assert!(!specs.matches(b"file.txt", false));
        assert_eq!(
            specs
                .unmatched()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["*.rs".to_owned()]
        );
        assert!(specs.matches(b"main.rs", false));
        assert!(specs.unmatched().next().is_none());
    }
}
