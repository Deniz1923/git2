//! Git-style comparisons between HEAD, the index, and the working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bstr::{BString, ByteSlice};

use crate::object::GitOid;
use crate::pathspec::Pathspec;
use crate::recovery::MAX_CAS_BYTES;
use crate::repository::{LocalRepository, decode_index_in};
use crate::{Error, Result};

/// One side of a two-column Git status entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusCode {
    Added,
    Modified,
    Deleted,
    TypeChanged,
    Renamed,
    Copied,
    Unmerged,
    Untracked,
}

impl StatusCode {
    /// Return the porcelain-v1 byte for this status.
    #[must_use]
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Added => b'A',
            Self::Modified => b'M',
            Self::Deleted => b'D',
            Self::TypeChanged => b'T',
            Self::Renamed => b'R',
            Self::Copied => b'C',
            Self::Unmerged => b'U',
            Self::Untracked => b'?',
        }
    }
}

/// Git's two-letter unmerged status for one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictCode {
    /// Both sides deleted the path (`DD`).
    BothDeleted,
    /// Added by us (`AU`).
    AddedByUs,
    /// Deleted by them (`UD`).
    DeletedByThem,
    /// Added by them (`UA`).
    AddedByThem,
    /// Deleted by us (`DU`).
    DeletedByUs,
    /// Both sides added the path (`AA`).
    BothAdded,
    /// Both sides modified the path (`UU`).
    BothModified,
}

impl ConflictCode {
    /// Return the two porcelain-v1 bytes for this conflict.
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8; 2] {
        match self {
            Self::BothDeleted => b"DD",
            Self::AddedByUs => b"AU",
            Self::DeletedByThem => b"UD",
            Self::AddedByThem => b"UA",
            Self::DeletedByUs => b"DU",
            Self::BothAdded => b"AA",
            Self::BothModified => b"UU",
        }
    }

    fn from_stage_mask(mask: u8) -> Option<Self> {
        Some(match mask {
            1 => Self::BothDeleted,
            2 => Self::AddedByUs,
            3 => Self::DeletedByThem,
            4 => Self::AddedByThem,
            5 => Self::DeletedByUs,
            6 => Self::BothAdded,
            7 => Self::BothModified,
            _ => return None,
        })
    }
}

struct ConflictInfo {
    index: gix::index::State,
    codes: BTreeMap<Vec<u8>, ConflictCode>,
    stage_zero: BTreeMap<Vec<u8>, (u32, GitOid)>,
}

/// Status for one byte-safe repository-relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: BString,
    pub staged: Option<StatusCode>,
    pub worktree: Option<StatusCode>,
    /// For a staged rename or copy, the HEAD path the entry was rewritten from.
    ///
    /// `path` is always the destination (current) path. This is `None` for every
    /// other change type.
    pub source_path: Option<BString>,
    /// Git's two-letter unmerged status when the index has conflict stages.
    pub conflict: Option<ConflictCode>,
}

/// Options controlling rename detection for [`LocalRepository::status_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StatusOptions {
    /// Detect rewrites (renames) between `HEAD` and the index.
    ///
    /// When `false`, rewrite tracking is disabled so the result contains plain
    /// delete/add pairs regardless of `status.renames` / `diff.renames` config.
    pub find_renames: bool,
    /// Similarity threshold as a fraction in `0.0..=1.0` when `find_renames` is `true`.
    ///
    /// `None` uses Git's default of 50 percent. `Some(1.0)` requires an exact
    /// rename, while `Some(0.0)` accepts any delete/add pair.
    pub rename_threshold: Option<f32>,
}

/// A deterministic, path-sorted repository status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryStatus {
    pub entries: Vec<StatusEntry>,
}

impl RepositoryStatus {
    /// Return true when HEAD, the index, and the eligible working tree agree.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    /// Encode Git-compatible two-column porcelain v1.
    ///
    /// With `nul_terminated`, every path is emitted as raw bytes, records are
    /// NUL-delimited, and a rewrite emits the destination path followed by the
    /// source path. Otherwise every path is C-quoted exactly like Git's porcelain,
    /// records end in a newline, and a rewrite is rendered as
    /// `<source> -> <destination>`.
    #[must_use]
    pub fn porcelain_v1(&self, nul_terminated: bool) -> Vec<u8> {
        self.porcelain_v1_with(nul_terminated, None)
    }

    /// Encode Git's short status with `color.status.<slot>` colors.
    ///
    /// `-z` and `--porcelain` callers pass `None`; Git never colors those
    /// machine-readable forms.
    #[must_use]
    pub fn porcelain_v1_with(
        &self,
        nul_terminated: bool,
        palette: Option<&crate::color::Palette>,
    ) -> Vec<u8> {
        let mut output = Vec::new();
        let terminator = if nul_terminated { 0 } else { b'\n' };
        for entry in &self.entries {
            if let Some(conflict) = entry.conflict {
                let code = conflict.as_bytes();
                if let Some(palette) = palette {
                    crate::color::Palette::paint(&mut output, &palette.status_changed, code);
                } else {
                    output.extend_from_slice(code);
                }
                output.push(b' ');
                if nul_terminated {
                    output.extend_from_slice(entry.path.as_ref());
                } else {
                    quote_c_style(entry.path.as_ref(), &mut output);
                }
                output.push(terminator);
                continue;
            }
            if entry.staged.is_none() && entry.worktree == Some(StatusCode::Untracked) {
                let letter = b"??";
                if let Some(palette) = palette {
                    crate::color::Palette::paint(&mut output, &palette.status_untracked, letter);
                } else {
                    output.extend_from_slice(letter);
                }
            } else {
                let staged = entry.staged.map_or(b' ', StatusCode::as_byte);
                let worktree = entry.worktree.map_or(b' ', StatusCode::as_byte);
                for (letter, status, is_staged) in [
                    (staged, entry.staged, true),
                    (worktree, entry.worktree, false),
                ] {
                    if let Some(palette) = palette
                        && letter != b' '
                        && let Some(status) = status
                    {
                        let color = if is_staged {
                            match status {
                                StatusCode::Added | StatusCode::Copied => &palette.status_added,
                                _ => &palette.status_updated,
                            }
                        } else {
                            &palette.status_changed
                        };
                        crate::color::Palette::paint(&mut output, color, &[letter]);
                    } else {
                        output.push(letter);
                    }
                }
            }
            output.push(b' ');
            if let Some(source) = &entry.source_path {
                if nul_terminated {
                    output.extend_from_slice(entry.path.as_ref());
                    output.push(0);
                    output.extend_from_slice(source.as_ref());
                    output.push(0);
                    continue;
                }
                quote_c_style(source.as_ref(), &mut output);
                output.extend_from_slice(b" -> ");
                quote_c_style(entry.path.as_ref(), &mut output);
            } else if nul_terminated {
                output.extend_from_slice(entry.path.as_ref());
            } else {
                quote_c_style(entry.path.as_ref(), &mut output);
            }
            output.push(terminator);
        }
        output
    }
}

/// Append a Git-style C-quoted path, leaving paths that need no quoting untouched.
pub(crate) fn quote_c_style(path: &[u8], out: &mut Vec<u8>) {
    let needs_quoting = path
        .iter()
        .any(|&byte| byte == b'"' || byte == b'\\' || byte <= 0x20 || byte == 0x7f || byte >= 0x80);
    if !needs_quoting {
        out.extend_from_slice(path);
        return;
    }
    out.push(b'"');
    for &byte in path {
        match byte {
            b'\x07' => out.extend_from_slice(b"\\a"),
            b'\x08' => out.extend_from_slice(b"\\b"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\x0b' => out.extend_from_slice(b"\\v"),
            b'\x0c' => out.extend_from_slice(b"\\f"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x20..=0x7e => out.push(byte),
            other => {
                out.push(b'\\');
                out.push(b'0' + ((other >> 6) & 0x07));
                out.push(b'0' + ((other >> 3) & 0x07));
                out.push(b'0' + (other & 0x07));
            }
        }
    }
    out.push(b'"');
}

impl LocalRepository {
    /// Compare HEAD, the index, and the working tree without rename detection.
    ///
    /// Use [`Self::status_with_options`] to request renames with an explicit
    /// similarity threshold, as `git status -M` does.
    ///
    /// # Errors
    ///
    /// Returns an error if Git metadata, objects, ignores, or working-copy paths cannot be read.
    pub fn status(&self) -> Result<RepositoryStatus> {
        self.status_with_options(StatusOptions::default())
    }

    /// Compare HEAD, the index, and the working tree with optional rename detection.
    ///
    /// With [`StatusOptions::find_renames`] set, rewrites between HEAD and the index
    /// are detected with the requested similarity threshold by gix's status rewrite
    /// tracker. Without it, rewrite tracking is disabled outright so callers get the
    /// same delete/add pairs as `git status` with `diff.renames=false`.
    ///
    /// Index-to-worktree rewrites are intentionally not enabled: Git reports those
    /// only for intent-to-add entries, which gix's tracker does not model, and
    /// enabling it would falsely report ordinary work-tree renames.
    ///
    /// # Errors
    ///
    /// Returns an error if Git metadata, objects, ignores, or working-copy paths cannot be read.
    pub fn status_with_options(&self, options: StatusOptions) -> Result<RepositoryStatus> {
        self.status_lines(options, Vec::new())
    }

    /// Compare HEAD, the index, and the working tree while limiting results to `paths`.
    ///
    /// `paths` are CWD-relative Git pathspecs resolved against `cwd`, matching
    /// `git status -- <pathspec>...` including rename splitting when only one side of a
    /// detected rename is selected.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid pathspecs or when Git metadata, objects, ignores, or
    /// working-copy paths cannot be read.
    pub fn status_with_pathspec(
        &self,
        options: StatusOptions,
        cwd: &Path,
        paths: &[OsString],
    ) -> Result<RepositoryStatus> {
        let pathspec = Pathspec::parse(self.workdir(), cwd, paths)?;
        if pathspec.is_empty() {
            return self.status_with_options(options);
        }
        // Rename detection runs before Git applies a pathspec, so a detected rename whose
        // source and destination are both selected stays one entry while selecting only one
        // side splits it into a deletion or addition. Compute the full status and filter it.
        let status = self.status_with_options(options)?;
        let mut entries = Vec::with_capacity(status.entries.len());
        for mut entry in status.entries {
            let path_match = pathspec.matches(entry.path.as_slice(), false);
            let source_match = entry
                .source_path
                .as_ref()
                .is_some_and(|source| pathspec.matches(source.as_slice(), false));
            match entry.source_path.as_ref() {
                None if path_match => entries.push(entry),
                None => {}
                Some(_) if path_match && source_match => entries.push(entry),
                Some(source) => {
                    if path_match {
                        entry.staged = Some(StatusCode::Added);
                        entry.source_path = None;
                        entries.push(entry);
                    } else if source_match {
                        entries.push(StatusEntry {
                            path: source.clone(),
                            staged: Some(StatusCode::Deleted),
                            worktree: None,
                            source_path: None,
                            conflict: None,
                        });
                    }
                }
            }
        }
        Ok(RepositoryStatus { entries })
    }

    #[allow(clippy::too_many_lines)]
    fn status_lines(
        &self,
        options: StatusOptions,
        patterns: Vec<BString>,
    ) -> Result<RepositoryStatus> {
        if self.ref_storage() == crate::recovery::RefStorage::Reftable {
            return self.reftable_status_lines(options, patterns);
        }
        // Commands that need per-file entries run on an expanded index. gix reads the
        // on-disk index by default, so inject the expanded state explicitly.
        let index_state = if let Some(bytes) = self
            .meta_root()?
            .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
        {
            let index = decode_index_in(&bytes, self.object_format())?;
            crate::repository::validate_index_with(&index, true)?;
            crate::repository::expand_index_from_git_dir(self.git_dir(), &index)?
        } else {
            gix::index::State::new(self.object_format().to_gix())
        };
        let (index_state, skipped) = prepare_status_index(self, index_state);
        let tracked_paths: BTreeSet<Vec<u8>> = index_state
            .entries()
            .iter()
            .map(|entry| entry.path(&index_state).to_vec())
            .collect();
        let index_file = gix::index::File::from_state(index_state, self.inner.index_path());
        let platform = self
            .inner
            .status(gix::progress::Discard)
            .map_err(|error| Error::Gix(error.to_string()))?
            .index(index_file.into())
            .untracked_files(gix::status::UntrackedFiles::Files)
            // Git reports initialized submodules whose checked-out commit, index, or worktree
            // differs from the pinned gitlink (` M sub`). `AsConfigured` honours
            // `diff.ignoreSubmodules` / `submodule.<name>.ignore` the same way Git does.
            .index_worktree_submodules(gix::status::Submodule::AsConfigured { check_dirty: false });
        let platform = if options.find_renames {
            let percentage = options.rename_threshold.unwrap_or(0.5);
            let rewrites = gix::diff::Rewrites {
                percentage: Some(percentage),
                ..gix::diff::Rewrites::default()
            };
            platform
                .tree_index_track_renames(gix::status::tree_index::TrackRenames::Given(rewrites))
        } else {
            platform.tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        };
        let statuses = platform
            .into_iter(patterns)
            .map_err(|error| Error::Gix(error.to_string()))?;
        let mut entries = BTreeMap::<Vec<u8>, StatusEntry>::new();
        for status in statuses {
            let status = status.map_err(|error| Error::Gix(error.to_string()))?;
            match status {
                gix::status::Item::IndexWorktree(change) => {
                    let Some(summary) = change.summary() else {
                        continue;
                    };
                    let code = match summary {
                        gix::status::index_worktree::iter::Summary::Removed => StatusCode::Deleted,
                        gix::status::index_worktree::iter::Summary::Added => StatusCode::Untracked,
                        gix::status::index_worktree::iter::Summary::IntentToAdd => {
                            StatusCode::Added
                        }
                        gix::status::index_worktree::iter::Summary::Modified => {
                            StatusCode::Modified
                        }
                        gix::status::index_worktree::iter::Summary::TypeChange => {
                            StatusCode::TypeChanged
                        }
                        gix::status::index_worktree::iter::Summary::Renamed => StatusCode::Renamed,
                        gix::status::index_worktree::iter::Summary::Copied => StatusCode::Copied,
                        gix::status::index_worktree::iter::Summary::Conflict => {
                            StatusCode::Unmerged
                        }
                    };
                    let path = change.rela_path().to_vec();
                    // An out-of-cone path that is absent stays skip-worktree in Git; do not
                    // turn it into a deletion merely because status cleared the flag to scan
                    // materialized files and untracked entries.
                    if code == StatusCode::Deleted && skipped.contains(&path) {
                        continue;
                    }
                    entry_for(&mut entries, path).worktree = Some(code);
                }
                gix::status::Item::TreeIndex(change) => {
                    apply_tree_index_change(&mut entries, &change);
                }
            }
        }
        if !skipped.is_empty() {
            collapse_sparse_untracked(self, &mut entries, &tracked_paths)?;
        }
        self.finalize_status_entries(entries)
    }

    fn finalize_status_entries(
        &self,
        entries: BTreeMap<Vec<u8>, StatusEntry>,
    ) -> Result<RepositoryStatus> {
        let mut entries: Vec<StatusEntry> = entries.into_values().collect();
        let conflicts = self.conflict_info()?;
        let conflict_paths: Vec<Vec<u8>> = conflicts.codes.keys().cloned().collect();
        for (path, code) in conflicts.codes {
            if let Some(&(mode, oid)) = conflicts.stage_zero.get(&path) {
                // Git keeps the unmerged staged letter but reports the worktree column from the
                // ordinary stage-0 entry, which is how a malformed stage-0-plus-stages index
                // renders as `AM`, `UM`, or `UD` rather than a single conflict code.
                let worktree = stage_zero_worktree_code(
                    self,
                    &path,
                    mode,
                    oid,
                    &conflicts.index,
                    self.object_format(),
                )?;
                let position = if let Some(position) = entries
                    .iter()
                    .position(|entry| entry.path.as_slice() == path.as_slice())
                {
                    position
                } else {
                    entries.push(StatusEntry {
                        path: BString::from(path),
                        staged: None,
                        worktree: None,
                        source_path: None,
                        conflict: None,
                    });
                    entries.len() - 1
                };
                let entry = &mut entries[position];
                if entry.staged.is_none() {
                    entry.staged = Some(StatusCode::Unmerged);
                }
                entry.worktree = Some(worktree);
                entry.conflict = None;
                entry.source_path = None;
                continue;
            }
            let entry = entries
                .iter_mut()
                .find(|entry| entry.path.as_slice() == path.as_slice());
            match entry {
                Some(entry) => {
                    entry.conflict = Some(code);
                    entry.staged = None;
                    entry.worktree = None;
                    entry.source_path = None;
                }
                None => entries.push(StatusEntry {
                    path: BString::from(path),
                    staged: None,
                    worktree: None,
                    source_path: None,
                    conflict: Some(code),
                }),
            }
        }
        // A conflicted path replaced by a directory stays opaque: Git does not walk it as an
        // untracked directory, so no child below a conflict is reported separately.
        entries.retain(|entry| {
            entry.worktree != Some(StatusCode::Untracked)
                || !conflict_paths.iter().any(|conflict| {
                    entry.path.len() > conflict.len()
                        && entry.path.starts_with(conflict)
                        && entry.path[conflict.len()] == b'/'
                })
        });
        entries.sort_by(|left, right| {
            let left_untracked =
                left.staged.is_none() && left.worktree == Some(StatusCode::Untracked);
            let right_untracked =
                right.staged.is_none() && right.worktree == Some(StatusCode::Untracked);
            left_untracked
                .cmp(&right_untracked)
                .then_with(|| left.path.cmp(&right.path))
        });
        Ok(RepositoryStatus { entries })
    }

    /// Compute the reftable `HEAD` tree id without relying on gix's ref lookup.
    fn reftable_head_tree(&self) -> Result<Option<gix::ObjectId>> {
        let view = self.live_ref_view()?;
        let trimmed = crate::reset::trim_newline(view.head.as_slice());
        let head_oid = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
            crate::refs::resolve_view_ref(&view, target)?.1
        } else {
            Some(crate::object::GitOid::from_hex(trimmed)?)
        };
        let Some(head_oid) = head_oid else {
            return Ok(None);
        };
        let objects = crate::store::ObjectStore::open(self.git_dir())?;
        let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
        let commit_oid = crate::refs::peel_to_commit(&mut reader, head_oid)?;
        let object = reader.read(commit_oid)?;
        let tree = crate::object::Commit::parse(&object.data)?.tree;
        Ok(Some(gix::ObjectId::from_bytes_or_panic(tree.as_slice())))
    }

    /// Status for a reftable repository. gix's status platform reads `HEAD` and submodule state
    /// through the ref store, which it cannot do for reftable, so both sides are driven with an
    /// explicitly resolved tree and a no-op submodule resolver.
    fn reftable_status_lines(
        &self,
        options: StatusOptions,
        patterns: Vec<BString>,
    ) -> Result<RepositoryStatus> {
        let mut entries = BTreeMap::<Vec<u8>, StatusEntry>::new();
        let index = match self
            .meta_root()?
            .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
        {
            Some(bytes) => {
                let index = decode_index_in(&bytes, self.object_format())?;
                crate::repository::validate_index_with(&index, true)?;
                crate::repository::expand_index_from_git_dir(self.git_dir(), &index)?
            }
            None => gix::index::State::new(self.object_format().to_gix()),
        };
        let (index, skipped) = prepare_status_index(self, index);
        let tracked_paths: BTreeSet<Vec<u8>> = index
            .entries()
            .iter()
            .map(|entry| entry.path(&index).to_vec())
            .collect();
        let dirwalk = self
            .inner
            .dirwalk_options()
            .map_err(|error| Error::Gix(error.to_string()))?
            .emit_untracked(gix::dir::walk::EmissionMode::Matching);
        let mut worktree = WorktreeEntries::default();
        let mut progress = gix::progress::Discard;
        let should_interrupt = std::sync::atomic::AtomicBool::new(false);
        self.inner
            .index_worktree_status(
                &index,
                patterns,
                &mut worktree,
                gix::status::plumbing::index_as_worktree::traits::FastEq,
                ReftableSubmodules {
                    workdir: self.workdir().to_owned(),
                },
                &mut progress,
                &should_interrupt,
                gix::status::index_worktree::Options {
                    sorting: None,
                    dirwalk_options: Some(dirwalk),
                    rewrites: None,
                    thread_limit: Some(1),
                },
            )
            .map_err(|error| Error::Gix(error.to_string()))?;
        for (summary, path) in worktree.items {
            if summary == gix::status::index_worktree::iter::Summary::Removed
                && skipped.contains(&path)
            {
                continue;
            }
            apply_index_worktree_change(&mut entries, Some(summary), path);
        }
        if !skipped.is_empty() {
            collapse_sparse_untracked(self, &mut entries, &tracked_paths)?;
        }
        if let Some(tree) = self.reftable_head_tree()? {
            let renames = if options.find_renames {
                gix::status::tree_index::TrackRenames::Given(gix::diff::Rewrites {
                    percentage: Some(options.rename_threshold.unwrap_or(0.5)),
                    ..gix::diff::Rewrites::default()
                })
            } else {
                gix::status::tree_index::TrackRenames::Disabled
            };
            self.inner
                .tree_index_status(&tree, &index, None, renames, |change, _, _| {
                    apply_tree_index_change(&mut entries, &change);
                    Ok::<_, std::convert::Infallible>(std::ops::ControlFlow::Continue(()))
                })
                .map_err(|error| Error::Gix(error.to_string()))?;
        } else {
            // An unborn branch has the empty tree as HEAD, so every stage-0 index entry is a
            // staged addition. gix cannot diff against a tree object that was never written.
            for entry in index.entries() {
                if entry.stage_raw() != 0 {
                    continue;
                }
                let path = entry.path(&index).to_vec();
                entry_for(&mut entries, path).staged = Some(StatusCode::Added);
            }
        }
        self.finalize_status_entries(entries)
    }

    /// Read unmerged index stages into Git's two-letter conflict codes.
    fn conflict_info(&self) -> Result<ConflictInfo> {
        let meta = self.meta_root()?;
        let Some(bytes) = meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
            return Ok(ConflictInfo {
                index: gix::index::State::new(self.object_format().to_gix()),
                codes: BTreeMap::new(),
                stage_zero: BTreeMap::new(),
            });
        };
        let index = decode_index_in(&bytes, self.object_format())?;
        let mut masks = BTreeMap::<Vec<u8>, u8>::new();
        let mut stage_zero = BTreeMap::new();
        for entry in index.entries() {
            let path = entry.path(&index).to_vec();
            let stage = entry.stage_raw();
            if stage == 0 {
                let oid = GitOid::from_raw(entry.id.as_slice(), self.object_format())
                    .unwrap_or_else(|_| self.object_format().zero());
                stage_zero.insert(path, (entry.mode.bits(), oid));
                continue;
            }
            let bit = 1_u8 << (stage.saturating_sub(1).min(2));
            *masks.entry(path).or_default() |= bit;
        }
        let codes = masks
            .into_iter()
            .filter_map(|(path, mask)| ConflictCode::from_stage_mask(mask).map(|code| (path, code)))
            .collect();
        Ok(ConflictInfo {
            index,
            codes,
            stage_zero,
        })
    }
}

fn stage_zero_worktree_code(
    repo: &LocalRepository,
    path: &[u8],
    mode: u32,
    oid: GitOid,
    index: &gix::index::State,
    format: crate::object::ObjectFormat,
) -> Result<StatusCode> {
    match crate::diff::worktree_entry_identity(repo, path, index, mode, format)? {
        None => Ok(StatusCode::Deleted),
        Some((worktree_mode, worktree_oid)) => {
            if worktree_mode & 0o170_000 != mode & 0o170_000 {
                Ok(StatusCode::TypeChanged)
            } else if worktree_mode != mode || worktree_oid != oid {
                Ok(StatusCode::Modified)
            } else {
                // The worktree agrees with the stage-0 entry, so Git keeps the unmerged letter.
                Ok(StatusCode::Unmerged)
            }
        }
    }
}

#[derive(Default)]
struct WorktreeEntries {
    items: Vec<(gix::status::index_worktree::iter::Summary, Vec<u8>)>,
}

impl<'a> gix::status::plumbing::index_as_worktree_with_renames::VisitEntry<'a> for WorktreeEntries {
    type ContentChange = <gix::status::plumbing::index_as_worktree::traits::FastEq as gix::status::plumbing::index_as_worktree::traits::CompareBlobs>::Output;
    type SubmoduleStatus = ();

    fn visit_entry(
        &mut self,
        entry: gix::status::plumbing::index_as_worktree_with_renames::Entry<
            'a,
            Self::ContentChange,
            Self::SubmoduleStatus,
        >,
    ) {
        if let Some(summary) = entry.summary() {
            self.items
                .push((summary, entry.destination_rela_path().to_vec()));
        }
    }
}

/// Resolve submodule state without gix's ref store, which cannot read a reftable superproject's
/// or submodule's HEAD. The only state needed for Git's default ` M sub` is whether the
/// submodule's checked-out commit differs from the gitlink.
#[derive(Clone)]
struct ReftableSubmodules {
    workdir: PathBuf,
}

impl gix::status::plumbing::index_as_worktree::traits::SubmoduleStatus for ReftableSubmodules {
    type Output = ();
    type Error = std::io::Error;

    fn status(
        &mut self,
        entry: &gix::index::Entry,
        rela_path: &bstr::BStr,
    ) -> std::result::Result<Option<Self::Output>, Self::Error> {
        let Some(head) = submodule_head_oid(&self.workdir, rela_path.as_ref())? else {
            return Ok(None);
        };
        let expected = entry.id.to_hex().to_string();
        Ok((!head.to_hex().eq_ignore_ascii_case(&expected)).then_some(()))
    }
}

/// Collapse untracked files below an excluded directory into one directory entry.
///
/// Git reports `?? pruned/extra/` rather than every file below it when nothing tracked or
/// otherwise changed lives there. This mirrors that shape for entries outside the cone while
/// preserving git2's all-files reporting everywhere else.
fn collapse_sparse_untracked(
    repo: &LocalRepository,
    entries: &mut BTreeMap<Vec<u8>, StatusEntry>,
    tracked: &BTreeSet<Vec<u8>>,
) -> Result<()> {
    let Some(patterns) = crate::sparse::SparsePatterns::load(repo.git_dir(), repo.ignore_case())?
    else {
        return Ok(());
    };
    let untracked: Vec<Vec<u8>> = entries
        .iter()
        .filter(|(_, entry)| {
            entry.staged.is_none()
                && entry.worktree == Some(StatusCode::Untracked)
                && entry.source_path.is_none()
        })
        .map(|(path, _)| path.clone())
        .collect();
    let mut groups: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = BTreeMap::new();
    for path in untracked {
        let Some(mut current) = parent_dir(&path) else {
            continue;
        };
        let mut candidate = None;
        loop {
            if !patterns.is_outside_dir(current.as_bstr())
                || !directory_is_wholly_untracked(&current, tracked, entries)
            {
                break;
            }
            candidate = Some(current.clone());
            let Some(parent) = parent_dir(&current) else {
                break;
            };
            current = parent;
        }
        if let Some(dir) = candidate {
            groups.entry(dir).or_default().push(path);
        }
    }
    for (dir, paths) in groups {
        let mut prefix = dir.clone();
        prefix.push(b'/');
        for path in paths {
            if path.starts_with(prefix.as_slice()) {
                entries.remove(&path);
            }
        }
        let mut directory = dir;
        directory.push(b'/');
        entries
            .entry(directory.clone())
            .or_insert_with(|| StatusEntry {
                path: BString::from(directory),
                staged: None,
                worktree: Some(StatusCode::Untracked),
                source_path: None,
                conflict: None,
            });
    }
    Ok(())
}

fn parent_dir(path: &[u8]) -> Option<Vec<u8>> {
    path.rfind_byte(b'/')
        .map(|slash| path[..slash].to_vec())
        .filter(|dir| !dir.is_empty())
}

fn directory_is_wholly_untracked(
    dir: &[u8],
    tracked: &BTreeSet<Vec<u8>>,
    entries: &BTreeMap<Vec<u8>, StatusEntry>,
) -> bool {
    let mut prefix = dir.to_vec();
    prefix.push(b'/');
    if tracked
        .iter()
        .any(|path| path.as_slice() == dir || path.starts_with(prefix.as_slice()))
    {
        return false;
    }
    !entries.iter().any(|(path, entry)| {
        path.starts_with(prefix.as_slice())
            && (entry.staged.is_some()
                || entry.conflict.is_some()
                || entry.worktree != Some(StatusCode::Untracked))
    })
}

/// Drop skip-worktree bits for status scans in a sparse checkout.
///
/// Git still reports materialized modifications and untracked entries outside the cone. gix
/// treats `SKIP_WORKTREE` as authoritative and would both hide those files and prune their
/// directory from the untracked walk. Clearing the bit while remembering the original paths
/// reproduces Git's output; the caller suppresses spurious deletions for the absent ones.
fn prepare_status_index(
    repo: &LocalRepository,
    mut index: gix::index::State,
) -> (gix::index::State, BTreeSet<Vec<u8>>) {
    let mut skipped = BTreeSet::new();
    if repo.inner.config_snapshot().boolean("core.sparseCheckout") != Some(true) {
        return (index, skipped);
    }
    for entry in index.entries() {
        if entry
            .flags
            .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        {
            skipped.insert(entry.path(&index).to_vec());
        }
    }
    if !skipped.is_empty() {
        for entry in index.entries_mut() {
            entry.flags.remove(gix::index::entry::Flags::SKIP_WORKTREE);
        }
    }
    (index, skipped)
}

pub(crate) fn submodule_head_oid(
    workdir: &Path,
    rela_path: &[u8],
) -> std::io::Result<Option<GitOid>> {
    let submodule = workdir.join(std::ffi::OsStr::from_bytes(rela_path));
    let dot_git = submodule.join(".git");
    let metadata = match std::fs::symlink_metadata(&dot_git) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let git_dir = if metadata.file_type().is_dir() {
        dot_git
    } else if metadata.file_type().is_file() {
        let contents = std::fs::read(&dot_git)?;
        let Some(path) = contents
            .trim_ascii()
            .strip_prefix(b"gitdir: ".as_slice())
            .map(<[u8]>::trim_ascii)
        else {
            return Ok(None);
        };
        let path = Path::new(std::ffi::OsStr::from_bytes(path));
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            submodule.join(path)
        }
    } else {
        return Ok(None);
    };
    let common_dir = match std::fs::read(git_dir.join("commondir")) {
        Ok(bytes) => {
            let path = Path::new(std::ffi::OsStr::from_bytes(bytes.trim_ascii()));
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                git_dir.join(path)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
        Err(error) => return Err(error),
    };
    let storage = crate::repository::ref_storage_from_config(&common_dir)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    match storage {
        crate::recovery::RefStorage::Files => files_head_oid(&git_dir, &common_dir),
        crate::recovery::RefStorage::Reftable => reftable_head_oid(&git_dir, &common_dir),
    }
}

fn files_head_oid(git_dir: &Path, common_dir: &Path) -> std::io::Result<Option<GitOid>> {
    let head = match std::fs::read(git_dir.join("HEAD")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let trimmed = head.trim_ascii();
    if let Some(target) = trimmed.strip_prefix(b"ref: ".as_slice()) {
        for dir in [git_dir, common_dir] {
            let path = dir.join(std::ffi::OsStr::from_bytes(target));
            match std::fs::read(&path) {
                Ok(bytes) => return Ok(GitOid::from_hex(bytes.trim_ascii()).ok()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let packed = match std::fs::read(common_dir.join("packed-refs")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        for line in packed.split(|byte| *byte == b'\n') {
            if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
                continue;
            }
            let Some(space) = line.iter().position(|byte| *byte == b' ') else {
                continue;
            };
            if line[space + 1..].trim_ascii() == target {
                return Ok(GitOid::from_hex(&line[..space]).ok());
            }
        }
        return Ok(None);
    }
    Ok(GitOid::from_hex(trimmed).ok())
}

fn reftable_head_oid(git_dir: &Path, common_dir: &Path) -> std::io::Result<Option<GitOid>> {
    let stack = crate::reftable::read_stack_scoped(git_dir, common_dir)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let Some(head) = crate::reftable::synthesize_head(&stack) else {
        return Ok(None);
    };
    let trimmed = head.as_slice().trim_ascii();
    if let Some(target) = trimmed.strip_prefix(b"ref: ".as_slice()) {
        let mut current = BString::from(target);
        for _ in 0..32 {
            match stack.refs.get(current.as_slice()) {
                Some(crate::reftable::RefValue::Symref(next)) => current = next.clone(),
                Some(crate::reftable::RefValue::Oid { oid, .. }) => return Ok(Some(*oid)),
                None => return Ok(None),
            }
        }
        return Ok(None);
    }
    Ok(GitOid::from_hex(trimmed).ok())
}

fn apply_index_worktree_change(
    entries: &mut BTreeMap<Vec<u8>, StatusEntry>,
    summary: Option<gix::status::index_worktree::iter::Summary>,
    path: Vec<u8>,
) {
    let Some(summary) = summary else {
        return;
    };
    let code = match summary {
        gix::status::index_worktree::iter::Summary::Removed => StatusCode::Deleted,
        gix::status::index_worktree::iter::Summary::Added => StatusCode::Untracked,
        gix::status::index_worktree::iter::Summary::IntentToAdd => StatusCode::Added,
        gix::status::index_worktree::iter::Summary::Modified => StatusCode::Modified,
        gix::status::index_worktree::iter::Summary::TypeChange => StatusCode::TypeChanged,
        gix::status::index_worktree::iter::Summary::Renamed => StatusCode::Renamed,
        gix::status::index_worktree::iter::Summary::Copied => StatusCode::Copied,
        gix::status::index_worktree::iter::Summary::Conflict => StatusCode::Unmerged,
    };
    entry_for(entries, path).worktree = Some(code);
}

fn apply_tree_index_change(
    entries: &mut BTreeMap<Vec<u8>, StatusEntry>,
    change: &gix::diff::index::ChangeRef<'_, '_>,
) {
    let (code, source) = match change {
        gix::diff::index::ChangeRef::Addition { .. } => (StatusCode::Added, None),
        gix::diff::index::ChangeRef::Deletion { .. } => (StatusCode::Deleted, None),
        gix::diff::index::ChangeRef::Modification {
            previous_entry_mode,
            entry_mode,
            ..
        } => {
            let code = if (*previous_entry_mode == gix::index::entry::Mode::SYMLINK)
                == (*entry_mode == gix::index::entry::Mode::SYMLINK)
            {
                StatusCode::Modified
            } else {
                StatusCode::TypeChanged
            };
            (code, None)
        }
        gix::diff::index::ChangeRef::Rewrite {
            source_location,
            copy,
            ..
        } => {
            let code = if *copy {
                StatusCode::Copied
            } else {
                StatusCode::Renamed
            };
            (code, Some(BString::from(source_location.as_ref().to_vec())))
        }
    };
    let path = change.location().to_vec();
    let entry = entry_for(entries, path);
    entry.staged = Some(code);
    if source.is_some() {
        entry.source_path = source;
    }
}

fn entry_for(entries: &mut BTreeMap<Vec<u8>, StatusEntry>, path: Vec<u8>) -> &mut StatusEntry {
    entries.entry(path.clone()).or_insert_with(|| StatusEntry {
        path: BString::from(path),
        staged: None,
        worktree: None,
        source_path: None,
        conflict: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_is_byte_safe_and_handles_untracked() {
        let status = RepositoryStatus {
            entries: vec![
                StatusEntry {
                    path: BString::from(vec![b'a', 0xff]),
                    staged: Some(StatusCode::Modified),
                    worktree: Some(StatusCode::Deleted),
                    source_path: None,
                    conflict: None,
                },
                StatusEntry {
                    path: BString::from("new"),
                    staged: None,
                    worktree: Some(StatusCode::Untracked),
                    source_path: None,
                    conflict: None,
                },
            ],
        };
        assert_eq!(status.porcelain_v1(true), b"MD a\xff\0?? new\0");
    }

    #[test]
    fn porcelain_encodes_renames_in_both_forms() {
        let status = RepositoryStatus {
            entries: vec![StatusEntry {
                path: BString::from("new name.txt"),
                staged: Some(StatusCode::Renamed),
                worktree: Some(StatusCode::Modified),
                source_path: Some(BString::from("old\tname.txt")),
                conflict: None,
            }],
        };
        assert_eq!(
            status.porcelain_v1(true),
            b"RM new name.txt\0old\tname.txt\0"
        );
        assert_eq!(
            status.porcelain_v1(false),
            b"RM \"old\\tname.txt\" -> \"new name.txt\"\n"
        );
    }

    #[test]
    fn porcelain_quote_c_style_matches_git() {
        let mut out = Vec::new();
        quote_c_style(b"plain.txt", &mut out);
        quote_c_style(b"tab\ttab \"q\" \\ \xff\x01", &mut out);
        assert_eq!(out, b"plain.txt\"tab\\ttab \\\"q\\\" \\\\ \\377\\001\"");
    }
}
