//! Native ORT-style rename-aware three-way merge engine.
//!
//! Computes tree and commit merges purely in memory via `gix`'s in-memory object overlay
//! (`Repository::with_object_memory`), leaving `.git/objects/` untouched until the caller
//! persists newly created objects inside the 4-phase pending transaction journal.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU8;

use bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};
use gix::merge::blob::Resolution as BlobResolution;
use gix::merge::blob::builtin_driver::text::{
    Conflict as TextConflict, ConflictStyle as GixConflictStyle, Labels, Merge as TextMerge,
};
use gix::merge::tree::apply_index_entries::RemovalMode;
use gix::merge::tree::{FileFavor, Resolution, ResolutionFailure, TreatAsUnresolved};

use crate::object::{GitOid, ObjectFormat, ObjectKind, RawObject, Tree, TreeMode, hash_object_in};
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::ObjectStore;
use crate::{Error, Result};

/// Conflict marker presentation style (`merge.conflictStyle`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConflictStyle {
    /// Standard 2-way conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`).
    #[default]
    Merge,
    /// 3-way conflict markers including the common base (`|||||||`).
    Diff3,
    /// Zealous diff3 trimming common prefix/suffix lines outside conflict hunks.
    Zdiff3,
}

impl ConflictStyle {
    fn to_gix(self) -> GixConflictStyle {
        match self {
            Self::Merge => GixConflictStyle::Merge,
            Self::Diff3 => GixConflictStyle::Diff3,
            Self::Zdiff3 => GixConflictStyle::ZealousDiff3,
        }
    }
}

/// Optional `-X` content-conflict resolution preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStrategyOption {
    /// Prefer our side on conflicting hunks, binaries, and symlinks (`-X ours`).
    Ours,
    /// Prefer their side on conflicting hunks, binaries, and symlinks (`-X theirs`).
    Theirs,
}

/// Options controlling [`merge_trees`] and [`merge_commits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeTreeOptions {
    /// Conflict marker style (`merge`, `diff3`, `zdiff3`).
    pub conflict_style: ConflictStyle,
    /// Rename similarity threshold percentage (`0..=100`, default `50`).
    pub rename_threshold: u8,
    /// Allow merging commits with no common ancestor by using an empty base tree.
    pub allow_unrelated_histories: bool,
    /// Optional `-X ours` or `-X theirs` auto-resolution preference.
    pub strategy_option: Option<MergeStrategyOption>,
}

impl Default for MergeTreeOptions {
    fn default() -> Self {
        Self {
            conflict_style: ConflictStyle::Merge,
            rename_threshold: 50,
            allow_unrelated_histories: false,
            strategy_option: None,
        }
    }
}

/// One entry in the merged Git index (stage `0` for clean, `1`/`2`/`3` for conflicts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedIndexEntry {
    pub path: BString,
    pub mode: u32,
    pub oid: GitOid,
    pub stage: u8,
}

/// One entry to materialize in the worktree after a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedWorktreeEntry {
    pub mode: u32,
    pub oid: GitOid,
    /// Raw file bytes (or symlink target bytes); empty for gitlinks (`0o160000`).
    pub data: Vec<u8>,
}

/// Semantic classification of an unresolved merge conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    Content,
    AddAdd,
    ModifyDelete,
    DeleteModify,
    RenameDelete,
    RenameRename1To2,
    RenameRename2To1,
    RenameAdd,
    DirectoryFile,
    Mode,
    Binary,
    Symlink,
    Submodule,
    Other,
}

/// Detailed description of one unresolved conflict emitted by the merge engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictEntry {
    pub path: BString,
    pub kind: ConflictKind,
    pub base: Option<(u32, GitOid)>,
    pub ours: Option<(u32, GitOid)>,
    pub theirs: Option<(u32, GitOid)>,
    /// Worktree paths written for this conflict (e.g. `path~HEAD` for D/F collisions).
    pub worktree_paths: Vec<BString>,
}

/// Complete in-memory outcome of a three-way tree or commit merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeTreeResult {
    /// Resulting merged tree OID when `clean` is `true`, otherwise `None`.
    pub tree_oid: Option<GitOid>,
    /// True when zero unresolved conflicts remain.
    pub clean: bool,
    /// Canonically sorted Git index entries (stages `0`, `1`, `2`, `3`).
    pub index_entries: Vec<MergedIndexEntry>,
    /// Complete target worktree entries (including conflict markers and D/F disambiguated files).
    pub worktree_writes: BTreeMap<BString, MergedWorktreeEntry>,
    /// Unresolved conflicts requiring user or `rerere` resolution.
    pub conflicts: Vec<ConflictEntry>,
    /// Objects synthesized in memory that are not yet present in `.git/objects/`.
    pub new_objects: BTreeMap<GitOid, RawObject>,
    /// Virtual merge-base commits synthesized for criss-cross merges.
    pub virtual_merge_bases: Vec<GitOid>,
}

/// Return the well-known empty tree OID for `format`.
#[must_use]
pub fn empty_tree_oid(format: ObjectFormat) -> GitOid {
    hash_object_in(ObjectKind::Tree, b"", format)
}

/// Read `merge.conflictStyle` from repository/global/`-c` configuration.
#[must_use]
pub fn read_conflict_style(repo: &LocalRepository) -> ConflictStyle {
    let config = repo.inner.config_snapshot();
    let Some(raw) = config.string("merge.conflictStyle") else {
        return ConflictStyle::Merge;
    };
    match raw.to_ascii_lowercase().as_slice() {
        b"diff3" => ConflictStyle::Diff3,
        b"zdiff3" => ConflictStyle::Zdiff3,
        _ => ConflictStyle::Merge,
    }
}

/// Perform a pure in-memory three-way line merge of `base`, `ours`, and `theirs`.
///
/// Returns `(merged_bytes, is_clean)`.
#[must_use]
pub fn merge_blobs(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: (&str, &str, &str),
    conflict_style: ConflictStyle,
    strategy_option: Option<MergeStrategyOption>,
) -> (Vec<u8>, bool) {
    let mut intern = gix::diff::blob::InternedInput::default();
    let merge = TextMerge::new(
        &mut intern,
        ours,
        base,
        theirs,
        gix::diff::blob::Algorithm::Histogram,
    );
    let gix_labels = Labels {
        ancestor: Some(BStr::new(labels.0)),
        current: Some(BStr::new(labels.1)),
        other: Some(BStr::new(labels.2)),
    };
    let conflict = match strategy_option {
        Some(MergeStrategyOption::Ours) => TextConflict::ResolveWithOurs,
        Some(MergeStrategyOption::Theirs) => TextConflict::ResolveWithTheirs,
        None => TextConflict::Keep {
            style: conflict_style.to_gix(),
            marker_size: NonZeroU8::MIN.saturating_add(6),
        },
    };
    let mut out = Vec::new();
    let resolution = merge.run(&mut out, gix_labels, conflict);
    let clean = matches!(
        resolution,
        BlobResolution::Complete | BlobResolution::CompleteWithAutoResolvedConflict
    );
    (out, clean)
}

/// Perform a rename-aware ORT three-way merge of three trees in memory.
///
/// If `base` is `None`, the empty tree is used as the common ancestor.
///
/// # Errors
///
/// Returns an error if any referenced tree/blob object is missing or corrupt.
pub fn merge_trees(
    repo: &LocalRepository,
    base: Option<GitOid>,
    ours: GitOid,
    theirs: GitOid,
    labels: (&str, &str, &str),
    options: &MergeTreeOptions,
) -> Result<MergeTreeResult> {
    let format = repo.object_format();
    let base_oid = base.unwrap_or_else(|| empty_tree_oid(format));
    let mut merge_repo = repo.inner.clone().with_object_memory();
    let tree_opts = build_tree_merge_options(&mut merge_repo, *options)?;
    let gix_labels = Labels {
        ancestor: Some(BStr::new(labels.0)),
        current: Some(BStr::new(labels.1)),
        other: Some(BStr::new(labels.2)),
    };
    let outcome = merge_repo
        .merge_trees(
            gix_oid(base_oid),
            gix_oid(ours),
            gix_oid(theirs),
            gix_labels,
            tree_opts,
        )
        .map_err(|err| Error::Gix(err.to_string()))?;
    finalize_tree_outcome(repo, &merge_repo, outcome, Vec::new())
}

/// Perform a recursive ORT commit merge of `ours` and `theirs` in memory, synthesizing
/// virtual merge bases automatically for criss-cross histories.
///
/// # Errors
///
/// Returns [`Error::UnsupportedRepository`] if the commits share no merge base and
/// `options.allow_unrelated_histories` is `false`, or an error if objects cannot be read.
pub fn merge_commits(
    repo: &LocalRepository,
    ours: GitOid,
    theirs: GitOid,
    labels: Option<(&str, &str, &str)>,
    options: &MergeTreeOptions,
) -> Result<MergeTreeResult> {
    let format = repo.object_format();
    let mut merge_repo = repo.inner.clone().with_object_memory();
    let tree_merge = build_tree_merge_options(&mut merge_repo, *options)?;
    let commit_opts = gix::merge::commit::Options::from(tree_merge)
        .with_allow_missing_merge_base(options.allow_unrelated_histories);
    let (anc_lbl, our_lbl, their_lbl) =
        labels.unwrap_or(("merged common ancestors", "HEAD", "theirs"));
    let gix_labels = Labels {
        ancestor: Some(BStr::new(anc_lbl)),
        current: Some(BStr::new(our_lbl)),
        other: Some(BStr::new(their_lbl)),
    };
    let outcome = merge_repo
        .merge_commits(gix_oid(ours), gix_oid(theirs), gix_labels, commit_opts)
        .map_err(|err| match err {
            gix::repository::merge_commits::Error::CommitMerge(inner) => {
                if format!("{inner:?}").contains("NoMergeBase") {
                    Error::UnsupportedRepository("refusing to merge unrelated histories".to_owned())
                } else {
                    Error::Gix(inner.to_string())
                }
            }
            other => Error::Gix(other.to_string()),
        })?;
    let mut virtual_bases = Vec::with_capacity(outcome.virtual_merge_bases.len());
    for vmb in outcome.virtual_merge_bases {
        virtual_bases.push(GitOid::from_raw(vmb.as_bytes(), format)?);
    }
    finalize_tree_outcome(repo, &merge_repo, outcome.tree_merge, virtual_bases)
}

/// Build canonical Git index bytes (`DIRC` v2/v3 with trailing SHA-1/SHA-256 checksum)
/// from `entries`, supporting multi-stage entries (stages `0`, `1`, `2`, `3`) and
/// `skip_worktree` flags.
///
/// # Errors
///
/// Returns an error if any entry mode is invalid or serialization fails.
pub fn build_multi_stage_index_bytes(
    repo: &LocalRepository,
    entries: &[MergedIndexEntry],
    skip_worktree: &BTreeSet<BString>,
) -> Result<Vec<u8>> {
    let format = repo.object_format();
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.stage.cmp(&b.stage)));
    sorted.dedup_by(|a, b| a.path == b.path && a.stage == b.stage);

    let mut state = gix::index::State::new(format.to_gix());
    for entry in &sorted {
        let mode = mode_from_u32(entry.mode)?;
        let mut flags = stage_to_flags(entry.stage)?;
        if entry.stage == 0 && skip_worktree.contains(&entry.path) {
            flags |= Flags::SKIP_WORKTREE;
        }
        state.dangerously_push_entry(
            Stat::default(),
            gix_oid(entry.oid),
            flags,
            mode,
            entry.path.as_bstr(),
        );
    }
    crate::reset::serialize_index(&mut state, format)
}

fn build_tree_merge_options(
    merge_repo: &mut gix::Repository,
    options: MergeTreeOptions,
) -> Result<gix::merge::tree::Options> {
    let style_name = match options.conflict_style {
        ConflictStyle::Merge => "merge",
        ConflictStyle::Diff3 => "diff3",
        ConflictStyle::Zdiff3 => "zdiff3",
    };
    merge_repo
        .config_snapshot_mut()
        .set_raw_value("merge.conflictStyle", style_name)
        .map_err(|err| Error::Gix(err.to_string()))?;
    let mut opts = merge_repo
        .tree_merge_options()
        .map_err(|err| Error::Gix(err.to_string()))?;
    opts = opts.with_rewrites(Some(gix::diff::Rewrites {
        copies: None,
        percentage: Some(f32::from(options.rename_threshold.min(100)) / 100.0),
        limit: 1000,
        track_empty: false,
    }));
    opts = match options.strategy_option {
        Some(MergeStrategyOption::Ours) => opts.with_file_favor(Some(FileFavor::Ours)),
        Some(MergeStrategyOption::Theirs) => opts.with_file_favor(Some(FileFavor::Theirs)),
        None => opts,
    };
    Ok(opts)
}

#[allow(clippy::too_many_lines)]
fn finalize_tree_outcome(
    repo: &LocalRepository,
    merge_repo: &gix::Repository,
    mut outcome: gix::merge::tree::Outcome<'_>,
    virtual_merge_bases: Vec<GitOid>,
) -> Result<MergeTreeResult> {
    let format = repo.object_format();
    let treat = TreatAsUnresolved::git();
    let has_conflicts = outcome.has_unresolved_conflicts(treat);

    let merged_tree_gix = outcome
        .tree
        .write()
        .map_err(|err| Error::Gix(err.to_string()))?;
    let merged_tree_oid = GitOid::from_raw(merged_tree_gix.as_bytes(), format)?;

    let mut index = merge_repo
        .index_from_tree(&merged_tree_gix)
        .map_err(|err| Error::Gix(err.to_string()))?;
    if has_conflicts {
        outcome.index_changed_after_applying_conflicts(&mut index, treat, RemovalMode::Prune);
    }

    let mut index_entries = Vec::with_capacity(index.entries().len());
    for entry in index.entries() {
        let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
        index_entries.push(MergedIndexEntry {
            path: BString::from(entry.path(&index).as_bytes()),
            mode: entry.mode.bits(),
            oid,
            stage: u8::try_from(entry.stage_raw()).unwrap_or(0),
        });
    }
    index_entries.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.stage.cmp(&b.stage)));

    let mut worktree_writes = BTreeMap::new();
    flatten_merge_tree(merge_repo, merged_tree_oid, b"", &mut worktree_writes)?;

    let mut conflicts = Vec::new();
    for conflict in &outcome.conflicts {
        if !conflict.is_unresolved(treat) {
            continue;
        }
        conflicts.push(convert_conflict(conflict, format)?);
    }

    // Collect every newly synthesized object not already present on disk.
    let store = ObjectStore::open(repo.git_dir())?;
    let mut reader = store.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut new_objects = BTreeMap::new();
    if has_conflicts {
        for entry in &index_entries {
            if entry.mode == 0o160_000 {
                continue;
            }
            collect_new_single_object(&mut reader, merge_repo, entry.oid, &mut new_objects)?;
        }
    } else {
        collect_new_tree_objects(&mut reader, merge_repo, merged_tree_oid, &mut new_objects)?;
    }

    Ok(MergeTreeResult {
        tree_oid: (!has_conflicts).then_some(merged_tree_oid),
        clean: !has_conflicts,
        index_entries,
        worktree_writes,
        conflicts,
        new_objects,
        virtual_merge_bases,
    })
}

fn convert_conflict(
    conflict: &gix::merge::tree::Conflict,
    format: ObjectFormat,
) -> Result<ConflictEntry> {
    let entries = conflict.entries();
    let base = entries[0]
        .map(|e| -> Result<(u32, GitOid)> {
            Ok((
                u32::from(e.mode.value()),
                GitOid::from_raw(e.id.as_slice(), format)?,
            ))
        })
        .transpose()?;
    let ours = entries[1]
        .map(|e| -> Result<(u32, GitOid)> {
            Ok((
                u32::from(e.mode.value()),
                GitOid::from_raw(e.id.as_slice(), format)?,
            ))
        })
        .transpose()?;
    let theirs = entries[2]
        .map(|e| -> Result<(u32, GitOid)> {
            Ok((
                u32::from(e.mode.value()),
                GitOid::from_raw(e.id.as_slice(), format)?,
            ))
        })
        .transpose()?;

    let path = BString::from(conflict.ours.location().as_bytes());
    let mut worktree_paths = Vec::new();

    let kind = match &conflict.resolution {
        Ok(Resolution::OursModifiedTheirsModifiedThenBlobContentMerge { merged_blob }) => {
            if merged_blob.resolution == BlobResolution::Conflict {
                if base.is_none() {
                    ConflictKind::AddAdd
                } else if is_symlink_pair(ours, theirs) {
                    ConflictKind::Symlink
                } else if is_submodule_pair(ours, theirs) {
                    ConflictKind::Submodule
                } else if ours.map(|(m, _)| m) != theirs.map(|(m, _)| m)
                    && ours.is_some()
                    && theirs.is_some()
                {
                    ConflictKind::Mode
                } else {
                    ConflictKind::Content
                }
            } else {
                ConflictKind::Content
            }
        }
        Ok(Resolution::OursModifiedTheirsRenamedAndChangedThenRename {
            final_location, ..
        }) => {
            if let Some(loc) = final_location {
                worktree_paths.push(loc.clone());
            }
            ConflictKind::Content
        }
        Ok(Resolution::SourceLocationAffectedByRename { final_location }) => {
            worktree_paths.push(final_location.clone());
            ConflictKind::RenameRename2To1
        }
        Ok(Resolution::Forced(failure)) | Err(failure) => {
            classify_failure(failure, base, ours, theirs, &mut worktree_paths)
        }
    };

    if worktree_paths.is_empty() {
        worktree_paths.push(path.clone());
    }

    Ok(ConflictEntry {
        path,
        kind,
        base,
        ours,
        theirs,
        worktree_paths,
    })
}

fn classify_failure(
    failure: &ResolutionFailure,
    base: Option<(u32, GitOid)>,
    ours: Option<(u32, GitOid)>,
    theirs: Option<(u32, GitOid)>,
    worktree_paths: &mut Vec<BString>,
) -> ConflictKind {
    match failure {
        ResolutionFailure::OursRenamedTheirsRenamedDifferently { .. } => {
            ConflictKind::RenameRename1To2
        }
        ResolutionFailure::OursModifiedTheirsDirectoryThenOursRenamed {
            renamed_unique_path_to_modified_blob,
        } => {
            worktree_paths.push(renamed_unique_path_to_modified_blob.clone());
            ConflictKind::DirectoryFile
        }
        ResolutionFailure::OursDirectoryTheirsNonDirectoryTheirsRenamed {
            renamed_unique_path_of_theirs,
        } => {
            worktree_paths.push(renamed_unique_path_of_theirs.clone());
            ConflictKind::DirectoryFile
        }
        ResolutionFailure::OursAddedTheirsAddedTypeMismatch {
            their_unique_location,
        } => {
            worktree_paths.push(their_unique_location.clone());
            ConflictKind::AddAdd
        }
        ResolutionFailure::OursModifiedTheirsRenamedTypeMismatch => ConflictKind::RenameAdd,
        ResolutionFailure::OursDeletedTheirsRenamed => ConflictKind::RenameDelete,
        ResolutionFailure::OursModifiedTheirsDeleted => {
            if ours.is_some() && theirs.is_none() {
                ConflictKind::ModifyDelete
            } else {
                ConflictKind::DeleteModify
            }
        }
        ResolutionFailure::Unknown => {
            if is_submodule_pair(ours, theirs) {
                ConflictKind::Submodule
            } else if is_symlink_pair(ours, theirs) {
                ConflictKind::Symlink
            } else if base.is_none() && ours.is_some() && theirs.is_some() {
                ConflictKind::AddAdd
            } else {
                ConflictKind::Other
            }
        }
    }
}

fn is_symlink_pair(ours: Option<(u32, GitOid)>, theirs: Option<(u32, GitOid)>) -> bool {
    ours.is_some_and(|(m, _)| m == 0o120_000) || theirs.is_some_and(|(m, _)| m == 0o120_000)
}

fn is_submodule_pair(ours: Option<(u32, GitOid)>, theirs: Option<(u32, GitOid)>) -> bool {
    ours.is_some_and(|(m, _)| m == 0o160_000) || theirs.is_some_and(|(m, _)| m == 0o160_000)
}

fn flatten_merge_tree(
    merge_repo: &gix::Repository,
    tree_oid: GitOid,
    prefix: &[u8],
    out: &mut BTreeMap<BString, MergedWorktreeEntry>,
) -> Result<()> {
    let format = tree_oid.format();
    let obj = merge_repo
        .find_object(gix_oid(tree_oid))
        .map_err(|err| Error::Gix(err.to_string()))?;
    if obj.kind != gix::objs::Kind::Tree {
        return Err(Error::CorruptObject(format!(
            "expected tree object for {tree_oid}"
        )));
    }
    let tree = Tree::parse_in(&obj.data, format)?;
    for entry in tree.entries {
        let mut path = Vec::with_capacity(prefix.len() + 1 + entry.name.len());
        if !prefix.is_empty() {
            path.extend_from_slice(prefix);
            path.push(b'/');
        }
        path.extend_from_slice(entry.name.as_slice());
        match entry.mode {
            TreeMode::Directory => {
                flatten_merge_tree(merge_repo, entry.oid, &path, out)?;
            }
            TreeMode::Gitlink => {
                out.insert(
                    BString::from(path),
                    MergedWorktreeEntry {
                        mode: 0o160_000,
                        oid: entry.oid,
                        data: Vec::new(),
                    },
                );
            }
            TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                let mode = match entry.mode {
                    TreeMode::File => 0o100_644,
                    TreeMode::Executable => 0o100_755,
                    TreeMode::Symlink => 0o120_000,
                    TreeMode::Directory | TreeMode::Gitlink => unreachable!(),
                };
                let blob = merge_repo
                    .find_object(gix_oid(entry.oid))
                    .map_err(|err| Error::Gix(err.to_string()))?;
                out.insert(
                    BString::from(path),
                    MergedWorktreeEntry {
                        mode,
                        oid: entry.oid,
                        data: blob.data.clone(),
                    },
                );
            }
        }
    }
    Ok(())
}

fn collect_new_tree_objects(
    reader: &mut crate::store::BoundedReader,
    merge_repo: &gix::Repository,
    tree_oid: GitOid,
    out: &mut BTreeMap<GitOid, RawObject>,
) -> Result<()> {
    let format = tree_oid.format();
    let mut stack = vec![tree_oid];
    let mut seen = BTreeSet::new();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) || out.contains_key(&oid) {
            continue;
        }
        if reader.read_physical(oid).is_ok() {
            continue;
        }
        let obj = merge_repo
            .find_object(gix_oid(oid))
            .map_err(|err| Error::Gix(err.to_string()))?;
        let kind = from_gix_kind(obj.kind);
        if kind == ObjectKind::Tree {
            for entry in Tree::parse_in(&obj.data, format)?.entries {
                if entry.mode != TreeMode::Gitlink {
                    stack.push(entry.oid);
                }
            }
        }
        out.insert(
            oid,
            RawObject {
                kind,
                data: obj.data.clone(),
            },
        );
    }
    Ok(())
}

fn collect_new_single_object(
    reader: &mut crate::store::BoundedReader,
    merge_repo: &gix::Repository,
    oid: GitOid,
    out: &mut BTreeMap<GitOid, RawObject>,
) -> Result<()> {
    if out.contains_key(&oid) || reader.read_physical(oid).is_ok() {
        return Ok(());
    }
    let obj = merge_repo
        .find_object(gix_oid(oid))
        .map_err(|err| Error::Gix(err.to_string()))?;
    out.insert(
        oid,
        RawObject {
            kind: from_gix_kind(obj.kind),
            data: obj.data.clone(),
        },
    );
    Ok(())
}

fn gix_oid(oid: GitOid) -> gix::ObjectId {
    gix::ObjectId::from_bytes_or_panic(oid.as_slice())
}

const fn from_gix_kind(kind: gix::objs::Kind) -> ObjectKind {
    match kind {
        gix::objs::Kind::Blob => ObjectKind::Blob,
        gix::objs::Kind::Tree => ObjectKind::Tree,
        gix::objs::Kind::Commit => ObjectKind::Commit,
        gix::objs::Kind::Tag => ObjectKind::Tag,
    }
}

fn mode_from_u32(mode: u32) -> Result<Mode> {
    match mode {
        0o100_644 => Ok(Mode::FILE),
        0o100_755 => Ok(Mode::FILE_EXECUTABLE),
        0o120_000 => Ok(Mode::SYMLINK),
        0o160_000 => Ok(Mode::COMMIT),
        other => Err(Error::CorruptObject(format!(
            "unsupported index mode {other:#o}"
        ))),
    }
}

fn stage_to_flags(stage: u8) -> Result<Flags> {
    match stage {
        0 => Ok(Flags::empty()),
        1 => Ok(Flags::STAGE_MASK & Flags::from_bits_retain(1 << 12)),
        2 => Ok(Flags::STAGE_MASK & Flags::from_bits_retain(2 << 12)),
        3 => Ok(Flags::STAGE_MASK & Flags::from_bits_retain(3 << 12)),
        other => Err(Error::CorruptObject(format!("invalid index stage {other}"))),
    }
}
