//! Git-style comparisons between HEAD, the index, and the working tree.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bstr::{BStr, BString, ByteSlice};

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
    Ignored,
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
            Self::Ignored => b'!',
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

/// Detailed state of a submodule relative to the commit pinned in its gitlink.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubmoduleState {
    /// The submodule's `HEAD` differs from the pinned commit.
    pub commit_changed: bool,
    /// The submodule has tracked changes in its index or worktree.
    pub modified: bool,
    /// The submodule has untracked files.
    pub untracked: bool,
}

impl SubmoduleState {
    /// Return true when any part of the submodule differs from the pinned commit.
    #[must_use]
    pub const fn is_dirty(self) -> bool {
        self.commit_changed || self.modified || self.untracked
    }

    /// Return Git's short-format worktree letter for this state.
    #[must_use]
    pub const fn short_letter(self) -> u8 {
        if self.commit_changed {
            b'M'
        } else if self.modified {
            b'm'
        } else if self.untracked {
            b'?'
        } else {
            b' '
        }
    }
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
    /// Dirty state for a gitlink path, when the submodule is initialized.
    pub submodule: Option<SubmoduleState>,
}

/// How untracked files are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UntrackedMode {
    /// Do not report untracked files (`-uno`).
    No,
    /// Collapse wholly untracked directories (`-unormal`, Git's default).
    Normal,
    /// Report every untracked file (`-uall`).
    #[default]
    All,
}

/// How ignored files are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IgnoreMode {
    /// Do not report ignored files (`--ignored=no`).
    #[default]
    No,
    /// Collapse wholly ignored directories (`--ignored=traditional`).
    Traditional,
    /// Report every ignored file (`--ignored=matching`).
    Matching,
}

impl IgnoreMode {
    /// Return true when ignored paths should be collected and shown.
    #[must_use]
    pub const fn includes(self) -> bool {
        !matches!(self, Self::No)
    }

    /// Return true when wholly ignored directories should be collapsed.
    #[must_use]
    pub const fn collapses(self) -> bool {
        matches!(self, Self::Traditional)
    }
}

/// Status output format selected by the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFormat {
    /// Git's default human-readable long format.
    #[default]
    Long,
    /// Two-column short format (`-s`).
    Short,
    /// Machine-readable porcelain v1.
    PorcelainV1,
    /// Machine-readable porcelain v2.
    PorcelainV2,
}

/// Options controlling how a computed status is rendered.
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct StatusRenderOptions<'a> {
    /// Selected output format.
    pub format: StatusFormat,
    /// Terminate records with NUL (`-z`); valid for porcelain formats only.
    pub nul: bool,
    /// Emit branch headers for short and v2 formats (`-b`).
    pub branch: bool,
    /// How untracked files are shown.
    pub untracked: UntrackedMode,
    /// How ignored files are shown.
    pub ignored: IgnoreMode,
    /// Directory to display repository-relative paths from (`status.relativePaths`).
    ///
    /// `None` keeps paths repository-relative.
    pub current_dir: Option<&'a Path>,
    /// Resolved status color palette, when color is enabled.
    pub color: Option<&'a crate::color::Palette>,
    /// Whether `core.quotePath` asks for non-ASCII bytes to be C-quoted.
    pub quote_high_bytes: bool,
}

/// Options controlling rename detection and untracked reporting for
/// [`LocalRepository::status_with_options`].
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
    /// How untracked files are reported.
    pub untracked: UntrackedMode,
    /// How ignored files are reported.
    pub ignored: IgnoreMode,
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
        self.porcelain_v1_display(nul_terminated, palette, None)
    }

    fn porcelain_v1_display(
        &self,
        nul_terminated: bool,
        palette: Option<&crate::color::Palette>,
        relative: Option<&[u8]>,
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
                    let path = display_path(relative, entry.path.as_ref());
                    quote_c_style(path.as_ref(), &mut output);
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
            } else if entry.staged.is_none() && entry.worktree == Some(StatusCode::Ignored) {
                let letter = b"!!";
                if let Some(palette) = palette {
                    crate::color::Palette::paint(&mut output, &palette.status_untracked, letter);
                } else {
                    output.extend_from_slice(letter);
                }
            } else {
                let staged = entry.staged.map_or(b' ', StatusCode::as_byte);
                let worktree = match entry.worktree {
                    Some(StatusCode::Modified)
                        if entry.submodule.is_some_and(SubmoduleState::is_dirty) =>
                    {
                        entry.submodule.map_or(b'M', SubmoduleState::short_letter)
                    }
                    Some(code) => code.as_byte(),
                    None => b' ',
                };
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
                quote_c_style(
                    display_path(relative, source.as_ref()).as_ref(),
                    &mut output,
                );
                output.extend_from_slice(b" -> ");
                quote_c_style(
                    display_path(relative, entry.path.as_ref()).as_ref(),
                    &mut output,
                );
            } else if nul_terminated {
                output.extend_from_slice(entry.path.as_ref());
            } else {
                quote_c_style(
                    display_path(relative, entry.path.as_ref()).as_ref(),
                    &mut output,
                );
            }
            output.push(terminator);
        }
        output
    }
}

/// Render a repository-relative path relative to `relative` (a CWD inside the worktree).
///
/// Git prefixes `../` for each component above the caller's directory and strips a matching
/// directory prefix otherwise. `None` and the top-level directory keep repository paths.
fn display_path<'a>(relative: Option<&[u8]>, path: &'a [u8]) -> Cow<'a, [u8]> {
    let Some(relative) = relative.filter(|relative| !relative.is_empty()) else {
        return Cow::Borrowed(path);
    };
    let mut prefix = relative.to_vec();
    prefix.push(b'/');
    if let Some(stripped) = path.strip_prefix(prefix.as_slice()) {
        return Cow::Borrowed(stripped);
    }
    let depth = relative.split(|byte| *byte == b'/').count();
    let mut out = Vec::with_capacity(depth * 3 + path.len());
    for _ in 0..depth {
        out.extend_from_slice(b"../");
    }
    out.extend_from_slice(path);
    Cow::Owned(out)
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
        let status = self.status_lines_with(options, Vec::new(), false)?;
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
                            submodule: None,
                        });
                    }
                }
            }
        }
        if options.ignored.collapses() {
            let tracked = self.index_info()?.into_keys().collect();
            collapse_ignored_entries(&mut entries, &tracked, Some(&pathspec));
        }
        sort_status_entries(&mut entries);
        Ok(RepositoryStatus { entries })
    }

    #[allow(clippy::too_many_lines)]
    fn status_lines(
        &self,
        options: StatusOptions,
        patterns: Vec<BString>,
    ) -> Result<RepositoryStatus> {
        self.status_lines_with(options, patterns, true)
    }

    #[allow(clippy::too_many_lines)]
    fn status_lines_with(
        &self,
        options: StatusOptions,
        patterns: Vec<BString>,
        collapse_ignored: bool,
    ) -> Result<RepositoryStatus> {
        if self.ref_storage() == crate::recovery::RefStorage::Reftable {
            return self.reftable_status_lines(options, patterns, collapse_ignored);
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
        if let Some(fast) = self.try_fsmonitor_status_lines(
            options,
            &patterns,
            collapse_ignored,
            &index_state,
            &tracked_paths,
            &skipped,
        )? {
            return Ok(fast);
        }
        let index_file = gix::index::File::from_state(index_state, self.inner.index_path());
        let platform = self
            .inner
            .status(gix::progress::Discard)
            .map_err(|error| Error::Gix(error.to_string()))?
            .index(index_file.into())
            .untracked_files(match options.untracked {
                UntrackedMode::No => gix::status::UntrackedFiles::None,
                // A sparse index's directory entries hide which files are tracked below them,
                // so gix would collapse a directory that still contains tracked files.
                UntrackedMode::Normal
                    if self.inner.config_snapshot().boolean("core.sparseCheckout")
                        != Some(true) =>
                {
                    gix::status::UntrackedFiles::Collapsed
                }
                UntrackedMode::Normal | UntrackedMode::All => gix::status::UntrackedFiles::Files,
            })
            .dirwalk_options(|opts| {
                opts.emit_ignored(
                    options
                        .ignored
                        .includes()
                        .then_some(gix::dir::walk::EmissionMode::Matching),
                )
            })
            // Git reports initialized submodules whose checked-out commit, index, or worktree
            // differs from the pinned gitlink (` M sub`). `AsConfigured` honours
            // `diff.ignoreSubmodules` / `submodule.<name>.ignore` the same way Git does.
            .index_worktree_submodules(gix::status::Submodule::AsConfigured { check_dirty: true });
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
                    let path = change.rela_path().to_vec();
                    if let gix::status::index_worktree::Item::DirectoryContents { entry, .. } =
                        &change
                        && matches!(entry.status, gix::dir::entry::Status::Ignored(_))
                    {
                        if options.ignored.includes() {
                            entry_for(&mut entries, path).worktree = Some(StatusCode::Ignored);
                        }
                        continue;
                    }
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
        self.finalize_status_entries(
            entries,
            &tracked_paths,
            collapse_ignored && options.ignored.collapses(),
        )
    }

    #[allow(clippy::too_many_lines)]
    fn try_fsmonitor_status_lines(
        &self,
        options: StatusOptions,
        patterns: &[BString],
        collapse_ignored: bool,
        index: &gix::index::State,
        tracked_paths: &BTreeSet<Vec<u8>>,
        skipped: &BTreeSet<Vec<u8>>,
    ) -> Result<Option<RepositoryStatus>> {
        if !patterns.is_empty()
            || options.ignored != IgnoreMode::No
            || collapse_ignored && options.ignored.collapses()
            || !skipped.is_empty()
            || self.inner.config_snapshot().boolean("git2.fsmonitor") == Some(false)
            || self.inner.config_snapshot().boolean("core.filemode") == Some(false)
        {
            return Ok(None);
        }
        for entry in index.entries() {
            if entry.stage_raw() != 0
                || entry.mode == gix::index::entry::Mode::COMMIT
                || entry
                    .flags
                    .contains(gix::index::entry::Flags::INTENT_TO_ADD)
            {
                return Ok(None);
            }
        }
        if !crate::recovery::RecoveryStore::exists(self.git_dir())? {
            return Ok(None);
        }
        let Ok(store) = crate::recovery::RecoveryStore::open(self.git_dir()) else {
            return Ok(None);
        };
        let Some(cache) = store.read_stat_cache() else {
            return Ok(None);
        };
        let (Some(src), Some(tok), Some(cached_view_id)) = (
            cache.fsmonitor_source(),
            cache.fsmonitor_token(),
            cache.view_id(),
        ) else {
            return Ok(None);
        };
        if store.current_view().ok() != Some(cached_view_id) {
            return Ok(None);
        }
        let Ok(base_view) = store.read_view(cached_view_id) else {
            return Ok(None);
        };
        let live_index_id = self
            .meta_root()?
            .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
            .as_deref()
            .map(crate::recovery::ContentId::for_bytes);
        if base_view.index != live_index_id {
            return Ok(None);
        }

        let crate::fsmonitor::FsMonitorDelta::Changed {
            source,
            changed_paths,
            ..
        } = crate::fsmonitor::query_fsmonitor_with_source(self, Some(src), Some(tok))
        else {
            return Ok(None);
        };
        if source.as_bstr() != src {
            return Ok(None);
        }

        let root = crate::paths::CheckedRoot::open(self.workdir())?;
        let has_glob = |p: &[u8]| {
            p.iter()
                .any(|b| matches!(b, b'*' | b'?' | b'[' | b':' | b'\\'))
        };
        for path in &changed_paths {
            let bytes = path.as_slice();
            if crate::fsmonitor::is_fsmonitor_metadata_path(bytes)
                || has_glob(bytes)
                || (!tracked_paths.contains(bytes) && bytes.contains(&b'/'))
            {
                return Ok(None);
            }
            match root.entry_kind(bytes) {
                Ok(Some(
                    crate::paths::PathEntryKind::Directory | crate::paths::PathEntryKind::Symlink,
                ))
                | Err(_) => return Ok(None),
                Ok(None | Some(_)) => {}
            }
        }

        let mut check_paths: BTreeSet<BString> = BTreeSet::new();
        for p in &changed_paths {
            check_paths.insert(p.clone());
        }
        for file in &base_view.files {
            if file.kind == crate::recovery::FileKind::Symlink {
                return Ok(None);
            }
            if !tracked_paths.contains(file.path.as_slice()) {
                if file.path.contains(&b'/') || has_glob(file.path.as_slice()) {
                    return Ok(None);
                }
                if options.untracked != UntrackedMode::No {
                    check_paths.insert(file.path.clone());
                }
            }
        }
        for entry in index.entries() {
            let path = entry.path(index);
            if check_paths.contains(BStr::new(path)) {
                continue;
            }
            let Some(stat_entry) = cache.get_entry(path) else {
                if has_glob(path) {
                    return Ok(None);
                }
                check_paths.insert(BString::from(path));
                continue;
            };
            if !stat_matches_index_entry(stat_entry.stat, entry, cache.written_at_sec()) {
                if has_glob(path) {
                    return Ok(None);
                }
                check_paths.insert(BString::from(path));
            }
        }

        let mut entries = BTreeMap::<Vec<u8>, StatusEntry>::new();
        if !check_paths.is_empty() {
            let dirwalk = self
                .inner
                .dirwalk_options()
                .map_err(|error| Error::Gix(error.to_string()))?
                .emit_untracked(match options.untracked {
                    UntrackedMode::Normal => gix::dir::walk::EmissionMode::CollapseDirectory,
                    UntrackedMode::No | UntrackedMode::All => {
                        gix::dir::walk::EmissionMode::Matching
                    }
                });
            let mut worktree = WorktreeEntries::default();
            let mut progress = gix::progress::Discard;
            let should_interrupt = std::sync::atomic::AtomicBool::new(false);
            let check_vec: Vec<BString> = check_paths.into_iter().collect();
            self.inner
                .index_worktree_status(
                    index,
                    check_vec,
                    &mut worktree,
                    gix::status::plumbing::index_as_worktree::traits::FastEq,
                    ReftableSubmodules {
                        workdir: self.workdir().to_owned(),
                        format: self.object_format(),
                    },
                    &mut progress,
                    &should_interrupt,
                    gix::status::index_worktree::Options {
                        sorting: None,
                        dirwalk_options: (options.untracked != UntrackedMode::No)
                            .then_some(dirwalk),
                        rewrites: None,
                        thread_limit: Some(1),
                    },
                )
                .map_err(|error| Error::Gix(error.to_string()))?;
            for (summary, path, ignored) in worktree.items {
                if ignored {
                    continue;
                }
                if options.untracked == UntrackedMode::No
                    && summary == Some(gix::status::index_worktree::iter::Summary::Added)
                    && !tracked_paths.contains(&path)
                {
                    continue;
                }
                apply_index_worktree_change(&mut entries, summary, path);
            }
        }

        let head_tree = match self.inner.head_commit() {
            Ok(commit) => Some(commit.tree_id().map_err(|e| Error::Gix(e.to_string()))?),
            Err(_) => None,
        };
        if let Some(tree) = head_tree {
            let renames = if options.find_renames {
                gix::status::tree_index::TrackRenames::Given(gix::diff::Rewrites {
                    percentage: Some(options.rename_threshold.unwrap_or(0.5)),
                    ..gix::diff::Rewrites::default()
                })
            } else {
                gix::status::tree_index::TrackRenames::Disabled
            };
            self.inner
                .tree_index_status(&tree, index, None, renames, |change, _, _| {
                    apply_tree_index_change(&mut entries, &change);
                    Ok::<_, std::convert::Infallible>(std::ops::ControlFlow::Continue(()))
                })
                .map_err(|error| Error::Gix(error.to_string()))?;
        } else {
            for entry in index.entries() {
                if entry.stage_raw() != 0 {
                    continue;
                }
                let path = entry.path(index).to_vec();
                entry_for(&mut entries, path).staged = Some(StatusCode::Added);
            }
        }

        Ok(Some(self.finalize_status_entries(
            entries,
            tracked_paths,
            false,
        )?))
    }

    fn finalize_status_entries(
        &self,
        entries: BTreeMap<Vec<u8>, StatusEntry>,
        tracked: &BTreeSet<Vec<u8>>,
        collapse_ignored: bool,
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
                        submodule: None,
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
                    submodule: None,
                }),
            }
        }
        self.apply_submodule_state(&mut entries)?;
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
        // Collapsed untracked and ignored directories must carry Git's trailing slash in
        // every format, including short porcelain where the renderer has no worktree access.
        for entry in &mut entries {
            if matches!(
                entry.worktree,
                Some(StatusCode::Untracked | StatusCode::Ignored)
            ) && !entry.path.ends_with(b"/")
                && path_is_directory(self.workdir(), entry.path.as_slice())
            {
                entry.path.push(b'/');
            }
        }
        if collapse_ignored {
            collapse_ignored_entries(&mut entries, tracked, None);
        }
        sort_status_entries(&mut entries);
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
    #[allow(clippy::too_many_lines)]
    fn reftable_status_lines(
        &self,
        options: StatusOptions,
        patterns: Vec<BString>,
        collapse_ignored: bool,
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
            .emit_untracked(match options.untracked {
                UntrackedMode::Normal => gix::dir::walk::EmissionMode::CollapseDirectory,
                UntrackedMode::No | UntrackedMode::All => gix::dir::walk::EmissionMode::Matching,
            })
            .emit_ignored(
                options
                    .ignored
                    .includes()
                    .then_some(gix::dir::walk::EmissionMode::Matching),
            );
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
                    format: self.object_format(),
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
        for (summary, path, ignored) in worktree.items {
            if ignored {
                if options.ignored.includes() {
                    entry_for(&mut entries, path).worktree = Some(StatusCode::Ignored);
                }
                continue;
            }
            if summary == Some(gix::status::index_worktree::iter::Summary::Removed)
                && skipped.contains(&path)
            {
                continue;
            }
            apply_index_worktree_change(&mut entries, summary, path);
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
        self.finalize_status_entries(
            entries,
            &tracked_paths,
            collapse_ignored && options.ignored.collapses(),
        )
    }

    /// Render a computed status in the requested Git-compatible format.
    ///
    /// # Errors
    ///
    /// Returns an error when long/v2 rendering needs Git metadata that cannot be read.
    pub fn render_status(
        &self,
        status: &RepositoryStatus,
        options: &StatusRenderOptions<'_>,
    ) -> Result<Vec<u8>> {
        match options.format {
            StatusFormat::Long => self.long_status(status, options),
            StatusFormat::Short | StatusFormat::PorcelainV1 => {
                let mut output = Vec::new();
                if options.branch {
                    let head = self.head_state()?;
                    write_short_branch_header(
                        &head,
                        &mut output,
                        if options.nul { 0 } else { b'\n' },
                    );
                }
                let relative = self.relative_directory(options.current_dir);
                output.extend_from_slice(&status.porcelain_v1_display(
                    options.nul,
                    options.color,
                    relative.as_deref(),
                ));
                Ok(output)
            }
            StatusFormat::PorcelainV2 => self.porcelain_v2(status, options),
        }
    }

    /// Return the caller's directory relative to the worktree for path display.
    fn relative_directory(&self, cwd: Option<&Path>) -> Option<Vec<u8>> {
        let cwd = cwd?.canonicalize().ok()?;
        let workdir = self.workdir().canonicalize().ok()?;
        let relative = cwd.strip_prefix(&workdir).ok()?;
        let bytes = relative.as_os_str().as_bytes();
        (!bytes.is_empty()).then(|| bytes.to_vec())
    }

    /// Read stage-0 gitlink entries for submodule status augmentation.
    fn index_gitlinks(&self) -> Result<BTreeMap<Vec<u8>, GitOid>> {
        let Some(bytes) = self
            .meta_root()?
            .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
        else {
            return Ok(BTreeMap::new());
        };
        let index = decode_index_in(&bytes, self.object_format())?;
        let mut gitlinks = BTreeMap::new();
        for entry in index.entries() {
            if entry.stage_raw() == 0 && entry.mode.bits() & 0o170_000 == 0o160_000 {
                gitlinks.insert(
                    entry.path(&index).to_vec(),
                    GitOid::from_raw(entry.id.as_slice(), self.object_format())?,
                );
            }
        }
        Ok(gitlinks)
    }

    /// Attach dirty submodule state and add the worktree modification Git reports for it.
    fn apply_submodule_state(&self, entries: &mut [StatusEntry]) -> Result<()> {
        let gitlinks = self.index_gitlinks()?;
        for (path, oid) in gitlinks {
            let Some(position) = entries
                .iter()
                .position(|entry| entry.path.as_slice() == path.as_slice())
            else {
                continue;
            };
            let Some(state) = submodule_state_at(self.workdir(), &path, oid)? else {
                continue;
            };
            let entry = &mut entries[position];
            entry.submodule = Some(state);
            if state.is_dirty()
                && entry.conflict.is_none()
                && entry.staged != Some(StatusCode::Deleted)
                && entry.worktree.is_none()
            {
                entry.worktree = Some(StatusCode::Modified);
            }
        }
        Ok(())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    mode: u32,
    oid: GitOid,
}

#[derive(Debug, Clone, Default)]
struct IndexInfo {
    stage0: Option<Identity>,
    stages: [Option<Identity>; 3],
}

#[derive(Debug, Default)]
struct StatusMetadata {
    head: BTreeMap<Vec<u8>, Identity>,
    index: BTreeMap<Vec<u8>, IndexInfo>,
    worktree_modes: BTreeMap<Vec<u8>, u32>,
    submodules: BTreeMap<Vec<u8>, SubmoduleState>,
}

impl LocalRepository {
    fn status_metadata(&self, status: &RepositoryStatus) -> Result<StatusMetadata> {
        let mut metadata = StatusMetadata {
            head: self.head_tree_map()?,
            index: self.index_info()?,
            ..StatusMetadata::default()
        };
        for entry in &status.entries {
            if let Some(mode) = worktree_mode(self.workdir(), entry.path.as_slice()) {
                metadata.worktree_modes.insert(entry.path.to_vec(), mode);
            }
            if let Some(state) = entry.submodule {
                metadata.submodules.insert(entry.path.to_vec(), state);
            }
        }
        Ok(metadata)
    }

    fn index_info(&self) -> Result<BTreeMap<Vec<u8>, IndexInfo>> {
        let Some(bytes) = self
            .meta_root()?
            .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
        else {
            return Ok(BTreeMap::new());
        };
        let index = decode_index_in(&bytes, self.object_format())?;
        let index = crate::repository::expand_index_from_git_dir(self.git_dir(), &index)?;
        let mut info = BTreeMap::<Vec<u8>, IndexInfo>::new();
        for entry in index.entries() {
            let path = entry.path(&index).to_vec();
            let identity = Identity {
                mode: entry.mode.bits(),
                oid: GitOid::from_raw(entry.id.as_slice(), self.object_format())?,
            };
            let slot = info.entry(path).or_default();
            let stage = entry.stage_raw();
            if stage == 0 {
                slot.stage0 = Some(identity);
            } else if (1..=3).contains(&stage) {
                slot.stages[(stage - 1) as usize] = Some(identity);
            }
        }
        Ok(info)
    }

    fn head_tree_map(&self) -> Result<BTreeMap<Vec<u8>, Identity>> {
        let view = self.live_ref_view()?;
        let trimmed = crate::reset::trim_newline(view.head.as_slice());
        let head_oid = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
            crate::refs::resolve_view_ref(&view, target)?.1
        } else {
            Some(GitOid::from_hex(trimmed)?)
        };
        let Some(head_oid) = head_oid else {
            return Ok(BTreeMap::new());
        };
        let objects = crate::store::ObjectStore::open(self.git_dir())?;
        let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
        let commit_oid = crate::refs::peel_to_commit(&mut reader, head_oid)?;
        let object = reader.read(commit_oid)?;
        let tree = crate::object::Commit::parse(&object.data)?.tree;
        let mut out = BTreeMap::new();
        flatten_identity_tree(&mut reader, tree, &mut Vec::new(), &mut out, 0)?;
        Ok(out)
    }

    #[allow(clippy::too_many_lines)]
    fn porcelain_v2(
        &self,
        status: &RepositoryStatus,
        options: &StatusRenderOptions<'_>,
    ) -> Result<Vec<u8>> {
        let metadata = self.status_metadata(status)?;
        let mut output = Vec::new();
        let relative = self.relative_directory(options.current_dir);
        let terminator = if options.nul { 0 } else { b'\n' };
        if options.branch {
            write_v2_branch_headers(self, &mut output, options.nul)?;
        }
        let zero = self.object_format().zero();
        let mut ordered = Vec::with_capacity(status.entries.len());
        for rank in 0..=2 {
            ordered.extend(status.entries.iter().filter(|entry| {
                let entry_rank = if entry.staged.is_none()
                    && entry.worktree == Some(StatusCode::Untracked)
                {
                    1
                } else if entry.staged.is_none() && entry.worktree == Some(StatusCode::Ignored) {
                    2
                } else {
                    0
                };
                entry_rank == rank
            }));
        }
        for entry in ordered {
            if entry.staged.is_none() && entry.worktree == Some(StatusCode::Ignored) {
                if !options.ignored.includes() {
                    continue;
                }
                output.extend_from_slice(b"! ");
                write_v2_path(
                    self.workdir(),
                    entry.path.as_slice(),
                    &mut output,
                    options.nul,
                    options.quote_high_bytes,
                    true,
                    relative.as_deref(),
                );
                output.push(terminator);
                continue;
            }
            if entry.staged.is_none() && entry.worktree == Some(StatusCode::Untracked) {
                if options.untracked == UntrackedMode::No {
                    continue;
                }
                output.extend_from_slice(b"? ");
                write_v2_path(
                    self.workdir(),
                    entry.path.as_slice(),
                    &mut output,
                    options.nul,
                    options.quote_high_bytes,
                    true,
                    relative.as_deref(),
                );
                output.push(terminator);
                continue;
            }
            let index_info = metadata.index.get(entry.path.as_slice());
            let head = metadata.head.get(entry.path.as_slice()).copied();
            let index = index_info.and_then(|info| info.stage0);
            let worktree_mode = metadata
                .worktree_modes
                .get(entry.path.as_slice())
                .copied()
                .unwrap_or(0);
            let sub = submodule_field(
                head.map_or(0, |identity| identity.mode),
                index.map_or(0, |identity| identity.mode),
                metadata.submodules.get(entry.path.as_slice()).copied(),
            );
            if let Some(conflict) = entry.conflict {
                output.extend_from_slice(b"u ");
                output.extend_from_slice(conflict.as_bytes());
                output.push(b' ');
                output.extend_from_slice(sub.as_bytes());
                output.push(b' ');
                let stages = index_info.map_or([None; 3], |info| info.stages);
                for stage in &stages {
                    let (mode, _) =
                        stage.map_or((0, zero), |identity| (identity.mode, identity.oid));
                    write_mode(&mut output, mode);
                    output.push(b' ');
                }
                write_mode(&mut output, worktree_mode);
                output.push(b' ');
                for stage in &stages {
                    let (_, oid) =
                        stage.map_or((0, zero), |identity| (identity.mode, identity.oid));
                    write_oid(&mut output, oid, zero);
                    output.push(b' ');
                }
                write_v2_path(
                    self.workdir(),
                    entry.path.as_slice(),
                    &mut output,
                    options.nul,
                    options.quote_high_bytes,
                    false,
                    relative.as_deref(),
                );
                output.push(terminator);
                continue;
            }
            let staged = entry.staged.map_or(b'.', StatusCode::as_byte);
            let worktree = entry.worktree.map_or(b'.', StatusCode::as_byte);
            if entry.staged == Some(StatusCode::Deleted)
                && entry.worktree == Some(StatusCode::Untracked)
            {
                output.extend_from_slice(b"1 D. ");
                output.extend_from_slice(sub.as_bytes());
                output.push(b' ');
                write_mode(&mut output, head.map_or(0, |identity| identity.mode));
                output.push(b' ');
                write_mode(&mut output, 0);
                output.push(b' ');
                write_mode(&mut output, 0);
                output.push(b' ');
                write_oid(
                    &mut output,
                    head.map_or(zero, |identity| identity.oid),
                    zero,
                );
                output.push(b' ');
                write_oid(&mut output, zero, zero);
                output.push(b' ');
                write_v2_path(
                    self.workdir(),
                    entry.path.as_slice(),
                    &mut output,
                    options.nul,
                    options.quote_high_bytes,
                    false,
                    relative.as_deref(),
                );
                output.push(terminator);
                output.extend_from_slice(b"? ");
                write_v2_path(
                    self.workdir(),
                    entry.path.as_slice(),
                    &mut output,
                    options.nul,
                    options.quote_high_bytes,
                    true,
                    relative.as_deref(),
                );
                output.push(terminator);
                continue;
            }
            if let Some(source) = &entry.source_path {
                let source_identity = metadata.head.get(source.as_slice()).copied();
                output.extend_from_slice(b"2 ");
                output.push(staged);
                output.push(worktree);
                output.push(b' ');
                output.extend_from_slice(sub.as_bytes());
                output.push(b' ');
                write_mode(
                    &mut output,
                    source_identity.map_or(0, |identity| identity.mode),
                );
                output.push(b' ');
                write_mode(&mut output, index.map_or(0, |identity| identity.mode));
                output.push(b' ');
                write_mode(&mut output, worktree_mode);
                output.push(b' ');
                let head_oid = source_identity.map_or(zero, |identity| identity.oid);
                let index_oid = index.map_or(zero, |identity| identity.oid);
                write_oid(&mut output, head_oid, zero);
                output.push(b' ');
                write_oid(&mut output, index_oid, zero);
                output.push(b' ');
                let letter = if staged == b'C' { b'C' } else { b'R' };
                output.push(letter);
                let score = self.rename_score(head_oid, index_oid, zero)?;
                output.extend_from_slice(score.to_string().as_bytes());
                output.push(b' ');
                if options.nul {
                    output.extend_from_slice(entry.path.as_ref());
                    output.push(0);
                    output.extend_from_slice(source.as_ref());
                    output.push(0);
                    continue;
                }
                quote_path_long(
                    display_path(relative.as_deref(), entry.path.as_slice()).as_ref(),
                    &mut output,
                    options.quote_high_bytes,
                );
                output.push(b'\t');
                quote_path_long(
                    display_path(relative.as_deref(), source.as_slice()).as_ref(),
                    &mut output,
                    options.quote_high_bytes,
                );
                output.push(terminator);
                continue;
            }
            output.extend_from_slice(b"1 ");
            output.push(staged);
            output.push(worktree);
            output.push(b' ');
            output.extend_from_slice(sub.as_bytes());
            output.push(b' ');
            write_mode(&mut output, head.map_or(0, |identity| identity.mode));
            output.push(b' ');
            write_mode(&mut output, index.map_or(0, |identity| identity.mode));
            output.push(b' ');
            write_mode(&mut output, worktree_mode);
            output.push(b' ');
            write_oid(
                &mut output,
                head.map_or(zero, |identity| identity.oid),
                zero,
            );
            output.push(b' ');
            write_oid(
                &mut output,
                index.map_or(zero, |identity| identity.oid),
                zero,
            );
            output.push(b' ');
            write_v2_path(
                self.workdir(),
                entry.path.as_slice(),
                &mut output,
                options.nul,
                options.quote_high_bytes,
                false,
                relative.as_deref(),
            );
            output.push(terminator);
        }
        Ok(output)
    }

    fn rename_score(&self, old: GitOid, new: GitOid, zero: GitOid) -> Result<u32> {
        if old == new {
            return Ok(100);
        }
        if old == zero || new == zero {
            return Ok(0);
        }
        let objects = crate::store::ObjectStore::open(self.git_dir())?;
        let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
        let old = reader.read(old)?.data;
        let new = reader.read(new)?.data;
        Ok(git_similarity_score(&old, &new) * 100 / 60_000)
    }

    #[allow(clippy::too_many_lines)]
    fn long_status(
        &self,
        status: &RepositoryStatus,
        options: &StatusRenderOptions<'_>,
    ) -> Result<Vec<u8>> {
        let head = self.head_state()?;
        let state = in_progress_state(self.git_dir());
        let hints = self
            .inner
            .config_snapshot()
            .boolean("advice.statusHints")
            .unwrap_or(true);
        let mut out = Vec::new();
        let relative = self.relative_directory(options.current_dir);
        let header = options
            .color
            .map_or(&[][..], |palette| palette.status_header.as_slice());
        if !header.is_empty() {
            write_colored(&mut out, header, b"");
        }
        let branch_color = options.color.map_or(&[][..], |palette| {
            if palette.status_branch.is_empty() {
                palette.status_header.as_slice()
            } else {
                palette.status_branch.as_slice()
            }
        });
        let mut wrote_header = false;

        if let Some(rebase) = &state.rebase {
            let onto = rebase
                .onto
                .clone()
                .unwrap_or_else(|| BString::from(head.short_oid()));
            let prefix = if rebase.interactive {
                "interactive rebase in progress; onto "
            } else {
                "rebase in progress; onto "
            };
            let mut line = Vec::from(prefix.as_bytes());
            line.extend_from_slice(onto.as_slice());
            write_colored_line(&mut out, header, &line);
            wrote_header = true;
        } else if let Some(name) = &head.branch {
            write_colored(&mut out, header, b"On branch ");
            write_colored(&mut out, branch_color, name);
            out.push(b'\n');
            wrote_header = true;
        } else if let Some(oid) = head.oid {
            if let Some(detached) = &head.detached {
                let label = if detached.at {
                    b"HEAD detached at ".as_slice()
                } else {
                    b"HEAD detached from "
                };
                let detached_color = options
                    .color
                    .map_or(&[][..], |palette| palette.status_nobranch.as_slice());
                write_colored(&mut out, detached_color, label);
                write_colored(&mut out, branch_color, detached.display.as_slice());
                out.push(b'\n');
            } else {
                write_colored(&mut out, header, b"HEAD detached at ");
                let short = oid.to_hex();
                write_colored(&mut out, branch_color, &short.as_bytes()[..7]);
                out.push(b'\n');
            }
            wrote_header = true;
        }
        if let Some(name) = &head.upstream
            && let Some(tracking) = &head.tracking
            && state.rebase.is_none()
        {
            write_tracking_info(&mut out, header, name, tracking, hints);
        }
        if head.unborn && head.branch.is_some() {
            if !wrote_header {
                out.push(b'\n');
            }
            write_colored_line(&mut out, header, b"");
            write_colored_line(&mut out, header, b"No commits yet");
            write_colored_line(&mut out, header, b"");
        }
        if state.merge
            || state.rebase.is_some()
            || state.am
            || state.cherry_pick.is_some()
            || state.revert.is_some()
            || state.bisect.is_some()
        {
            write_state_paragraph(&mut out, header, &state, status, hints);
        }
        if let Some(paragraph) = self.sparse_checkout_paragraph(status)? {
            write_colored_line(&mut out, header, paragraph.as_bytes());
            write_colored_line(&mut out, header, b"");
        }

        let mut worktree_changes = false;
        let mut has_unmerged = false;
        let mut worktree_deleted = false;
        let mut dirty_submodules = false;
        let mut staged_changes = false;
        let mut unmerged = BTreeMap::new();
        for entry in &status.entries {
            if entry.conflict.is_some() {
                unmerged.insert(entry.path.clone(), entry.conflict);
                has_unmerged = true;
                continue;
            }
            if entry.staged.is_some() {
                staged_changes = true;
            }
            if let Some(code) = entry.worktree
                && code != StatusCode::Untracked
                && code != StatusCode::Ignored
            {
                worktree_changes = true;
                if code == StatusCode::Deleted {
                    worktree_deleted = true;
                }
                if entry
                    .submodule
                    .is_some_and(|state| state.modified || state.untracked)
                {
                    dirty_submodules = true;
                }
            }
        }

        if !unmerged.is_empty() {
            write_colored_line(&mut out, header, b"Unmerged paths:");
            if hints {
                if state.revert.is_some() || state.rebase.is_some() {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git restore --staged <file>...\" to unstage)",
                    );
                }
                let mut both_deleted = false;
                let mut del_mod = false;
                for entry in &status.entries {
                    match entry.conflict {
                        Some(ConflictCode::BothDeleted) => both_deleted = true,
                        Some(ConflictCode::DeletedByThem | ConflictCode::DeletedByUs) => {
                            del_mod = true;
                        }
                        _ => {}
                    }
                }
                if !both_deleted && !del_mod {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git add <file>...\" to mark resolution)",
                    );
                } else if both_deleted && !del_mod {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git rm <file>...\" to mark resolution)",
                    );
                } else {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git add/rm <file>...\" as appropriate to mark resolution)",
                    );
                }
            }
            for entry in &status.entries {
                let Some(conflict) = entry.conflict else {
                    continue;
                };
                let label = unmerged_label(conflict);
                write_entry_prefix(&mut out, header);
                let color = options
                    .color
                    .map_or(&[][..], |palette| palette.status_unmerged.as_slice());
                let mut body = Vec::from(label.as_bytes());
                pad_label(&mut body, label.len(), 17);
                quote_path_long(
                    display_path(relative.as_deref(), entry.path.as_slice()).as_ref(),
                    &mut body,
                    options.quote_high_bytes,
                );
                write_colored(&mut out, color, &body);
                out.push(b'\n');
            }
            write_colored_line(&mut out, header, b"");
        }

        if staged_changes {
            write_colored_line(&mut out, header, b"Changes to be committed:");
            if hints
                && !state.merge
                && state.rebase.is_none()
                && !state.am
                && state.cherry_pick.is_none()
                && state.revert.is_none()
            {
                if head.unborn {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git rm --cached <file>...\" to unstage)",
                    );
                } else {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git restore --staged <file>...\" to unstage)",
                    );
                }
            }
            for entry in &status.entries {
                let Some(code) = entry.staged else {
                    continue;
                };
                if code == StatusCode::Unmerged {
                    continue;
                }
                let color = options
                    .color
                    .map_or(&[][..], |palette| palette.status_added.as_slice());
                let mut body = Vec::new();
                append_change_label(
                    &mut body,
                    code,
                    entry.source_path.as_ref().map(|source| source.as_slice()),
                    entry.path.as_slice(),
                    options.quote_high_bytes,
                    relative.as_deref(),
                );
                write_entry_prefix(&mut out, header);
                write_colored(&mut out, color, &body);
                out.push(b'\n');
            }
            write_colored_line(&mut out, header, b"");
        }

        if worktree_changes {
            write_colored_line(&mut out, header, b"Changes not staged for commit:");
            if hints {
                if worktree_deleted {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git add/rm <file>...\" to update what will be committed)",
                    );
                } else {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (use \"git add <file>...\" to update what will be committed)",
                    );
                }
                write_colored_line(
                    &mut out,
                    header,
                    b"  (use \"git restore <file>...\" to discard changes in working directory)",
                );
                if dirty_submodules {
                    write_colored_line(
                        &mut out,
                        header,
                        b"  (commit or discard the untracked or modified content in submodules)",
                    );
                }
            }
            for entry in &status.entries {
                let Some(code) = entry.worktree else {
                    continue;
                };
                if matches!(
                    code,
                    StatusCode::Untracked | StatusCode::Ignored | StatusCode::Unmerged
                ) {
                    continue;
                }
                let color = options
                    .color
                    .map_or(&[][..], |palette| palette.status_changed.as_slice());
                let mut body = Vec::new();
                append_worktree_label(
                    &mut body,
                    code,
                    entry.path.as_slice(),
                    options.quote_high_bytes,
                    relative.as_deref(),
                );
                if let Some(submodule) = entry.submodule
                    && submodule.is_dirty()
                {
                    body.extend_from_slice(b" (");
                    let mut parts = Vec::new();
                    if submodule.commit_changed {
                        parts.push("new commits");
                    }
                    if submodule.modified {
                        parts.push("modified content");
                    }
                    if submodule.untracked {
                        parts.push("untracked content");
                    }
                    body.extend_from_slice(parts.join(", ").as_bytes());
                    body.push(b')');
                }
                write_entry_prefix(&mut out, header);
                write_colored(&mut out, color, &body);
                out.push(b'\n');
            }
            write_colored_line(&mut out, header, b"");
        }

        let mut untracked = Vec::new();
        let mut ignored = Vec::new();
        let untracked_present = status
            .entries
            .iter()
            .any(|entry| entry.staged.is_none() && entry.worktree == Some(StatusCode::Untracked));
        for entry in &status.entries {
            match entry.worktree {
                Some(StatusCode::Untracked) => {
                    if options.untracked != UntrackedMode::No {
                        untracked.push(entry.path.to_vec());
                    }
                }
                Some(StatusCode::Ignored)
                    if options.ignored.includes() && options.untracked != UntrackedMode::No =>
                {
                    ignored.push(entry.path.to_vec());
                }
                _ => {}
            }
        }
        if !untracked.is_empty() {
            write_colored_line(&mut out, header, b"Untracked files:");
            if hints {
                write_colored_line(
                    &mut out,
                    header,
                    b"  (use \"git add <file>...\" to include in what will be committed)",
                );
            }
            let color = options
                .color
                .map_or(&[][..], |palette| palette.status_untracked.as_slice());
            for path in &untracked {
                write_entry_prefix(&mut out, header);
                let mut body = Vec::new();
                write_path_with_dir_slash(
                    self.workdir(),
                    path,
                    &mut body,
                    options.quote_high_bytes,
                    relative.as_deref(),
                );
                write_colored(&mut out, color, &body);
                out.push(b'\n');
            }
            write_colored_line(&mut out, &[], b"");
        }
        if !ignored.is_empty() {
            write_colored_line(&mut out, header, b"Ignored files:");
            if hints {
                write_colored_line(
                    &mut out,
                    header,
                    b"  (use \"git add -f <file>...\" to include in what will be committed)",
                );
            }
            let color = options
                .color
                .map_or(&[][..], |palette| palette.status_untracked.as_slice());
            for path in &ignored {
                write_entry_prefix(&mut out, header);
                let mut body = Vec::new();
                write_path_with_dir_slash(
                    self.workdir(),
                    path,
                    &mut body,
                    options.quote_high_bytes,
                    relative.as_deref(),
                );
                write_colored(&mut out, color, &body);
                out.push(b'\n');
            }
            write_colored_line(&mut out, &[], b"");
        }

        if !staged_changes {
            if worktree_changes || has_unmerged {
                if hints {
                    out.extend_from_slice(
                        b"no changes added to commit (use \"git add\" and/or \"git commit -a\")\n",
                    );
                } else {
                    out.extend_from_slice(b"no changes added to commit\n");
                }
            } else if options.untracked == UntrackedMode::No && untracked_present {
                if hints {
                    out.extend_from_slice(b"nothing to commit (use -u to show untracked files)\n");
                } else {
                    out.extend_from_slice(b"nothing to commit\n");
                }
            } else if !untracked.is_empty() {
                if hints {
                    out.extend_from_slice(
                        b"nothing added to commit but untracked files present (use \"git add\" to track)\n",
                    );
                } else {
                    out.extend_from_slice(b"nothing added to commit but untracked files present\n");
                }
            } else {
                out.extend_from_slice(b"nothing to commit, working tree clean\n");
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default)]
struct Tracking {
    ahead: u64,
    behind: u64,
    gone: bool,
}

#[derive(Debug)]
struct DetachedHead {
    at: bool,
    display: BString,
}

#[derive(Debug, Default)]
struct HeadState {
    branch: Option<BString>,
    oid: Option<GitOid>,
    unborn: bool,
    detached: Option<DetachedHead>,
    upstream: Option<BString>,
    tracking: Option<Tracking>,
}

impl HeadState {
    fn short_oid(&self) -> String {
        self.oid.map_or_else(String::new, |oid| {
            let hex = oid.to_hex();
            hex[..7.min(hex.len())].to_owned()
        })
    }
}

impl LocalRepository {
    fn sparse_checkout_paragraph(&self, status: &RepositoryStatus) -> Result<Option<String>> {
        if self.inner.config_snapshot().boolean("core.sparseCheckout") != Some(true) {
            return Ok(None);
        }
        let Some(bytes) = self
            .meta_root()?
            .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
        else {
            return Ok(None);
        };
        let index = decode_index_in(&bytes, self.object_format())?;
        let sparse_index = index
            .entries()
            .iter()
            .any(|entry| entry.path(&index).ends_with(b"/"));
        if sparse_index {
            // Working-tree content outside the cone makes Git expand a sparse index before
            // reporting, after which it prints the present-file percentage instead.
            let expanded = crate::repository::expand_index_from_git_dir(self.git_dir(), &index)?;
            let outside = crate::sparse::SparsePatterns::load(self.git_dir(), self.ignore_case())?
                .is_some_and(|patterns| {
                    status
                        .entries
                        .iter()
                        .any(|entry| patterns.is_outside_path(entry.path.as_bstr()))
                });
            if !outside {
                return Ok(Some("You are in a sparse checkout.".to_owned()));
            }
            return Ok(sparse_percentage(&expanded));
        }
        Ok(sparse_percentage(&index))
    }

    fn head_state(&self) -> Result<HeadState> {
        let view = self.live_ref_view()?;
        let head = crate::reset::trim_newline(view.head.as_slice());
        let mut state = HeadState::default();
        let (name, oid) = if let Some(target) = head.strip_prefix(b"ref: ") {
            let resolved = crate::refs::resolve_view_ref(&view, target)?.1;
            let name = target.strip_prefix(b"refs/heads/").map(BString::from);
            (name, resolved)
        } else {
            (None, Some(GitOid::from_hex(head)?))
        };
        state.branch.clone_from(&name);
        state.oid = oid;
        state.unborn = oid.is_none();
        if state.branch.is_none()
            && let Some(oid) = oid
        {
            state.detached = Some(detached_head(self, &view, oid));
        }
        if let Some(branch) = &state.branch
            && let Some((upstream, tracking)) = branch_upstream(self, &view, branch)
        {
            state.upstream = Some(upstream);
            state.tracking = tracking;
        }
        Ok(state)
    }
}

fn detached_head(
    repo: &LocalRepository,
    view: &crate::recovery::View,
    oid: GitOid,
) -> DetachedHead {
    let mut display = None;
    let mut at = true;
    if let Some(reflog) = repo.logical_metadata(b"logs/HEAD").ok().flatten() {
        for line in reflog.rsplit(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Some(tab) = line.iter().position(|byte| *byte == b'\t') else {
                continue;
            };
            let message = &line[tab + 1..];
            let Some(rest) = message.strip_prefix(b"checkout: moving from ") else {
                continue;
            };
            let Some(split) = rest.windows(4).position(|window| window == b" to ") else {
                continue;
            };
            let to = rest[split + 4..]
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            let new_oid = line
                .split(|byte| *byte == b' ')
                .nth(1)
                .and_then(|bytes| GitOid::from_hex(bytes).ok());
            let target = resolve_short_ref(view, to);
            at = new_oid.is_none_or(|new_oid| new_oid == oid);
            display = Some(match (target, new_oid) {
                (Some(target), Some(new_oid)) if target == new_oid => {
                    if GitOid::from_hex(to).is_ok() {
                        let hex = new_oid.to_hex();
                        BString::from(&hex[..7.min(hex.len())])
                    } else {
                        BString::from(to)
                    }
                }
                (_, Some(new_oid)) => {
                    let hex = new_oid.to_hex();
                    BString::from(&hex[..7.min(hex.len())])
                }
                _ => {
                    let hex = oid.to_hex();
                    BString::from(&hex[..7.min(hex.len())])
                }
            });
            break;
        }
    }
    if display.is_none()
        && let Some((name, target)) = refs_pointing_at(view, oid)
        && target == oid
    {
        display = Some(name);
    }
    let display = display.unwrap_or_else(|| {
        let hex = oid.to_hex();
        BString::from(&hex[..7.min(hex.len())])
    });
    DetachedHead { at, display }
}

fn resolve_short_ref(view: &crate::recovery::View, name: &[u8]) -> Option<GitOid> {
    if name == b"HEAD" {
        return None;
    }
    for prefix in [b"refs/heads/".as_slice(), b"refs/tags/", b"refs/remotes/"] {
        let full = [prefix, name].concat();
        if let Some(value) = view.refs.iter().find(|(key, _)| key.as_slice() == full) {
            let bytes = crate::reset::trim_newline(value.1.as_slice());
            if let Some(target) = bytes.strip_prefix(b"ref: ") {
                if let Some((_, value)) = view.refs.iter().find(|(key, _)| key.as_slice() == target)
                    && let Ok(oid) = GitOid::from_hex(crate::reset::trim_newline(value.as_slice()))
                {
                    return Some(oid);
                }
            } else if let Ok(oid) = GitOid::from_hex(bytes) {
                return Some(oid);
            }
        }
    }
    GitOid::from_hex(name).ok()
}

fn refs_pointing_at(view: &crate::recovery::View, oid: GitOid) -> Option<(BString, GitOid)> {
    for (name, value) in &view.refs {
        let trimmed = crate::reset::trim_newline(value.as_slice());
        let target = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
            view.refs
                .iter()
                .find(|(key, _)| key.as_slice() == target)
                .and_then(|(_, value)| {
                    GitOid::from_hex(crate::reset::trim_newline(value.as_slice())).ok()
                })
        } else {
            GitOid::from_hex(trimmed).ok()
        };
        if target == Some(oid) {
            let short = name
                .strip_prefix(b"refs/tags/")
                .or_else(|| name.strip_prefix(b"refs/remotes/"))
                .or_else(|| name.strip_prefix(b"refs/heads/"));
            if let Some(short) = short {
                return Some((BString::from(short), oid));
            }
        }
    }
    None
}

fn branch_upstream(
    repo: &LocalRepository,
    view: &crate::recovery::View,
    branch: &[u8],
) -> Option<(BString, Option<Tracking>)> {
    let branch = std::str::from_utf8(branch).ok()?;
    let config = repo.inner.config_snapshot();
    let remote_key = format!("branch.{branch}.remote");
    let remote = config.string(&remote_key)?;
    let merge_key = format!("branch.{branch}.merge");
    let merge = config.string(&merge_key)?;
    let merge = merge.to_string();
    let branch_name = merge.strip_prefix("refs/heads/")?;
    let remote = remote.to_string();
    let (display, reference) = if remote == "." {
        (BString::from(branch_name), BString::from(merge.clone()))
    } else {
        (
            BString::from(format!("{remote}/{branch_name}")),
            BString::from(format!("refs/remotes/{remote}/{branch_name}")),
        )
    };
    let upstream_oid = view
        .refs
        .iter()
        .find(|(name, _)| name.as_slice() == reference.as_slice())
        .and_then(|(_, value)| GitOid::from_hex(crate::reset::trim_newline(value.as_slice())).ok());
    let Some(upstream_oid) = upstream_oid else {
        return Some((
            display,
            Some(Tracking {
                gone: true,
                ..Tracking::default()
            }),
        ));
    };
    let tracking = repo
        .ahead_behind(upstream_oid)
        .ok()
        .map(|(ahead, behind)| Tracking {
            ahead,
            behind,
            gone: false,
        });
    Some((display, tracking))
}

impl LocalRepository {
    fn ahead_behind(&self, upstream: GitOid) -> Result<(u64, u64)> {
        let view = self.live_ref_view()?;
        let head = crate::reset::trim_newline(view.head.as_slice());
        let head = if let Some(target) = head.strip_prefix(b"ref: ") {
            crate::refs::resolve_view_ref(&view, target)?.1
        } else {
            Some(GitOid::from_hex(head)?)
        };
        let Some(head) = head else {
            return Ok((0, 0));
        };
        let head_set = self.ancestors(head)?;
        let upstream_set = self.ancestors(upstream)?;
        let ahead = head_set.difference(&upstream_set).count();
        let behind = upstream_set.difference(&head_set).count();
        Ok((
            u64::try_from(ahead).unwrap_or(u64::MAX),
            u64::try_from(behind).unwrap_or(u64::MAX),
        ))
    }

    fn ancestors(&self, start: GitOid) -> Result<BTreeSet<GitOid>> {
        let shallow = self.shallow_set()?;
        let objects = crate::store::ObjectStore::open(self.git_dir())?;
        let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
        let mut seen = BTreeSet::new();
        let mut stack = vec![start];
        while let Some(oid) = stack.pop() {
            if !seen.insert(oid) {
                continue;
            }
            let Ok(object) = reader.read(oid) else {
                continue;
            };
            if let Ok(commit) = crate::object::Commit::parse(&object.data) {
                stack.extend(
                    crate::shallow::effective_parents(oid, &commit, &shallow)
                        .iter()
                        .copied(),
                );
            }
        }
        Ok(seen)
    }
}

fn write_tracking_info(
    out: &mut Vec<u8>,
    header: &[u8],
    upstream: &[u8],
    tracking: &Tracking,
    hints: bool,
) {
    let up = String::from_utf8_lossy(upstream);
    if tracking.gone {
        write_colored_line(
            out,
            header,
            format!("Your branch is based on '{up}', but the upstream is gone.").as_bytes(),
        );
        if hints {
            write_colored_line(
                out,
                header,
                b"  (use \"git branch --unset-upstream\" to fixup)",
            );
        }
    } else if tracking.ahead == 0 && tracking.behind == 0 {
        write_colored_line(
            out,
            header,
            format!("Your branch is up to date with '{up}'.").as_bytes(),
        );
    } else if tracking.behind == 0 {
        write_colored_line(
            out,
            header,
            format!(
                "Your branch is ahead of '{up}' by {} {}.",
                tracking.ahead,
                plural(tracking.ahead, "commit", "commits")
            )
            .as_bytes(),
        );
        if hints {
            write_colored_line(
                out,
                header,
                b"  (use \"git push\" to publish your local commits)",
            );
        }
    } else if tracking.ahead == 0 {
        write_colored_line(
            out,
            header,
            format!(
                "Your branch is behind '{up}' by {} {}, and can be fast-forwarded.",
                tracking.behind,
                plural(tracking.behind, "commit", "commits")
            )
            .as_bytes(),
        );
        if hints {
            write_colored_line(
                out,
                header,
                b"  (use \"git pull\" to update your local branch)",
            );
        }
    } else {
        write_colored_line(
            out,
            header,
            format!("Your branch and '{up}' have diverged,").as_bytes(),
        );
        write_colored_line(
            out,
            header,
            format!(
                "and have {} and {} different commits each, respectively.",
                tracking.ahead, tracking.behind
            )
            .as_bytes(),
        );
        if hints {
            write_colored_line(
                out,
                header,
                b"  (use \"git pull\" if you want to integrate the remote branch with yours)",
            );
        }
    }
    out.push(b'\n');
}

const fn plural(value: u64, one: &'static str, many: &'static str) -> &'static str {
    if value == 1 { one } else { many }
}

fn write_short_branch_header(head: &HeadState, out: &mut Vec<u8>, terminator: u8) {
    out.extend_from_slice(b"## ");
    if let Some(name) = &head.branch {
        if head.unborn {
            out.extend_from_slice(b"No commits yet on ");
        } else {
            out.extend_from_slice(name);
            if let (Some(upstream), Some(tracking)) = (&head.upstream, &head.tracking) {
                out.extend_from_slice(b"...");
                out.extend_from_slice(upstream);
                if tracking.gone {
                    out.extend_from_slice(b" [gone]");
                } else if tracking.ahead != 0 || tracking.behind != 0 {
                    out.extend_from_slice(b" [");
                    if tracking.ahead != 0 {
                        out.extend_from_slice(format!("ahead {}", tracking.ahead).as_bytes());
                        if tracking.behind != 0 {
                            out.extend_from_slice(b", ");
                        }
                    }
                    if tracking.behind != 0 {
                        out.extend_from_slice(format!("behind {}", tracking.behind).as_bytes());
                    }
                    out.push(b']');
                }
            }
        }
    } else if let Some(detached) = &head.detached {
        out.extend_from_slice(b"HEAD (no branch)");
        let _ = detached;
    } else {
        out.extend_from_slice(b"No commits yet");
    }
    out.push(terminator);
}

fn write_v2_branch_headers(repo: &LocalRepository, out: &mut Vec<u8>, nul: bool) -> Result<()> {
    let head = repo.head_state()?;
    let terminator = if nul { 0 } else { b'\n' };
    out.extend_from_slice(b"# branch.oid ");
    match head.oid {
        Some(oid) => out.extend_from_slice(oid.to_hex().as_bytes()),
        None => out.extend_from_slice(b"(initial)"),
    }
    out.push(terminator);
    out.extend_from_slice(b"# branch.head ");
    match &head.branch {
        Some(name) => out.extend_from_slice(name),
        None => out.extend_from_slice(b"(detached)"),
    }
    out.push(terminator);
    if let Some(upstream) = &head.upstream {
        out.extend_from_slice(b"# branch.upstream ");
        out.extend_from_slice(upstream);
        out.push(terminator);
        if let Some(tracking) = &head.tracking
            && !tracking.gone
        {
            out.extend_from_slice(
                format!("# branch.ab +{} -{}", tracking.ahead, tracking.behind).as_bytes(),
            );
            out.push(terminator);
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
#[allow(clippy::option_option)]
struct InProgressState {
    merge: bool,
    am: bool,
    am_empty_patch: bool,
    rebase: Option<RebaseState>,
    cherry_pick: Option<Option<GitOid>>,
    revert: Option<Option<GitOid>>,
    bisect: Option<BString>,
}

#[derive(Debug)]
struct RebaseState {
    interactive: bool,
    branch: Option<BString>,
    onto: Option<BString>,
    done: Vec<BString>,
    todo: Vec<BString>,
}

fn in_progress_state(git_dir: &Path) -> InProgressState {
    let mut state = InProgressState::default();
    let rebase_apply = git_dir.join("rebase-apply");
    let rebase_merge = git_dir.join("rebase-merge");
    if rebase_apply.exists() {
        if rebase_apply.join("applying").exists() {
            state.am = true;
            state.am_empty_patch =
                std::fs::read(rebase_apply.join("patch")).is_ok_and(|bytes| bytes.is_empty());
        } else {
            state.rebase = Some(read_rebase_state(&rebase_apply, false));
        }
    } else if rebase_merge.exists() {
        state.rebase = Some(read_rebase_state(&rebase_merge, true));
    }
    if git_dir.join("MERGE_HEAD").exists() {
        state.merge = true;
    }
    if git_dir.join("CHERRY_PICK_HEAD").exists() {
        state.cherry_pick = Some(read_oid_file(&git_dir.join("CHERRY_PICK_HEAD")).ok());
    }
    if git_dir.join("REVERT_HEAD").exists() {
        state.revert = Some(read_oid_file(&git_dir.join("REVERT_HEAD")).ok());
    }
    let sequencer = git_dir.join("sequencer").join("todo");
    if let Ok(todo) = std::fs::read(&sequencer) {
        let first = todo
            .split(|byte| *byte == b' ' || *byte == b'\n' || *byte == b'\t')
            .find(|word| !word.is_empty());
        if first == Some(b"revert".as_slice()) {
            if state.revert.is_none() {
                state.revert = Some(None);
            }
        } else if state.cherry_pick.is_none() {
            state.cherry_pick = Some(None);
        }
    }
    if git_dir.join("BISECT_LOG").exists() {
        state.bisect = Some(BString::from(
            std::fs::read(git_dir.join("BISECT_START"))
                .ok()
                .map(|bytes| trim_newline_bytes(&bytes))
                .unwrap_or_default(),
        ));
    }
    state
}

fn read_rebase_state(directory: &Path, interactive: bool) -> RebaseState {
    RebaseState {
        interactive: interactive && directory.join("interactive").exists(),
        branch: read_branch_file(&directory.join("head-name")),
        onto: read_branch_file(&directory.join("onto")),
        done: read_todo(&directory.join("done")),
        todo: read_todo(&directory.join("git-rebase-todo")),
    }
}

fn read_branch_file(path: &Path) -> Option<BString> {
    let bytes = std::fs::read(path).ok()?;
    let trimmed = trim_newline_bytes(&bytes);
    if trimmed.is_empty() {
        return None;
    }
    if let Some(name) = trimmed.strip_prefix(b"refs/heads/") {
        return Some(BString::from(name));
    }
    if trimmed.starts_with(b"refs/") {
        return Some(BString::from(trimmed));
    }
    if let Ok(oid) = GitOid::from_hex(&trimmed) {
        let hex = oid.to_hex();
        return Some(BString::from(&hex[..7.min(hex.len())]));
    }
    if trimmed == b"detached HEAD" {
        return None;
    }
    Some(BString::from(trimmed))
}

fn read_todo(path: &Path) -> Vec<BString> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let line = trim_ascii_bytes(line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut line = line.to_vec();
        if !line.starts_with(b"exec ")
            && !line.starts_with(b"x ")
            && !line.starts_with(b"label ")
            && !line.starts_with(b"l ")
        {
            let mut parts = line.splitn(3, |byte| *byte == b' ');
            let command = parts.next().unwrap_or_default().to_vec();
            let oid = parts.next().unwrap_or_default();
            let rest = parts.next().unwrap_or_default().to_vec();
            if let Ok(oid) = GitOid::from_hex(trim_ascii_bytes(oid)) {
                let hex = oid.to_hex();
                line = command;
                line.push(b' ');
                line.extend_from_slice(&hex.as_bytes()[..7.min(hex.len())]);
                line.push(b' ');
                line.extend_from_slice(&rest);
            }
        }
        lines.push(BString::from(line));
    }
    lines
}

fn read_oid_file(path: &Path) -> std::io::Result<GitOid> {
    let bytes = std::fs::read(path)?;
    GitOid::from_hex(trim_ascii_bytes(&bytes))
        .map_err(|error| std::io::Error::other(error.to_string()))
}

fn trim_newline_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    bytes[..end].to_vec()
}

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

#[allow(clippy::too_many_lines)]
fn write_state_paragraph(
    out: &mut Vec<u8>,
    header: &[u8],
    state: &InProgressState,
    status: &RepositoryStatus,
    hints: bool,
) {
    let abbrev = |oid: GitOid| {
        let hex = oid.to_hex();
        hex[..7.min(hex.len())].to_owned()
    };
    if state.merge {
        if status.entries.iter().any(|entry| entry.conflict.is_some()) {
            write_colored_line(out, header, b"You have unmerged paths.");
            if hints {
                write_colored_line(out, header, b"  (fix conflicts and run \"git commit\")");
                write_colored_line(
                    out,
                    header,
                    b"  (use \"git merge --abort\" to abort the merge)",
                );
            }
        } else {
            write_colored_line(
                out,
                header,
                b"All conflicts fixed but you are still merging.",
            );
            if hints {
                write_colored_line(out, header, b"  (use \"git commit\" to conclude merge)");
            }
        }
        write_colored_line(out, header, b"");
    } else if state.am {
        write_colored_line(out, header, b"You are in the middle of an am session.");
        if state.am_empty_patch {
            write_colored_line(out, header, b"The current patch is empty.");
        }
        if hints {
            if !state.am_empty_patch {
                write_colored_line(
                    out,
                    header,
                    b"  (fix conflicts and then run \"git am --continue\")",
                );
            }
            write_colored_line(out, header, b"  (use \"git am --skip\" to skip this patch)");
            if state.am_empty_patch {
                write_colored_line(
                    out,
                    header,
                    b"  (use \"git am --allow-empty\" to record this patch as an empty commit)",
                );
            }
            write_colored_line(
                out,
                header,
                b"  (use \"git am --abort\" to restore the original branch)",
            );
        }
        write_colored_line(out, header, b"");
    } else if let Some(rebase) = &state.rebase {
        if rebase.interactive {
            let done = rebase.done.len();
            if done == 0 {
                write_colored_line(out, header, b"No commands done.");
            } else {
                write_colored_line(
                    out,
                    header,
                    format!(
                        "Last command{} done ({} command{} done):",
                        if done == 1 { "" } else { "s" },
                        done,
                        if done == 1 { "" } else { "s" }
                    )
                    .as_bytes(),
                );
                for line in rebase.done.iter().skip(done.saturating_sub(2)) {
                    let mut text = Vec::from(b"   ".as_slice());
                    text.extend_from_slice(line);
                    write_colored_line(out, header, &text);
                }
                if done > 2 && hints {
                    write_colored_line(out, header, b"  (see more in file rebase-merge/done)");
                }
            }
            if rebase.todo.is_empty() {
                write_colored_line(out, header, b"No commands remaining.");
            } else {
                write_colored_line(
                    out,
                    header,
                    format!(
                        "Next command{} to do ({} remaining command{}):",
                        if rebase.todo.len() == 1 { "" } else { "s" },
                        rebase.todo.len(),
                        if rebase.todo.len() == 1 { "" } else { "s" }
                    )
                    .as_bytes(),
                );
                for line in rebase.todo.iter().take(2) {
                    let mut text = Vec::from(b"   ".as_slice());
                    text.extend_from_slice(line);
                    write_colored_line(out, header, &text);
                }
                if hints {
                    write_colored_line(
                        out,
                        header,
                        b"  (use \"git rebase --edit-todo\" to view and edit)",
                    );
                }
            }
        }
        let unmerged = status.entries.iter().any(|entry| entry.conflict.is_some());
        if let (Some(branch), Some(onto)) = (&rebase.branch, &rebase.onto) {
            write_colored_line(
                out,
                header,
                format!(
                    "You are currently rebasing branch '{}' on '{}'.",
                    String::from_utf8_lossy(branch),
                    String::from_utf8_lossy(onto)
                )
                .as_bytes(),
            );
        } else {
            write_colored_line(out, header, b"You are currently rebasing.");
        }
        if hints {
            if unmerged {
                write_colored_line(
                    out,
                    header,
                    b"  (fix conflicts and then run \"git rebase --continue\")",
                );
                write_colored_line(
                    out,
                    header,
                    b"  (use \"git rebase --skip\" to skip this patch)",
                );
                write_colored_line(
                    out,
                    header,
                    b"  (use \"git rebase --abort\" to check out the original branch)",
                );
            } else {
                write_colored_line(
                    out,
                    header,
                    b"  (all conflicts fixed: run \"git rebase --continue\")",
                );
            }
        }
        write_colored_line(out, header, b"");
    } else if let Some(cherry_pick) = state.cherry_pick {
        match cherry_pick {
            Some(oid) => write_colored_line(
                out,
                header,
                format!("You are currently cherry-picking commit {}.", abbrev(oid)).as_bytes(),
            ),
            None => write_colored_line(out, header, b"Cherry-pick currently in progress."),
        }
        if hints {
            let unmerged = status.entries.iter().any(|entry| entry.conflict.is_some());
            if unmerged {
                write_colored_line(
                    out,
                    header,
                    b"  (fix conflicts and run \"git cherry-pick --continue\")",
                );
            } else if cherry_pick.is_none() {
                write_colored_line(
                    out,
                    header,
                    b"  (run \"git cherry-pick --continue\" to continue)",
                );
            } else {
                write_colored_line(
                    out,
                    header,
                    b"  (all conflicts fixed: run \"git cherry-pick --continue\")",
                );
            }
            write_colored_line(
                out,
                header,
                b"  (use \"git cherry-pick --skip\" to skip this patch)",
            );
            write_colored_line(
                out,
                header,
                b"  (use \"git cherry-pick --abort\" to cancel the cherry-pick operation)",
            );
        }
        write_colored_line(out, header, b"");
    } else if let Some(revert) = state.revert {
        match revert {
            Some(oid) => write_colored_line(
                out,
                header,
                format!("You are currently reverting commit {}.", abbrev(oid)).as_bytes(),
            ),
            None => write_colored_line(out, header, b"Revert currently in progress."),
        }
        if hints {
            let unmerged = status.entries.iter().any(|entry| entry.conflict.is_some());
            if unmerged {
                write_colored_line(
                    out,
                    header,
                    b"  (fix conflicts and run \"git revert --continue\")",
                );
            } else if revert.is_none() {
                write_colored_line(
                    out,
                    header,
                    b"  (run \"git revert --continue\" to continue)",
                );
            } else {
                write_colored_line(
                    out,
                    header,
                    b"  (all conflicts fixed: run \"git revert --continue\")",
                );
            }
            write_colored_line(
                out,
                header,
                b"  (use \"git revert --skip\" to skip this patch)",
            );
            write_colored_line(
                out,
                header,
                b"  (use \"git revert --abort\" to cancel the revert operation)",
            );
        }
        write_colored_line(out, header, b"");
    }
    if let Some(bisect) = &state.bisect {
        if bisect.is_empty() {
            write_colored_line(out, header, b"You are currently bisecting.");
        } else {
            write_colored_line(
                out,
                header,
                format!(
                    "You are currently bisecting, started from branch '{}'.",
                    String::from_utf8_lossy(bisect)
                )
                .as_bytes(),
            );
        }
        if hints {
            write_colored_line(
                out,
                header,
                b"  (use \"git bisect reset\" to get back to the original branch)",
            );
        }
        write_colored_line(out, header, b"");
    }
}

fn sparse_percentage(index: &gix::index::State) -> Option<String> {
    let total = index.entries().len();
    if total == 0 {
        return None;
    }
    let skipped = index
        .entries()
        .iter()
        .filter(|entry| {
            entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        })
        .count();
    let percentage = 100 - (100 * skipped) / total;
    Some(format!(
        "You are in a sparse checkout with {percentage}% of tracked files present."
    ))
}

fn write_colored(out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
    if color.is_empty() {
        out.extend_from_slice(text);
    } else {
        crate::color::Palette::paint(out, color, text);
    }
}

fn write_colored_line(out: &mut Vec<u8>, color: &[u8], text: &[u8]) {
    write_colored(out, color, text);
    out.push(b'\n');
}

fn write_entry_prefix(out: &mut Vec<u8>, header: &[u8]) {
    write_colored(out, header, b"\t");
}

fn pad_label(body: &mut Vec<u8>, label_len: usize, width: usize) {
    body.extend(std::iter::repeat_n(b' ', width.saturating_sub(label_len)));
}

fn unmerged_label(code: ConflictCode) -> &'static str {
    match code {
        ConflictCode::BothDeleted => "both deleted:",
        ConflictCode::AddedByUs => "added by us:",
        ConflictCode::DeletedByThem => "deleted by them:",
        ConflictCode::AddedByThem => "added by them:",
        ConflictCode::DeletedByUs => "deleted by us:",
        ConflictCode::BothAdded => "both added:",
        ConflictCode::BothModified => "both modified:",
    }
}

fn append_change_label(
    body: &mut Vec<u8>,
    code: StatusCode,
    source: Option<&[u8]>,
    path: &[u8],
    quote_high: bool,
    relative: Option<&[u8]>,
) {
    let label = match code {
        StatusCode::Added => "new file:",
        StatusCode::Copied => "copied:",
        StatusCode::Deleted => "deleted:",
        StatusCode::Modified => "modified:",
        StatusCode::Renamed => "renamed:",
        StatusCode::TypeChanged => "typechange:",
        StatusCode::Unmerged => "unmerged:",
        StatusCode::Untracked | StatusCode::Ignored => "unknown:",
    };
    body.extend_from_slice(label.as_bytes());
    pad_label(body, label.len(), 12);
    if let Some(source) = source {
        quote_path_long(display_path(relative, source).as_ref(), body, quote_high);
        body.extend_from_slice(b" -> ");
    }
    quote_path_long(display_path(relative, path).as_ref(), body, quote_high);
}

fn append_worktree_label(
    body: &mut Vec<u8>,
    code: StatusCode,
    path: &[u8],
    quote_high: bool,
    relative: Option<&[u8]>,
) {
    let label = match code {
        StatusCode::Added => "new file:",
        StatusCode::Copied => "copied:",
        StatusCode::Deleted => "deleted:",
        StatusCode::Modified => "modified:",
        StatusCode::Renamed => "renamed:",
        StatusCode::TypeChanged => "typechange:",
        StatusCode::Unmerged => "unmerged:",
        StatusCode::Untracked | StatusCode::Ignored => "unknown:",
    };
    body.extend_from_slice(label.as_bytes());
    pad_label(body, label.len(), 12);
    quote_path_long(display_path(relative, path).as_ref(), body, quote_high);
}

fn write_v2_path(
    workdir: &Path,
    path: &[u8],
    out: &mut Vec<u8>,
    nul: bool,
    quote_high_bytes: bool,
    dir_slash: bool,
    relative: Option<&[u8]>,
) {
    if nul {
        out.extend_from_slice(path);
        if dir_slash && path_is_directory(workdir, path) && !path.ends_with(b"/") {
            out.push(b'/');
        }
    } else if dir_slash {
        write_path_with_dir_slash(workdir, path, out, quote_high_bytes, relative);
    } else {
        quote_path_long(display_path(relative, path).as_ref(), out, quote_high_bytes);
    }
}

fn write_path_with_dir_slash(
    workdir: &Path,
    path: &[u8],
    out: &mut Vec<u8>,
    quote_high_bytes: bool,
    relative: Option<&[u8]>,
) {
    let displayed = display_path(relative, path);
    quote_path_long(displayed.as_ref(), out, quote_high_bytes);
    if path_is_directory(workdir, path) && !displayed.ends_with(b"/") {
        out.push(b'/');
    }
}

fn path_is_directory(workdir: &Path, path: &[u8]) -> bool {
    std::fs::symlink_metadata(workdir.join(std::ffi::OsStr::from_bytes(path)))
        .is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn quote_path_long(path: &[u8], out: &mut Vec<u8>, quote_high_bytes: bool) {
    let needs_quoting = path.iter().any(|&byte| {
        byte == b'"'
            || byte == b'\\'
            || byte < 0x20
            || byte == 0x7f
            || (quote_high_bytes && byte >= 0x80)
    });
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
            other if other < 0x80 || !quote_high_bytes => out.push(other),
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

fn write_mode(out: &mut Vec<u8>, mode: u32) {
    out.extend_from_slice(format!("{mode:06o}").as_bytes());
}

fn write_oid(out: &mut Vec<u8>, oid: GitOid, zero: GitOid) {
    if oid == zero {
        out.extend(std::iter::repeat_n(b'0', zero.to_hex().len()));
    } else {
        out.extend_from_slice(oid.to_hex().as_bytes());
    }
}

fn submodule_field(head_mode: u32, index_mode: u32, state: Option<SubmoduleState>) -> String {
    let gitlink = |mode: u32| mode & 0o170_000 == 0o160_000;
    if !gitlink(head_mode) && !gitlink(index_mode) {
        return "N...".to_owned();
    }
    let state = state.unwrap_or_default();
    let commit = if state.commit_changed { 'C' } else { '.' };
    let modified = if state.modified { 'M' } else { '.' };
    let untracked = if state.untracked { 'U' } else { '.' };
    format!("S{commit}{modified}{untracked}")
}

fn worktree_mode(workdir: &Path, path: &[u8]) -> Option<u32> {
    let path = workdir.join(std::ffi::OsStr::from_bytes(path));
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        Some(0o120_000)
    } else if file_type.is_dir() {
        Some(0o160_000)
    } else if file_type.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 != 0 {
                return Some(0o100_755);
            }
        }
        Some(0o100_644)
    } else {
        Some(0)
    }
}

fn flatten_identity_tree(
    reader: &mut crate::store::BoundedReader,
    tree_oid: GitOid,
    prefix: &mut Vec<u8>,
    out: &mut BTreeMap<Vec<u8>, Identity>,
    depth: usize,
) -> Result<()> {
    if depth > 256 {
        return Err(Error::CorruptObject("tree nesting is too deep".to_owned()));
    }
    let object = reader.read(tree_oid)?;
    let tree = crate::object::Tree::parse_in(&object.data, reader.format())?;
    for entry in tree.entries {
        let length = prefix.len();
        prefix.extend_from_slice(entry.name.as_slice());
        match entry.mode {
            crate::object::TreeMode::Directory => {
                prefix.push(b'/');
                flatten_identity_tree(reader, entry.oid, prefix, out, depth + 1)?;
            }
            mode => {
                out.insert(
                    prefix.clone(),
                    Identity {
                        mode: tree_mode_bits(mode),
                        oid: entry.oid,
                    },
                );
            }
        }
        prefix.truncate(length);
    }
    Ok(())
}

const fn tree_mode_bits(mode: crate::object::TreeMode) -> u32 {
    match mode {
        crate::object::TreeMode::File => 0o100_644,
        crate::object::TreeMode::Executable => 0o100_755,
        crate::object::TreeMode::Symlink => 0o120_000,
        crate::object::TreeMode::Directory => 0o040_000,
        crate::object::TreeMode::Gitlink => 0o160_000,
    }
}

fn git_similarity_score(old: &[u8], new: &[u8]) -> u32 {
    let max_size = old.len().max(new.len());
    if max_size == 0 || new.is_empty() {
        return 0;
    }
    let old_counts = spanhashes(old);
    let new_counts = spanhashes(new);
    let mut copied = 0_u64;
    let (mut left, mut right) = (0, 0);
    while left < old_counts.len() {
        let (hash, count) = old_counts[left];
        while right < new_counts.len() && new_counts[right].0 < hash {
            right += 1;
        }
        if right < new_counts.len() && new_counts[right].0 == hash {
            copied += u64::from(count.min(new_counts[right].1));
        }
        left += 1;
    }
    let score = copied * 60_000 / max_size as u64;
    u32::try_from(score).unwrap_or(60_000)
}

fn spanhashes(data: &[u8]) -> Vec<(u32, u32)> {
    let mut counts = BTreeMap::<u32, u32>::new();
    let mut accum1 = 0_u32;
    let mut accum2 = 0_u32;
    let mut n = 0_u32;
    let mut index = 0;
    let is_text = !data[..data.len().min(8000)].contains(&0);
    while index < data.len() {
        let byte = u32::from(data[index]);
        let old1 = accum1;
        index += 1;
        if is_text && byte == u32::from(b'\r') && index < data.len() && data[index] == b'\n' {
            continue;
        }
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old1 >> 25);
        accum1 = accum1.wrapping_add(byte);
        n += 1;
        if n < 64 && byte != u32::from(b'\n') {
            continue;
        }
        let hash = (accum1.wrapping_add(accum2.wrapping_mul(0x61))) % 107_927;
        *counts.entry(hash).or_default() += n;
        n = 0;
        accum1 = 0;
        accum2 = 0;
    }
    counts.into_iter().collect()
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
    items: Vec<(
        Option<gix::status::index_worktree::iter::Summary>,
        Vec<u8>,
        bool,
    )>,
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
        if let gix::status::plumbing::index_as_worktree_with_renames::Entry::DirectoryContents {
            entry,
            ..
        } = &entry
            && matches!(entry.status, gix::dir::entry::Status::Ignored(_))
        {
            self.items
                .push((None, entry.rela_path.as_slice().to_vec(), true));
            return;
        }
        if let Some(summary) = entry.summary() {
            self.items
                .push((Some(summary), entry.destination_rela_path().to_vec(), false));
        }
    }
}

/// Resolve submodule state without gix's ref store, which cannot read a reftable superproject's
/// or submodule's HEAD. The only state needed for Git's default ` M sub` is whether the
/// submodule's checked-out commit differs from the gitlink.
#[derive(Clone)]
struct ReftableSubmodules {
    workdir: PathBuf,
    format: crate::object::ObjectFormat,
}

impl gix::status::plumbing::index_as_worktree::traits::SubmoduleStatus for ReftableSubmodules {
    type Output = ();
    type Error = std::io::Error;

    fn status(
        &mut self,
        entry: &gix::index::Entry,
        rela_path: &bstr::BStr,
    ) -> std::result::Result<Option<Self::Output>, Self::Error> {
        let expected = GitOid::from_raw(entry.id.as_slice(), self.format)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let state = submodule_state_at(&self.workdir, rela_path.as_ref(), expected)?;
        Ok(state.is_some_and(SubmoduleState::is_dirty).then_some(()))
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
                submodule: None,
            });
    }
    Ok(())
}

fn sort_status_entries(entries: &mut [StatusEntry]) {
    entries.sort_by(|left, right| {
        let rank = |entry: &StatusEntry| {
            if entry.staged.is_none() && entry.worktree == Some(StatusCode::Untracked) {
                1
            } else if entry.staged.is_none() && entry.worktree == Some(StatusCode::Ignored) {
                2
            } else {
                0
            }
        };
        rank(left)
            .cmp(&rank(right))
            .then_with(|| left.path.cmp(&right.path))
    });
}

/// Collapse ignored files into wholly ignored directories for `--ignored=traditional`.
///
/// With a pathspec, a directory collapses only when the pathspec selects that directory
/// itself (as `git status --ignored=traditional -- <dir>` does); a pathspec that names a
/// file inside keeps the file visible.
fn collapse_ignored_entries(
    entries: &mut Vec<StatusEntry>,
    tracked: &BTreeSet<Vec<u8>>,
    pathspec: Option<&Pathspec>,
) {
    let ignored: Vec<Vec<u8>> = entries
        .iter()
        .filter(|entry| {
            entry.staged.is_none()
                && entry.worktree == Some(StatusCode::Ignored)
                && !entry.path.ends_with(b"/")
        })
        .map(|entry| entry.path.to_vec())
        .collect();
    let mut groups = BTreeMap::<Vec<u8>, Vec<Vec<u8>>>::new();
    for path in ignored {
        let Some(mut current) = parent_dir(&path) else {
            continue;
        };
        let mut candidate = None;
        loop {
            if !directory_is_wholly_ignored(&current, tracked, entries) {
                break;
            }
            if pathspec.is_none_or(|pathspec| pathspec.matches(&current, true)) {
                candidate = Some(current.clone());
            }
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
        for path in &paths {
            entries.retain(|entry| entry.path.as_slice() != path.as_slice());
        }
        let mut directory = dir;
        directory.push(b'/');
        entries.push(StatusEntry {
            path: BString::from(directory),
            staged: None,
            worktree: Some(StatusCode::Ignored),
            source_path: None,
            conflict: None,
            submodule: None,
        });
    }
}

fn directory_is_wholly_ignored(
    dir: &[u8],
    tracked: &BTreeSet<Vec<u8>>,
    entries: &[StatusEntry],
) -> bool {
    let mut prefix = dir.to_vec();
    prefix.push(b'/');
    if tracked
        .iter()
        .any(|path| path.as_slice() == dir || path.starts_with(prefix.as_slice()))
    {
        return false;
    }
    !entries.iter().any(|entry| {
        entry.path.starts_with(prefix.as_slice())
            && !(entry.staged.is_none() && entry.worktree == Some(StatusCode::Ignored))
    })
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
    let Some((git_dir, common_dir)) = submodule_git_dirs(&submodule)? else {
        return Ok(None);
    };
    let storage = crate::repository::ref_storage_from_config(&common_dir)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    match storage {
        crate::recovery::RefStorage::Files => files_head_oid(&git_dir, &common_dir),
        crate::recovery::RefStorage::Reftable => reftable_head_oid(&git_dir, &common_dir),
    }
}

pub(crate) fn submodule_git_dirs(submodule: &Path) -> std::io::Result<Option<(PathBuf, PathBuf)>> {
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
    Ok(Some((git_dir, common_dir)))
}

/// Compare an initialized submodule's `HEAD`, index, and worktree with its gitlink.
///
/// Git reports a dirty submodule when its checked-out commit differs, when it has staged or
/// unstaged changes, or when it has untracked files. The submodule's own status is computed with
/// the same core engine so nested repositories and reftable submodules behave identically.
fn submodule_state_at(
    workdir: &Path,
    rela_path: &[u8],
    expected: GitOid,
) -> std::io::Result<Option<SubmoduleState>> {
    let submodule = workdir.join(std::ffi::OsStr::from_bytes(rela_path));
    if submodule_git_dirs(&submodule)?.is_none() {
        return Ok(None);
    }
    let head = submodule_head_oid(workdir, rela_path)?;
    let mut state = SubmoduleState {
        commit_changed: head.is_some_and(|head| head != expected),
        ..SubmoduleState::default()
    };
    if let Ok(repository) = LocalRepository::discover_read_only(&submodule)
        && let Ok(status) = repository.status_with_options(StatusOptions {
            untracked: UntrackedMode::All,
            ..StatusOptions::default()
        })
    {
        for entry in status.entries {
            if entry.staged.is_none() && entry.worktree == Some(StatusCode::Untracked) {
                state.untracked = true;
            } else if entry.conflict.is_some() || entry.staged.is_some() || entry.worktree.is_some()
            {
                state.modified = true;
            }
        }
    }
    Ok(Some(state))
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

fn stat_matches_index_entry(
    stat: crate::paths::FileStat,
    entry: &gix::index::Entry,
    cache_written_at_sec: i64,
) -> bool {
    if stat.mtime_sec < 0 || stat.mtime_sec >= cache_written_at_sec || entry.stat.mtime.secs == 0 {
        return false;
    }
    let exec_matches = match entry.mode {
        gix::index::entry::Mode::FILE => (stat.mode & 0o100) == 0,
        gix::index::entry::Mode::FILE_EXECUTABLE => (stat.mode & 0o100) != 0,
        _ => false,
    };
    exec_matches
        && u32::try_from(stat.size).ok() == Some(entry.stat.size)
        && u32::try_from(stat.mtime_sec).ok() == Some(entry.stat.mtime.secs)
        && u32::try_from(stat.mtime_nsec).ok() == Some(entry.stat.mtime.nsecs)
        && u32::try_from(stat.ctime_sec).ok() == Some(entry.stat.ctime.secs)
        && u32::try_from(stat.ctime_nsec).ok() == Some(entry.stat.ctime.nsecs)
        && u32::try_from(stat.dev).ok() == Some(entry.stat.dev)
        && u32::try_from(stat.ino).ok() == Some(entry.stat.ino)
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
        submodule: None,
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
                    submodule: None,
                },
                StatusEntry {
                    path: BString::from("new"),
                    staged: None,
                    worktree: Some(StatusCode::Untracked),
                    source_path: None,
                    conflict: None,
                    submodule: None,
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
                submodule: None,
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
