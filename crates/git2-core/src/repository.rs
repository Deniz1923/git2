//! Repository validation and first-time recovery adoption.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use bstr::{BStr, BString, ByteSlice};
use sha1::{Digest, Sha1};

use crate::consistency::{self, EntryFingerprint};
use crate::fsmonitor::{self, FsMonitorDelta};
use crate::object::{GitOid, ObjectFormat, ObjectKind, Tree, TreeMode};
use crate::paths::{CheckedRoot, EntryCapture, PathEntryKind};
use crate::recovery::{
    CapturePolicy, ContentId, FileKind, FileRecord, MAX_CAS_BYTES, MAX_FIELD_BYTES, Operation,
    OperationKind, RecoveryLock, RecoveryStore, RefStorage, View, check_view_size_for_conflict,
    validate_conflict_pseudo_path, validate_operation_message,
};
use crate::retention::{self, Root};
use crate::statcache::StatCache;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, PendingDetails, Result};

/// Raw index bytes plus decoded and sparse-expanded index states.
type CaptureIndex = (
    Option<Vec<u8>>,
    Option<gix::index::State>,
    Option<gix::index::State>,
);

type AcceleratedFiles = (Vec<FileDraft>, StatCache, Vec<(BString, EntryFingerprint)>);

/// Safety limits persisted when adopting an existing repository.
pub type AdoptOptions = CapturePolicy;

/// Summary of a newly persisted baseline view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adoption {
    pub operation_id: ContentId,
    pub view_id: ContentId,
    pub file_count: usize,
    pub content_bytes: u64,
}

/// Result of checking an adopted repository for changes made by ordinary Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalImport {
    pub changed: bool,
    pub operation_id: ContentId,
    pub view_id: ContentId,
    pub file_count: usize,
    pub content_bytes: u64,
}

/// The two Git directories a worktree needs: its own (`$GIT_DIR`) and the shared common dir.
///
/// For an ordinary repository both are the same `.git` directory. For a linked worktree the git
/// dir is `.git/worktrees/<id>` and the common dir is the main repository's `.git`; for a
/// `--separate-git-dir` repository both point at the external Git directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitLayout {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

impl GitLayout {
    pub(crate) fn new(git_dir: PathBuf, common_dir: PathBuf) -> Self {
        Self {
            git_dir,
            common_dir,
        }
    }

    #[must_use]
    pub(crate) fn is_linked(&self) -> bool {
        self.git_dir != self.common_dir
    }

    #[must_use]
    pub(crate) fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    #[must_use]
    pub(crate) fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Open a checked root that routes shared Git paths to the common directory.
    pub(crate) fn meta_root(&self) -> Result<CheckedRoot> {
        CheckedRoot::open_metadata(&self.git_dir, &self.common_dir)
    }

    /// Collect the symbolic `HEAD` targets of every worktree except this one.
    pub(crate) fn other_worktree_heads(&self, ref_storage: RefStorage) -> Result<Vec<BString>> {
        let mut heads = Vec::new();
        let common = CheckedRoot::open(&self.common_dir)?;
        if self.is_linked()
            && let Some(target) = worktree_head(&self.common_dir, ref_storage, &common)?
        {
            heads.push(target);
        }
        let worktrees = common.list_dir_entries(b"worktrees")?;
        for (name, kind) in worktrees {
            if kind != PathEntryKind::Directory {
                continue;
            }
            let mut path = self.common_dir.join("worktrees");
            path.push(OsStr::from_bytes(name.as_slice()));
            if fs::canonicalize(&path).ok().as_deref() == Some(self.git_dir.as_path()) {
                continue;
            }
            let root = CheckedRoot::open(&path)?;
            if let Some(target) = worktree_head(&path, ref_storage, &root)? {
                heads.push(target);
            }
        }
        Ok(heads)
    }

    /// Recover the layout of a worktree from its `.git` directory or `gitdir:` file.
    ///
    /// Returns `Ok(None)` when `workdir` has no `.git` entry. This deliberately avoids full
    /// repository discovery so it still works when an interrupted mutation left the index or
    /// worktree incomplete.
    pub(crate) fn discover_from_workdir(workdir: &Path) -> Result<Option<Self>> {
        let dot_git = workdir.join(".git");
        let git_dir = match fs::symlink_metadata(&dot_git) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::UnsupportedRepository(
                    "a symlinked `.git` entry is not supported".to_owned(),
                ));
            }
            Ok(metadata) if metadata.file_type().is_dir() => dot_git.clone(),
            Ok(metadata) if metadata.file_type().is_file() => gitdir_from_file(&dot_git, workdir)?,
            _ => return Ok(None),
        };
        let git_dir = fs::canonicalize(&git_dir).map_err(|_| {
            Error::UnsupportedRepository("Git directory cannot be resolved".to_owned())
        })?;
        let common_dir = common_dir_from_git_dir(&git_dir)?;
        Ok(Some(Self::new(git_dir, common_dir)))
    }
}

/// Read one worktree's symbolic `HEAD` through the repository's reference backend.
fn worktree_head(
    git_dir: &Path,
    ref_storage: RefStorage,
    root: &CheckedRoot,
) -> Result<Option<BString>> {
    let raw = match ref_storage {
        RefStorage::Files => read_metadata(root, b"HEAD", MAX_FIELD_BYTES)?,
        RefStorage::Reftable => {
            let stack = crate::reftable::read_stack(git_dir)?;
            crate::reftable::synthesize_head(&stack).map(|head| head.to_vec())
        }
    };
    Ok(raw.and_then(|raw| crate::refs::direct_head_symref(&raw)))
}

/// Resolve `$GIT_COMMON_DIR` from a per-worktree git directory.
///
/// A linked worktree stores a `commondir` file containing a path (usually `..`) relative to its
/// own git directory; an ordinary repository has no such file and uses its git dir as the common
/// dir.
pub(crate) fn common_dir_from_git_dir(git_dir: &Path) -> Result<PathBuf> {
    let marker = git_dir.join("commondir");
    let bytes = match fs::read(&marker) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(git_dir.to_path_buf());
        }
        Err(error) => return Err(error.into()),
    };
    let value = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&0) {
        return Err(Error::UnsupportedRepository(
            "invalid `commondir` file in Git directory".to_owned(),
        ));
    }
    let relative = PathBuf::from(OsStr::from_bytes(value));
    let resolved = if relative.is_absolute() {
        relative
    } else {
        git_dir.join(relative)
    };
    fs::canonicalize(&resolved).map_err(|_| {
        Error::UnsupportedRepository("common Git directory cannot be resolved".to_owned())
    })
}

/// Return the configured global/system configuration value for `key`.
///
/// This reads the same sources Git uses outside a repository (installation, system, and user
/// configuration), including `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_NOSYSTEM`. It never reads a
/// repository-local file.
#[must_use]
pub fn global_config_string(key: &str) -> Option<BString> {
    gix::config::File::from_globals()
        .ok()?
        .string(key)
        .map(std::borrow::Cow::into_owned)
}

fn environment_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Build gix open options carrying Git's `-c` overrides and trusting only trusted config.
fn gix_options() -> gix::open::Options {
    let context = crate::context::global();
    let overrides: Vec<BString> = context
        .config_overrides()
        .iter()
        .map(crate::context::ConfigOverride::as_argument)
        .collect();
    let mut options =
        gix::open::Options::default().filter_config_section(gix::config::section::is_trusted);
    if !overrides.is_empty() {
        options = options.cli_overrides(overrides);
    }
    options
}

fn trust_map(options: gix::open::Options) -> gix::sec::trust::Mapping<gix::open::Options> {
    gix::sec::trust::Mapping {
        full: options.clone(),
        reduced: options,
    }
}

fn open_explicit(git_dir: &Path) -> Result<gix::Repository> {
    let options = gix_options().open_path_as_is(true);
    gix::ThreadSafeRepository::open_opts(git_dir.to_path_buf(), options)
        .map(Into::into)
        .map_err(|error| Error::Gix(error.to_string()))
}

fn discover_normal(path: &Path) -> Result<gix::Repository> {
    gix::ThreadSafeRepository::discover_opts(
        path,
        gix::discover::upwards::Options::default(),
        trust_map(gix_options()),
    )
    .map(Into::into)
    .map_err(|error| Error::Gix(error.to_string()))
}

fn canonical_git_dir(path: &Path, label: &str) -> Result<PathBuf> {
    fs::canonicalize(path).map_err(|error| {
        Error::UnsupportedRepository(format!(
            "{label} {} cannot be resolved: {error}",
            path.display()
        ))
    })
}

fn verify_same_git_dir(expected: &Path, actual: &Path, message: &str) -> Result<()> {
    if canonical_git_dir(expected, "Git directory")? != canonical_git_dir(actual, "Git directory")?
    {
        return Err(Error::UnsupportedRepository(message.to_owned()));
    }
    Ok(())
}

/// Return true when command-line context or `GIT_DIR`/`GIT_WORK_TREE` overrides discovery.
pub(crate) fn discovery_override_active() -> bool {
    let context = crate::context::global();
    context.git_dir().is_some()
        || context.work_tree().is_some()
        || environment_path("GIT_DIR").is_some()
        || environment_path("GIT_WORK_TREE").is_some()
}

/// Discover a repository, applying the command-line context before the environment.
pub(crate) fn discover_gix(path: &Path) -> Result<gix::Repository> {
    let context = crate::context::global();
    let git_dir = context
        .git_dir()
        .map(Path::to_path_buf)
        .or_else(|| environment_path("GIT_DIR"));
    let work_tree = context
        .work_tree()
        .map(Path::to_path_buf)
        .or_else(|| environment_path("GIT_WORK_TREE"));

    // Opening the worktree honours its `.git` link and gives gix the correct workdir; gix only
    // accepts `core.worktree` from repository-local config, not from `-c`.
    if let Some(work_tree) = work_tree {
        if let Some(git_dir) = git_dir {
            let opened = gix::ThreadSafeRepository::open_opts(&work_tree, gix_options())
                .map_err(|error| Error::Gix(error.to_string()))?;
            verify_same_git_dir(
                &git_dir,
                opened.git_dir(),
                "--git-dir does not match the work tree's `.git` link",
            )?;
            return Ok(opened.into());
        }
        // Git still discovers the repository from the current directory when only the worktree
        // is overridden, so do the same before accepting the worktree's own `.git` link.
        let discovered = discover_normal(path)?;
        let opened = gix::ThreadSafeRepository::open_opts(&work_tree, gix_options())
            .map_err(|error| Error::Gix(error.to_string()))?;
        verify_same_git_dir(
            discovered.git_dir(),
            opened.git_dir(),
            "--work-tree does not belong to the discovered repository",
        )?;
        return Ok(opened.into());
    }

    if let Some(git_dir) = git_dir {
        return open_explicit(&git_dir);
    }
    discover_normal(path)
}

/// A validated local Git repository.
pub struct LocalRepository {
    pub(crate) inner: gix::Repository,
    git_dir: PathBuf,
    common_dir: PathBuf,
    workdir: PathBuf,
    format: ObjectFormat,
    ref_storage: RefStorage,
    filter_policy_override: Option<crate::filter::FilterPolicy>,
}

/// A repository handle restricted to read-only commands.
///
/// This is returned by [`LocalRepository::discover_read_only`] and deliberately has no conversion
/// to [`LocalRepository`], so a journaled mutation cannot be handed a read-only handle by
/// accident. It is the only handle that tolerates an in-progress merge, rebase, cherry-pick,
/// revert, or am and an index with unresolved conflict stages.
pub struct ReadOnlyRepository {
    repo: LocalRepository,
    in_progress: bool,
    unmerged: bool,
}

/// How strictly repository discovery treats transient conflict state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidationMode {
    /// A handle that may run a journaled mutation: refuse in-progress state and conflict stages.
    Mutation,
    /// A read-only handle: tolerate in-progress state and conflict stages.
    ReadOnly,
}

impl LocalRepository {
    /// Discover and validate a supported repository.
    ///
    /// # Errors
    ///
    /// Returns an error if discovery fails or the repository uses a feature the recovery engine
    /// cannot yet restore safely.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::validate(discover_gix(path.as_ref())?, ValidationMode::Mutation)?.0)
    }

    pub(crate) fn discover_allowing_in_progress(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::validate(discover_gix(path.as_ref())?, ValidationMode::ReadOnly)?.0)
    }

    /// Discover a repository for read-only commands, tolerating in-progress operations.
    ///
    /// Only the in-progress refusal and unresolved conflict stages are relaxed. Every other
    /// unsupported-repository check still runs, and the returned handle cannot be passed to a
    /// journaled mutation because it is a distinct type.
    ///
    /// # Errors
    ///
    /// Returns an error if discovery fails or the repository uses a feature recovery cannot
    /// restore safely.
    pub fn discover_read_only(path: impl AsRef<Path>) -> Result<ReadOnlyRepository> {
        let (repo, unmerged) =
            Self::validate(discover_gix(path.as_ref())?, ValidationMode::ReadOnly)?;
        let in_progress = repository_has_in_progress_state(&repo.git_dir);
        Ok(ReadOnlyRepository {
            repo,
            in_progress,
            unmerged,
        })
    }

    /// Read a configuration string from this repository's combined configuration.
    ///
    /// The snapshot includes repository, global, and environment sources, plus any `-c`
    /// overrides installed in [`crate::context`].
    #[must_use]
    pub fn config_string(&self, key: &str) -> Option<BString> {
        self.inner
            .config_snapshot()
            .string(key)
            .map(std::borrow::Cow::into_owned)
    }

    /// Read a configuration boolean from this repository's combined configuration.
    #[must_use]
    pub fn config_boolean(&self, key: &str) -> Option<bool> {
        self.inner.config_snapshot().boolean(key)
    }

    // A flat checklist of refusals; splitting it would only scatter the policy.
    #[allow(clippy::too_many_lines)]
    fn validate(inner: gix::Repository, mode: ValidationMode) -> Result<(Self, bool)> {
        let format = ObjectFormat::from_gix(inner.object_hash())?;
        if inner
            .config_snapshot()
            .string("extensions.compatobjectformat")
            .is_some()
        {
            return Err(Error::UnsupportedRepository(
                "extensions.compatObjectFormat (mixed-hash repositories) is not supported"
                    .to_owned(),
            ));
        }
        let workdir = inner.workdir().ok_or_else(|| {
            Error::UnsupportedRepository("bare repositories are not supported".to_owned())
        })?;
        let workdir = workdir.to_path_buf();

        // Both a real `.git/` directory and a `gitdir: <path>` file are supported. The file
        // form covers linked worktrees and `git init --separate-git-dir`. In either case the
        // resolved directory must be the one gix discovered for this worktree.
        let dot_git = workdir.join(".git");
        let git_meta = match fs::symlink_metadata(&dot_git) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::UnsupportedRepository(
                    "a symlinked `.git` entry is not supported".to_owned(),
                ));
            }
            Ok(metadata) if metadata.file_type().is_dir() => dot_git.clone(),
            Ok(metadata) if metadata.file_type().is_file() => gitdir_from_file(&dot_git, &workdir)?,
            _ => {
                return Err(Error::UnsupportedRepository(
                    "Git metadata must be a `.git` directory or a `gitdir:` file".to_owned(),
                ));
            }
        };
        let canonical = |path: &Path| {
            fs::canonicalize(path).map_err(|_| {
                Error::UnsupportedRepository(format!(
                    "Git metadata directory {} cannot be resolved",
                    path.display()
                ))
            })
        };
        let git_dir = canonical(inner.git_dir())?;
        let common_dir = canonical(inner.common_dir())?;
        if canonical(&git_meta)? != git_dir {
            return Err(Error::UnsupportedRepository(
                "the worktree's `.git` entry does not point at its Git directory".to_owned(),
            ));
        }

        // In-progress state is per worktree; shared repository-format state lives below the
        // common directory. A bisect session (`BISECT_*` and `refs/bisect/*`) is a supported
        // ongoing state: git2 commands must keep working during it, exactly like Git.
        for state in [
            "CHERRY_PICK_HEAD",
            "MERGE_HEAD",
            "REVERT_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
        ] {
            if mode == ValidationMode::Mutation && git_dir.join(state).exists() {
                return Err(Error::UnsupportedRepository(format!(
                    "an in-progress Git operation ({state}) must be completed or aborted first; \
                     stage resolutions with `git2 add <path>` and continue with the tool that \
                     started it, or abort it to restore the previous state"
                )));
            }
        }
        if common_dir
            .join("objects")
            .join("info")
            .join("alternates")
            .exists()
        {
            return Err(Error::UnsupportedRepository(
                "alternate object databases are not supported".to_owned(),
            ));
        }
        crate::shallow::read_shallow_file(&common_dir, format)?;
        let config = inner.config_snapshot();
        let ref_storage = match config.string("extensions.refstorage") {
            None => RefStorage::Files,
            Some(value) if value.eq_ignore_ascii_case(b"files") => RefStorage::Files,
            Some(value) if value.eq_ignore_ascii_case(b"reftable") => RefStorage::Reftable,
            Some(value) => {
                return Err(Error::UnsupportedRepository(format!(
                    "extensions.refStorage = {:?} is not supported (expected files or reftable)",
                    String::from_utf8_lossy(value.as_ref())
                )));
            }
        };
        if ref_storage == RefStorage::Reftable {
            let stack = crate::reftable::read_stack_scoped(&git_dir, &common_dir)?;
            if !stack.tables.is_empty() && stack.format != format {
                return Err(Error::UnsupportedRepository(format!(
                    "the reftable stack uses the {} object format but the repository uses {format}",
                    stack.format
                )));
            }
        } else if common_dir.join("reftable").exists() {
            return Err(Error::UnsupportedRepository(
                "a reftable directory exists but extensions.refStorage is not reftable".to_owned(),
            ));
        }
        if has_promisor_pack(&common_dir)?
            || has_promisor_remote(&config, &inner)
            || config.string("extensions.partialClone").is_some()
        {
            return Err(Error::UnsupportedRepository(
                "partial clones are not supported: recovery retention requires every reachable Git object to be present locally, which a promisor pack or remote cannot guarantee"
                    .to_owned(),
            ));
        }

        let layout = GitLayout::new(git_dir.clone(), common_dir.clone());
        let metadata = layout.meta_root()?;
        let mut unmerged = false;
        if let Some(index_bytes) = read_metadata(&metadata, b"index", MAX_CAS_BYTES)? {
            let index = decode_index_in(&index_bytes, format)?;
            validate_index_with(&index, mode == ValidationMode::ReadOnly)?;
            if index.is_sparse() {
                // A sparse index is only meaningful with cone mode and its sparse-directory
                // entries must name trees that are present locally.
                if !crate::sparse::cone_mode(&config) {
                    return Err(Error::UnsupportedRepository(
                        "a sparse index requires cone mode (`core.sparseCheckout` and \
                         `core.sparseCheckoutCone`)"
                            .to_owned(),
                    ));
                }
                let ignore_case = config.boolean("core.ignoreCase").unwrap_or(false);
                let patterns = crate::sparse::SparsePatterns::load(&git_dir, ignore_case)?;
                let objects = ObjectStore::open(&git_dir)?;
                let mut reader = objects.bounded_reader(retention::MAX_OBJECT_BYTES)?;
                for entry in index.entries() {
                    if entry.mode.is_sparse() {
                        let path = entry.path(&index);
                        let tree = reader.read(GitOid::from_raw(entry.id.as_slice(), format)?)?;
                        if tree.kind != ObjectKind::Tree {
                            return Err(Error::CorruptObject(format!(
                                "sparse index entry {} does not name a tree",
                                BString::from(path.to_vec())
                            )));
                        }
                        if !patterns.as_ref().is_some_and(|patterns| {
                            patterns.is_outside_dir(path[..path.len() - 1].as_bstr())
                        }) {
                            return Err(Error::UnsupportedRepository(format!(
                                "sparse index entry {} is not outside the sparse-checkout cone",
                                BString::from(path.to_vec())
                            )));
                        }
                    }
                }
            }
            unmerged = index.entries().iter().any(|entry| entry.stage_raw() != 0);
        }

        Ok((
            Self {
                inner,
                git_dir,
                common_dir,
                workdir,
                format,
                ref_storage,
                filter_policy_override: None,
            },
            unmerged,
        ))
    }

    /// Override the configured `git2.runFilters` policy for this repository handle.
    pub fn set_filter_policy(&mut self, policy: Option<crate::filter::FilterPolicy>) {
        self.filter_policy_override = policy;
    }

    /// Resolve the effective [`crate::filter::FilterPolicy`] from any explicit override or `git2.runFilters`.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository configures an unrecognized `git2.runFilters` value.
    pub fn effective_filter_policy(&self) -> Result<crate::filter::FilterPolicy> {
        match self.filter_policy_override {
            Some(policy) => Ok(policy),
            None => crate::filter::FilterPolicy::from_repo_config(self),
        }
    }

    /// Return this repository's Git object format.
    #[must_use]
    pub fn object_format(&self) -> ObjectFormat {
        self.format
    }

    /// Return the reference backend this repository uses.
    #[must_use]
    pub fn ref_storage(&self) -> RefStorage {
        self.ref_storage
    }

    /// Read the current `HEAD` bytes as a files-backend repository would store them.
    ///
    /// # Errors
    ///
    /// Returns an error if the reftable stack cannot be read or `HEAD` is missing.
    pub(crate) fn logical_head_bytes(&self) -> Result<BString> {
        match self.ref_storage {
            RefStorage::Files => read_metadata(&self.meta_root()?, b"HEAD", MAX_FIELD_BYTES)?
                .map(BString::from)
                .ok_or_else(|| Error::UnsupportedRepository("Git HEAD is missing".to_owned())),
            RefStorage::Reftable => {
                let stack = crate::reftable::read_stack_scoped(&self.git_dir, &self.common_dir)?;
                crate::reftable::synthesize_head(&stack)
                    .ok_or_else(|| Error::UnsupportedRepository("Git HEAD is missing".to_owned()))
            }
        }
    }

    /// Read a logical metadata file (`HEAD`, `refs/...`, `logs/...`, or `packed-refs`) through the
    /// repository's reference backend.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata cannot be read or the reftable stack is corrupt.
    pub(crate) fn logical_metadata(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
        if self.ref_storage == RefStorage::Files {
            let root = self.meta_root()?;
            let kind = match root.entry_kind(path) {
                Ok(kind) => kind,
                Err(Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            // Directories and missing parents mean this logical ref/log path does not exist.
            if !matches!(
                kind,
                Some(PathEntryKind::Regular | PathEntryKind::Executable)
            ) {
                return Ok(None);
            }
            return read_metadata(&root, path, MAX_CAS_BYTES);
        }
        let stack = crate::reftable::read_stack_scoped(&self.git_dir, &self.common_dir)?;
        if path == b"HEAD" {
            return Ok(crate::reftable::synthesize_head(&stack).map(|bytes| bytes.to_vec()));
        }
        if path == b"packed-refs" {
            return Ok(None);
        }
        if let Some(refname) = path.strip_prefix(b"logs/") {
            return Ok(crate::reftable::synthesize_log(&stack, refname).map(|bytes| bytes.to_vec()));
        }
        if path.starts_with(b"refs/") || crate::refs::is_pseudo_ref(path) {
            return Ok(stack
                .refs
                .get(path)
                .map(|value| crate::reftable::synthesize_ref_value(value).to_vec()));
        }
        read_metadata(&self.meta_root()?, path, MAX_CAS_BYTES)
    }

    /// Build a refs-only [`View`] for read-only callers that previously read `.git` directly.
    ///
    /// # Errors
    ///
    /// Returns an error if `HEAD` or refs cannot be read.
    pub(crate) fn live_ref_view(&self) -> Result<View> {
        let (head, refs) = match self.ref_storage {
            RefStorage::Files => {
                let head = read_metadata(&self.meta_root()?, b"HEAD", MAX_FIELD_BYTES)?
                    .ok_or_else(|| {
                        Error::UnsupportedRepository("Git HEAD is missing".to_owned())
                    })?;
                (
                    BString::from(head),
                    capture_refs(&self.layout(), RefStorage::Files)?,
                )
            }
            RefStorage::Reftable => {
                let stack = crate::reftable::read_stack_scoped(&self.git_dir, &self.common_dir)?;
                (
                    crate::reftable::synthesize_head(&stack).ok_or_else(|| {
                        Error::UnsupportedRepository("Git HEAD is missing".to_owned())
                    })?,
                    crate::reftable::synthesize_refs(&stack),
                )
            }
        };
        Ok(View {
            head,
            refs,
            index: None,
            files: Vec::new(),
            retained_objects: Vec::new(),
            object_format: self.format,
            ref_storage: self.ref_storage,
            shallow_oids: Vec::new(),
            conflict_pseudo: Vec::new(),
        })
    }

    /// Refuse to restore a view captured under a different reference backend.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedRepository`] when the view's backend differs from this
    /// repository's backend.
    pub(crate) fn ensure_view_ref_storage(&self, view: &View) -> Result<()> {
        if view.ref_storage != self.ref_storage {
            return Err(Error::UnsupportedRepository(format!(
                "cannot restore a {:?} reference view into a {:?} repository; \
                 `git refs migrate` changed the reference backend",
                view.ref_storage, self.ref_storage
            )));
        }
        Ok(())
    }
    /// Return the Git metadata directory.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Return the root of the working tree.
    #[must_use]
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Return the shared Git common directory (`$GIT_COMMON_DIR`).
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Return this repository's directory layout.
    #[must_use]
    pub(crate) fn layout(&self) -> GitLayout {
        GitLayout::new(self.git_dir.clone(), self.common_dir.clone())
    }

    /// Return the sorted shallow graft OIDs from `<common_dir>/shallow` (empty if unshallow).
    pub(crate) fn shallow_oids(&self) -> Result<Vec<GitOid>> {
        Ok(
            crate::shallow::read_shallow_file(&self.common_dir, self.format)?
                .map(|(_, oids)| oids)
                .unwrap_or_default(),
        )
    }

    /// Return the shallow graft OIDs as a lookup set for commit parent traversal.
    pub(crate) fn shallow_set(&self) -> Result<BTreeSet<GitOid>> {
        crate::shallow::read_shallow_set(&self.common_dir, self.format)
    }

    /// Open a checked Git-metadata root that resolves shared paths in the common directory.
    pub(crate) fn meta_root(&self) -> Result<CheckedRoot> {
        self.layout().meta_root()
    }

    /// Capture the repository's complete supported local state and establish its recovery store.
    ///
    /// # Errors
    ///
    /// Returns an error before creating the recovery store if any eligible file is unsupported or
    /// exceeds the configured per-file limit. I/O or concurrent repository changes can also fail
    /// the capture.
    pub fn adopt(&self, options: AdoptOptions) -> Result<Adoption> {
        if RecoveryStore::exists(&self.git_dir)? {
            // Surface failures such as legacy format or unsafe permissions, rather
            // than asking the user to start over without knowing what exists.
            RecoveryStore::open(&self.git_dir)?
                .with_format(self.format)
                .head()?;
            return Err(Error::UnsupportedRepository(
                "this repository already has a git2 recovery store".to_owned(),
            ));
        }
        let options = options.validate()?;
        // Validate every eligible path before the sidecar exists, so refusals leave no
        // new bytes. Content is not read twice: the streaming capture below hashes and
        // stores it in one pass.
        let _validation = self.capture_draft_strict(options, CaptureSink::Validate)?;
        let store = RecoveryStore::initialize(&self.git_dir, options)?;
        let _lock = store.try_lock()?;
        let empty_known = BTreeSet::new();
        let draft = self.capture_draft_strict(options, CaptureSink::Store(&store))?;
        let persisted = self.persist_draft(&store, draft, &empty_known)?;
        let operation = Operation {
            parent: None,
            before: persisted.view_id,
            after: persisted.view_id,
            kind: OperationKind::Adopt,
            timestamp_seconds: current_timestamp_seconds(),
            message: None,
        };
        let operation_id = store.put_operation(&operation)?;
        store.set_head(operation_id)?;
        Ok(Adoption {
            operation_id,
            view_id: persisted.view_id,
            file_count: persisted.file_count,
            content_bytes: persisted.content_bytes,
        })
    }

    /// Import a new immutable view if ordinary Git changed an adopted repository.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository has not been adopted, another writer holds the recovery
    /// lock, or the new state cannot be captured and persisted safely.
    pub fn import_external_changes(&self) -> Result<ExternalImport> {
        let store = RecoveryStore::open(&self.git_dir)?.with_format(self.format);
        let lock = store.try_lock()?;
        self.record_view_locked(&store, &lock, OperationKind::ExternalGit)
    }

    pub(crate) fn import_external_changes_locked(
        &self,
        store: &RecoveryStore,
        lock: &RecoveryLock,
    ) -> Result<ExternalImport> {
        self.record_view_locked(store, lock, OperationKind::ExternalGit)
    }

    pub(crate) fn record_watch_checkpoint_locked(
        &self,
        store: &RecoveryStore,
        lock: &RecoveryLock,
    ) -> Result<ExternalImport> {
        self.record_view_locked(store, lock, OperationKind::Watch)
    }

    /// Record an explicit checkpoint in an adopted repository.
    ///
    /// # Errors
    ///
    /// Returns an error if a complete object graph cannot be captured, the store is
    /// unavailable, or another git2 process holds the lock.
    pub fn checkpoint(&self) -> Result<ExternalImport> {
        self.checkpoint_with_options(None, None, false)
    }

    /// Record an explicit checkpoint with an optional human or script label.
    ///
    /// When `message` is `None`, an unchanged repository reuses the current operation and
    /// view without appending history. When `message` is `Some(label)`, a new labeled
    /// `git2:checkpoint` operation is always recorded so explicit labels are never dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if `message` is empty, whitespace-only, contains NUL bytes, or exceeds
    /// the label limit, or if the repository is unadopted, has a pending transaction, cannot be
    /// captured safely, or another `git2` writer holds the lock.
    pub fn checkpoint_with_message(&self, message: Option<&[u8]>) -> Result<ExternalImport> {
        self.checkpoint_with_options(message, None, false)
    }

    /// Record an explicit checkpoint with an optional label and/or named session tag.
    ///
    /// Validation of `message`, `tag`, and existing-tag collisions completes before any
    /// operation is appended so refusals leave `.git/git2/` untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if `message` or `tag` is invalid, `tag` already exists without
    /// `force_tag`, the repository is unadopted or has a pending transaction, capture fails,
    /// or another `git2` writer holds the lock.
    pub fn checkpoint_with_options(
        &self,
        message: Option<&[u8]>,
        tag: Option<&str>,
        force_tag: bool,
    ) -> Result<ExternalImport> {
        let label = match message {
            Some(bytes) => {
                validate_operation_message(bytes)?;
                Some(BString::from(bytes))
            }
            None => None,
        };
        if let Some(name) = tag {
            crate::recovery::validate_tag_name(name)?;
        }
        if !RecoveryStore::exists(&self.git_dir)? {
            return Err(Error::UnsupportedRepository(
                "run `git2 adopt` before saving a checkpoint".to_owned(),
            ));
        }
        let store = RecoveryStore::open(&self.git_dir)?.with_format(self.format);
        let lock = store.try_lock()?;
        if store.has_pending()? {
            return Err(Error::PendingTransaction(Box::new(PendingDetails {
                message: "a pending transaction exists; recover it before recording new history"
                    .to_owned(),
                tx_id: None,
                phase: None,
                before_view: None,
                conflict_state: false,
            })));
        }
        if let Some(name) = tag
            && !force_tag
            && store.read_tag(name)?.is_some()
        {
            return Err(Error::UnsupportedRepository(format!(
                "checkpoint tag {name:?} already exists; pass `--force` to overwrite"
            )));
        }
        let outcome = if let Some(label) = label {
            self.record_labeled_checkpoint_locked(&store, &lock, label)?
        } else {
            self.record_view_locked(
                &store,
                &lock,
                OperationKind::Git2(BString::from("checkpoint")),
            )?
        };
        if let Some(name) = tag {
            store.write_tag(name, outcome.view_id, force_tag)?;
        }
        Ok(outcome)
    }

    fn record_labeled_checkpoint_locked(
        &self,
        store: &RecoveryStore,
        _lock: &RecoveryLock,
        label: BString,
    ) -> Result<ExternalImport> {
        if store.has_pending()? {
            return Err(Error::PendingTransaction(Box::new(PendingDetails {
                message: "a pending transaction exists; recover it before recording new history"
                    .to_owned(),
                tx_id: None,
                phase: None,
                before_view: None,
                conflict_state: false,
            })));
        }
        let parent = store.head()?;
        let before = store.current_view()?;
        let before_view = store.read_view(before)?;
        let known = known_cas_for_view(&before_view);
        let draft = self.capture_draft(store.policy()?, CaptureSink::EnsureContent(store))?;
        let persisted = self.persist_draft(store, draft, &known)?;
        let operation = Operation {
            parent: Some(parent),
            before,
            after: persisted.view_id,
            kind: OperationKind::Git2(BString::from("checkpoint")),
            timestamp_seconds: current_timestamp_seconds(),
            message: Some(label),
        };
        let operation_id = store.put_operation(&operation)?;
        store.set_head(operation_id)?;
        Ok(ExternalImport {
            changed: persisted.view_id != before,
            operation_id,
            view_id: persisted.view_id,
            file_count: persisted.file_count,
            content_bytes: persisted.content_bytes,
        })
    }

    fn record_view_locked(
        &self,
        store: &RecoveryStore,
        _lock: &RecoveryLock,
        kind: OperationKind,
    ) -> Result<ExternalImport> {
        if store.has_pending()? {
            return Err(Error::UnsupportedRepository(
                "a pending transaction exists; recover it before recording new history".to_owned(),
            ));
        }
        let parent = store.head()?;
        let before = store.current_view()?;
        let before_view = store.read_view(before)?;
        let known = known_cas_for_view(&before_view);
        let draft = self.capture_draft(store.policy()?, CaptureSink::EnsureContent(store))?;
        let persisted = self.persist_draft(store, draft, &known)?;
        if persisted.view_id == before {
            return Ok(ExternalImport {
                changed: false,
                operation_id: parent,
                view_id: before,
                file_count: persisted.file_count,
                content_bytes: persisted.content_bytes,
            });
        }
        let operation = Operation {
            parent: Some(parent),
            before,
            after: persisted.view_id,
            kind,
            timestamp_seconds: current_timestamp_seconds(),
            message: None,
        };
        let operation_id = store.put_operation(&operation)?;
        store.set_head(operation_id)?;
        Ok(ExternalImport {
            changed: true,
            operation_id,
            view_id: persisted.view_id,
            file_count: persisted.file_count,
            content_bytes: persisted.content_bytes,
        })
    }

    /// Append an immutable operation for the current live view without requiring a change.
    ///
    /// Hook execution uses this to create a durable `git2:pre-hook` / `git2:hooks` snapshot even
    /// when the hook did not touch the repository, so hook mutations always have a nearby
    /// recovery point.
    pub(crate) fn record_operation_for_current_view_locked(
        &self,
        store: &RecoveryStore,
        _lock: &RecoveryLock,
        kind: OperationKind,
    ) -> Result<ExternalImport> {
        if store.has_pending()? {
            return Err(Error::UnsupportedRepository(
                "a pending transaction exists; recover it before recording new history".to_owned(),
            ));
        }
        let parent = store.head()?;
        let before = store.current_view()?;
        let before_view = store.read_view(before)?;
        let known = known_cas_for_view(&before_view);
        let draft = self.capture_draft(store.policy()?, CaptureSink::EnsureContent(store))?;
        let persisted = self.persist_draft(store, draft, &known)?;
        let operation = Operation {
            parent: Some(parent),
            before,
            after: persisted.view_id,
            kind,
            timestamp_seconds: current_timestamp_seconds(),
            message: None,
        };
        let operation_id = store.put_operation(&operation)?;
        store.set_head(operation_id)?;
        Ok(ExternalImport {
            changed: persisted.view_id != before,
            operation_id,
            view_id: persisted.view_id,
            file_count: persisted.file_count,
            content_bytes: persisted.content_bytes,
        })
    }

    /// Append a `git2:hooks` operation for post-success hook mutations, if any.
    ///
    /// Post-commit and post-checkout hooks run after their triggering transaction has
    /// completed and released the recovery lock. Re-acquiring the lock here and recording the
    /// resulting live view keeps those mutations undoable: `git2 undo` can remove the hook
    /// changes before undoing the commit or switch that triggered them. A hook that did not
    /// change the view appends no operation, so a silent hook does not add undo noise.
    ///
    /// # Errors
    ///
    /// Returns an error if a pending transaction exists, the current state cannot be captured
    /// and persisted safely, or the immutable recovery records cannot be written.
    pub(crate) fn record_post_hook_view_locked(
        &self,
        store: &RecoveryStore,
        lock: &RecoveryLock,
    ) -> Result<ExternalImport> {
        self.record_view_locked(store, lock, OperationKind::Git2(BString::from("hooks")))
    }

    pub(crate) fn capture_and_persist_view_with_known(
        &self,
        store: &RecoveryStore,
        known: &BTreeSet<ContentId>,
    ) -> Result<ContentId> {
        let draft = self.capture_draft_for_plan_with_mode(
            store.policy()?,
            CaptureSink::EnsureContent(store),
            false,
        )?;
        Ok(self.persist_draft(store, draft, known)?.view_id)
    }

    /// Capture and persist a view allowing multi-stage unmerged indexes and active conflict
    /// pseudo-files (`git2-view\0\x06`).
    ///
    /// # Errors
    ///
    /// Returns an error if metadata, index, or worktree capture fails or exceeds policy limits.
    pub fn capture_conflict_view(&self, store: &RecoveryStore) -> Result<ContentId> {
        let known = store
            .current_view()
            .and_then(|id| store.read_view(id))
            .map(|view| known_cas_for_view(&view))
            .unwrap_or_default();
        self.capture_conflict_view_with_known(store, &known)
    }

    pub(crate) fn capture_conflict_view_with_known(
        &self,
        store: &RecoveryStore,
        known: &BTreeSet<ContentId>,
    ) -> Result<ContentId> {
        let draft = self.capture_draft_for_plan_with_mode(
            store.policy()?,
            CaptureSink::EnsureContent(store),
            true,
        )?;
        Ok(self.persist_draft(store, draft, known)?.view_id)
    }

    /// Open a repository allowing in-progress conflict markers and multi-stage indexes.
    ///
    /// # Errors
    ///
    /// Returns an error if no repository exists or the repository format is unsupported.
    pub fn discover_allowing_conflicts(path: impl AsRef<Path>) -> Result<Self> {
        Self::discover_allowing_in_progress(path)
    }

    pub(crate) fn import_external_changes_allowing_conflicts(&self) -> Result<Option<ContentId>> {
        let store = RecoveryStore::open(&self.git_dir)?.with_format(self.format);
        let _lock = store.try_lock()?;
        if store.has_pending()? {
            return Err(Error::UnsupportedRepository(
                "a pending transaction exists; reconcile or inspect it with `recover` first"
                    .to_owned(),
            ));
        }
        let parent = store.head()?;
        let current_view = store.current_view()?;
        let known = store
            .read_view(current_view)
            .map(|view| known_cas_for_view(&view))
            .unwrap_or_default();
        let live_view = self.capture_conflict_view_with_known(&store, &known)?;
        if live_view == current_view {
            return Ok(None);
        }
        let operation = Operation {
            parent: Some(parent),
            before: current_view,
            after: live_view,
            kind: OperationKind::ExternalGit,
            timestamp_seconds: current_timestamp_seconds(),
            message: None,
        };
        let op_id = store.put_operation(&operation)?;
        store.set_head(op_id)?;
        Ok(Some(op_id))
    }

    pub(crate) fn capture_and_persist_view(&self, store: &RecoveryStore) -> Result<ContentId> {
        let known = store
            .current_view()
            .and_then(|id| store.read_view(id))
            .map(|view| known_cas_for_view(&view))
            .unwrap_or_default();
        self.capture_and_persist_view_with_known(store, &known)
    }

    /// Compute the canonical [`ContentId`] of the current live repository view without
    /// acquiring the recovery lock or writing to `.git/git2/`.
    pub(crate) fn compute_live_view_readonly(&self, policy: AdoptOptions) -> Result<ContentId> {
        Ok(self.capture_live_view_readonly(policy)?.0)
    }

    /// Compute both the canonical [`ContentId`] and in-memory [`View`] of the current live
    /// repository without acquiring the recovery lock or writing to `.git/git2/`.
    pub(crate) fn capture_live_view_readonly(
        &self,
        policy: AdoptOptions,
    ) -> Result<(ContentId, View)> {
        let draft = self.capture_draft(policy, CaptureSink::Hash)?;
        let (id, view, _, _) = self.compute_draft_view_readonly(&draft)?;
        Ok((id, view))
    }

    pub(crate) fn capture_live_view_readonly_allowing_conflicts(
        &self,
        policy: AdoptOptions,
    ) -> Result<(ContentId, View)> {
        let draft = self.capture_draft_for_plan_with_mode(policy, CaptureSink::Hash, true)?;
        let (id, view, _, _) = self.compute_draft_view_readonly(&draft)?;
        Ok((id, view))
    }

    fn compute_draft_view_readonly(
        &self,
        draft: &ViewDraft,
    ) -> Result<(ContentId, View, usize, u64)> {
        let objects = ObjectStore::from_repository(self.inner.clone())?;
        let shallow_set: BTreeSet<GitOid> = draft.shallow_oids.iter().copied().collect();
        let retained =
            retention::compute_roots_readonly(&objects, draft.roots.iter().copied(), &shallow_set)?;
        let pseudo_ids: Vec<(BString, ContentId)> = draft
            .conflict_pseudo
            .iter()
            .map(|(p, id, _)| (p.clone(), *id))
            .collect();
        check_view_size_for_conflict(
            draft.head.len(),
            &draft.refs,
            draft.index.is_some(),
            draft.files.iter().map(|file| file.path.len()),
            retained.len(),
            draft.format,
            draft.ref_storage,
            draft.shallow_oids.len(),
            &pseudo_ids,
        )?;
        let (view, file_count, content_bytes) = build_candidate_view(draft, retained);
        let id = ContentId::for_bytes(&view.encode()?);
        Ok((id, view, file_count, content_bytes))
    }

    pub(crate) fn global_excludes_file(&self) -> Result<Option<std::path::PathBuf>> {
        let config = self.inner.config_snapshot();
        if let Some(configured) = config.trusted_path("core.excludesFile") {
            let path = configured.map_err(|error| Error::Gix(error.to_string()))?;
            return Ok(Some(path.into_owned()));
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Ok(Some(
                std::path::PathBuf::from(xdg).join("git").join("ignore"),
            ));
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(Some(
                std::path::PathBuf::from(home)
                    .join(".config")
                    .join("git")
                    .join("ignore"),
            ));
        }
        Ok(None)
    }

    pub(crate) fn ignore_case(&self) -> bool {
        self.inner
            .config_snapshot()
            .boolean("core.ignoreCase")
            .unwrap_or(false)
    }

    pub(crate) fn trust_filemode(&self) -> bool {
        self.inner.config_snapshot().boolean("core.filemode") != Some(false)
    }

    /// Capture a draft with optimistic multi-phase consistency checks.
    ///
    /// Cheap Git-metadata fingerprints are read before and after the scan, and every captured
    /// file's stat identity is re-checked afterwards. A changing repository is retried a bounded
    /// number of times before refusing with a clear retry error, so no torn view is persisted.
    fn capture_draft(&self, options: AdoptOptions, sink: CaptureSink<'_>) -> Result<ViewDraft> {
        self.capture_draft_with_locks(options, sink, true, true, false)
    }

    /// Capture for adoption: a tracked path below a symlink is still refused before the sidecar
    /// exists, because adoption must never bless an unverifiable worktree layout.
    fn capture_draft_strict(
        &self,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
    ) -> Result<ViewDraft> {
        self.capture_draft_with_locks(options, sink, true, false, false)
    }

    /// Capture for a mutation plan, whose journal already owns lock attribution and must be able
    /// to leave a durable pending record when it meets a foreign lock.
    fn capture_draft_for_plan_with_mode(
        &self,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
        allow_conflicts: bool,
    ) -> Result<ViewDraft> {
        self.capture_draft_with_locks(options, sink, false, true, allow_conflicts)
    }

    fn capture_draft_with_locks(
        &self,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
        check_locks: bool,
        tolerate_symlink_missing: bool,
        allow_conflicts: bool,
    ) -> Result<ViewDraft> {
        for attempt in 0..consistency::CAPTURE_RETRIES {
            if check_locks && let Err(error) = self.ensure_no_foreign_locks() {
                crate::trace::emit(|| crate::trace::TraceEvent::Lock {
                    event: "foreign_lock_refused",
                    lock_owner: "Foreign",
                    retries: attempt,
                });
                return Err(error);
            }
            let before = self.metadata_fingerprint()?;
            match self.capture_draft_once_with_mode(
                options,
                sink,
                || {},
                tolerate_symlink_missing,
                allow_conflicts,
            ) {
                Ok(draft) => {
                    if check_locks && let Err(error) = self.ensure_no_foreign_locks() {
                        crate::trace::emit(|| crate::trace::TraceEvent::Lock {
                            event: "foreign_lock_refused",
                            lock_owner: "Foreign",
                            retries: attempt,
                        });
                        return Err(error);
                    }
                    if let Some(draft) = draft
                        && before == self.metadata_fingerprint()?
                    {
                        if check_locks {
                            crate::trace::emit(|| crate::trace::TraceEvent::Lock {
                                event: "capture_stable",
                                lock_owner: "Git2",
                                retries: attempt,
                            });
                        }
                        return Ok(draft);
                    }
                    if check_locks {
                        crate::trace::emit(|| crate::trace::TraceEvent::Lock {
                            event: "capture_retry",
                            lock_owner: "None",
                            retries: attempt + 1,
                        });
                    }
                }
                Err(error) if consistency::is_race_error(&error) => {
                    if attempt + 1 == consistency::CAPTURE_RETRIES {
                        return Err(consistency::retry_error());
                    }
                    if check_locks {
                        crate::trace::emit(|| crate::trace::TraceEvent::Lock {
                            event: "capture_retry",
                            lock_owner: "None",
                            retries: attempt + 1,
                        });
                    }
                    continue;
                }
                Err(error) => return Err(error),
            }
            if attempt + 1 == consistency::CAPTURE_RETRIES {
                return Err(consistency::retry_error());
            }
        }
        Err(consistency::retry_error())
    }

    /// Linked worktrees keep shared refs in the common dir, so both directories are checked.
    fn ensure_no_foreign_locks(&self) -> Result<()> {
        consistency::ensure_no_foreign_locks(&self.git_dir)?;
        if self.common_dir() != self.git_dir {
            consistency::ensure_no_foreign_locks(self.common_dir())?;
        }
        Ok(())
    }

    fn metadata_fingerprint(
        &self,
    ) -> Result<(
        consistency::MetadataFingerprint,
        Option<consistency::MetadataFingerprint>,
    )> {
        let common = if self.common_dir() == self.git_dir {
            None
        } else {
            Some(consistency::MetadataFingerprint::capture(
                self.common_dir(),
            )?)
        };
        Ok((
            consistency::MetadataFingerprint::capture(&self.git_dir)?,
            common,
        ))
    }

    /// Decode the live index and expand a sparse index to concrete worktree paths.
    fn capture_index(&self) -> Result<CaptureIndex> {
        let metadata = self.meta_root()?;
        let index_bytes = read_metadata(&metadata, b"index", MAX_CAS_BYTES)?;
        let index = index_bytes
            .as_deref()
            .map(|bytes| decode_index_in(bytes, self.format))
            .transpose()?;
        let expanded = index
            .as_ref()
            .filter(|index| index.is_sparse())
            .map(|index| {
                let objects = ObjectStore::open(&self.git_dir)?;
                let mut reader = objects.bounded_reader(retention::MAX_OBJECT_BYTES)?;
                expand_sparse_index(&mut reader, index)
            })
            .transpose()?;
        Ok((index_bytes, index, expanded))
    }

    /// Capture the eligible live worktree files without needing a valid persisted view.
    ///
    /// This tolerates an in-progress operation and a resolve-undo index, which a full capture
    /// refuses while a conflict is being resolved.
    pub(crate) fn capture_live_files_readonly(
        &self,
        options: AdoptOptions,
    ) -> Result<Vec<FileRecord>> {
        let (_, index, expanded) = self.capture_index()?;
        let expanded_index = expanded.as_ref().or(index.as_ref());
        let mut tracked_paths = BTreeSet::<Vec<u8>>::new();
        if let Some(index) = expanded_index {
            for entry in index.entries() {
                tracked_paths.insert(entry.path(index).to_vec());
            }
        }
        let untracked = self.untracked_paths(expanded_index)?;
        let mut paths = tracked_paths.clone();
        paths.extend(untracked);
        let (files, _, _) =
            self.capture_files(&paths, &tracked_paths, options, CaptureSink::Hash, true)?;
        Ok(files
            .into_iter()
            .map(|file| FileRecord {
                path: file.path,
                kind: file.kind,
                content: file.content,
            })
            .collect())
    }

    /// Check that every eligible live worktree entry can be captured.
    ///
    /// Unlike a full capture this tolerates a resolve-undo index (Git removes it while
    /// completing a merge), but still refuses nested repositories, special files, and
    /// oversized entries before a delegated commit runs.
    pub(crate) fn ensure_worktree_capturable(&self, options: AdoptOptions) -> Result<()> {
        let (_, index, expanded) = self.capture_index()?;
        let expanded_index = expanded.as_ref().or(index.as_ref());
        let mut tracked_paths = BTreeSet::<Vec<u8>>::new();
        if let Some(index) = expanded_index {
            for entry in index.entries() {
                tracked_paths.insert(entry.path(index).to_vec());
            }
        }
        let untracked = self.untracked_paths(expanded_index)?;
        let mut paths = tracked_paths.clone();
        paths.extend(untracked);
        self.capture_files(&paths, &tracked_paths, options, CaptureSink::Validate, true)?;
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn capture_draft_once_with_mode(
        &self,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
        after_capture: impl FnOnce(),
        tolerate_symlink_missing: bool,
        allow_conflicts: bool,
    ) -> Result<Option<ViewDraft>> {
        let head = self.logical_head_bytes()?.to_vec();
        let refs = capture_refs(&self.layout(), self.ref_storage)?;
        let shallow_oids = self.shallow_oids()?;
        let (index_bytes, index, expanded) = self.capture_index()?;
        let raw_conflict_pseudo = if allow_conflicts {
            collect_conflict_pseudo_files(&self.git_dir)?
        } else {
            Vec::new()
        };
        let mut roots =
            retention::roots_with(&head, &refs, index.as_ref(), self.format, allow_conflicts)?;
        let mut conflict_pseudo = Vec::with_capacity(raw_conflict_pseudo.len());
        for (path, bytes) in raw_conflict_pseudo {
            validate_conflict_pseudo_path(path.as_slice())?;
            if matches!(
                path.as_slice(),
                b"MERGE_HEAD" | b"CHERRY_PICK_HEAD" | b"REVERT_HEAD"
            ) {
                for oid in retention::parse_pseudo_head_oids(&bytes, self.format) {
                    roots.push(Root(oid, Some(ObjectKind::Commit)));
                }
            }
            let content_id = ContentId::for_bytes(&bytes);
            conflict_pseudo.push((path, content_id, bytes));
        }
        let expanded_index = expanded.as_ref().or(index.as_ref());

        let mut tracked_paths = BTreeSet::<Vec<u8>>::new();
        if let Some(index) = expanded_index {
            for entry in index.entries() {
                tracked_paths.insert(entry.path(index).to_vec());
            }
        }
        let use_cache = sink.store().is_some()
            && self.inner.config_snapshot().boolean("git2.statCache") != Some(false);
        let cache = use_cache
            .then(|| sink.store().and_then(RecoveryStore::read_stat_cache))
            .flatten();
        // Always query fsmonitor before scanning/capturing so edits made during capture
        // are never missed by the next delta token.
        let pre_delta = if use_cache {
            Some(fsmonitor::query_fsmonitor_with_source(
                self,
                cache.as_ref().and_then(StatCache::fsmonitor_source),
                cache.as_ref().and_then(StatCache::fsmonitor_token),
            ))
        } else {
            None
        };

        let (files, stat_cache) = if let (
            true,
            Some(prev_cache),
            Some(FsMonitorDelta::Changed {
                source,
                new_token,
                changed_paths,
            }),
            Some(store),
        ) =
            (use_cache, cache.as_ref(), pre_delta.as_ref(), sink.store())
            && let Some((accel_files, mut accel_cache, accel_fingerprints)) = self
                .try_capture_accelerated(
                    prev_cache,
                    source,
                    changed_paths,
                    &tracked_paths,
                    index_bytes.as_deref(),
                    expanded_index,
                    options,
                    sink,
                    store,
                    tolerate_symlink_missing,
                )? {
            after_capture();
            if !consistency::fingerprints_match(
                &self.workdir,
                &accel_fingerprints,
                options.max_file_bytes,
            )? {
                return Ok(None);
            }
            let post_delta = fsmonitor::query_fsmonitor_with_source(
                self,
                Some(source.as_bstr()),
                Some(new_token.as_bstr()),
            );
            let final_token = match post_delta {
                FsMonitorDelta::Changed {
                    source: post_src,
                    new_token: post_tok,
                    changed_paths: post_changed,
                } if post_src == *source && post_changed.is_empty() => post_tok,
                _ => return Ok(None),
            };
            accel_cache.set_fsmonitor_state(Some(source.clone()), Some(final_token));
            fsmonitor::record_accelerated_capture();
            (accel_files, Some(accel_cache))
        } else {
            let Some((full_files, full_cache)) = self.capture_full_scan_once(
                expanded_index,
                &tracked_paths,
                options,
                sink,
                after_capture,
                tolerate_symlink_missing,
                pre_delta.as_ref(),
            )?
            else {
                return Ok(None);
            };
            (full_files, full_cache)
        };

        let pseudo_ids: Vec<(BString, ContentId)> = conflict_pseudo
            .iter()
            .map(|(p, id, _)| (p.clone(), *id))
            .collect();
        check_view_size_for_conflict(
            head.len(),
            &refs,
            index_bytes.is_some(),
            files.iter().map(|file| file.path.len()),
            0,
            self.format,
            self.ref_storage,
            shallow_oids.len(),
            &pseudo_ids,
        )?;
        Ok(Some(ViewDraft {
            head: head.into(),
            refs,
            index: index_bytes,
            files,
            roots,
            stat_cache,
            format: self.format,
            ref_storage: self.ref_storage,
            shallow_oids,
            conflict_pseudo,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_full_scan_once(
        &self,
        expanded_index: Option<&gix::index::State>,
        tracked_paths: &BTreeSet<Vec<u8>>,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
        after_capture: impl FnOnce(),
        tolerate_symlink_missing: bool,
        pre_delta: Option<&FsMonitorDelta>,
    ) -> Result<Option<(Vec<FileDraft>, Option<StatCache>)>> {
        let untracked = self.untracked_paths(expanded_index)?;
        let mut paths = tracked_paths.clone();
        paths.extend(untracked.iter().cloned());

        let (files, mut stat_cache, entry_fingerprints) = self.capture_files(
            &paths,
            tracked_paths,
            options,
            sink,
            tolerate_symlink_missing,
        )?;
        after_capture();
        if untracked != self.untracked_paths(expanded_index)?
            || !consistency::fingerprints_match(
                &self.workdir,
                &entry_fingerprints,
                options.max_file_bytes,
            )?
        {
            return Ok(None);
        }
        if let (
            Some(cache),
            Some(
                FsMonitorDelta::FullScan {
                    source: Some(src),
                    new_token: Some(tok),
                }
                | FsMonitorDelta::Changed {
                    source: src,
                    new_token: tok,
                    ..
                },
            ),
        ) = (&mut stat_cache, pre_delta)
        {
            cache.set_fsmonitor_state(Some(src.clone()), Some(tok.clone()));
        }
        Ok(Some((files, stat_cache)))
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn try_capture_accelerated(
        &self,
        prev_cache: &StatCache,
        source: &BString,
        changed_paths: &[BString],
        tracked_paths: &BTreeSet<Vec<u8>>,
        index_bytes: Option<&[u8]>,
        expanded_index: Option<&gix::index::State>,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
        store: &RecoveryStore,
        tolerate_symlink_missing: bool,
    ) -> Result<Option<AcceleratedFiles>> {
        if prev_cache.fsmonitor_source() != Some(source.as_bstr()) {
            return Ok(None);
        }
        let Some(cached_view_id) = prev_cache.view_id() else {
            return Ok(None);
        };
        if store.current_view().ok() != Some(cached_view_id) {
            return Ok(None);
        }
        let Ok(base_view) = store.read_view(cached_view_id) else {
            return Ok(None);
        };
        let live_index_id = index_bytes.map(ContentId::for_bytes);
        if base_view.index != live_index_id {
            return Ok(None);
        }
        for path in changed_paths {
            if fsmonitor::is_fsmonitor_metadata_path(path.as_slice()) {
                return Ok(None);
            }
        }

        let changed_set: BTreeSet<&[u8]> = changed_paths.iter().map(|p| p.as_slice()).collect();
        let mut base_files_map: BTreeMap<&[u8], &FileRecord> = BTreeMap::new();
        let mut recheck_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
        for p in changed_paths {
            recheck_paths.insert(p.to_vec());
        }
        for tracked in tracked_paths {
            if !base_view
                .files
                .iter()
                .any(|f| f.path.as_slice() == tracked.as_slice())
            {
                recheck_paths.insert(tracked.clone());
            }
        }

        let mut merged_files: BTreeMap<BString, FileDraft> = BTreeMap::new();
        let mut refreshed = StatCache::new();
        let mut recheck_fingerprints = Vec::new();

        for file in &base_view.files {
            base_files_map.insert(file.path.as_slice(), file);
            if file.kind == FileKind::Symlink {
                recheck_paths.insert(file.path.to_vec());
                continue;
            }
            if changed_set.contains(file.path.as_slice()) {
                continue;
            }
            let Some(stat_entry) = prev_cache.get_entry(file.path.as_slice()) else {
                recheck_paths.insert(file.path.to_vec());
                continue;
            };
            if stat_entry.content != file.content
                || stat_entry.stat.mtime_sec >= prev_cache.written_at_sec()
            {
                recheck_paths.insert(file.path.to_vec());
                continue;
            }
            if !store.has_content(file.content).unwrap_or(false) {
                return Ok(None);
            }
            refreshed.insert(&file.path, stat_entry.stat, file.content);
            merged_files.insert(
                file.path.clone(),
                FileDraft {
                    path: file.path.clone(),
                    kind: file.kind,
                    content: file.content,
                    bytes: None,
                    length: stat_entry.stat.size,
                },
            );
        }

        if recheck_paths.is_empty() {
            return Ok(Some((
                merged_files.into_values().collect(),
                refreshed,
                recheck_fingerprints,
            )));
        }

        let root = CheckedRoot::open(&self.workdir)?;
        let gitlinks = crate::restore::gitlink_set(expanded_index);
        for path in &recheck_paths {
            if !tracked_paths.contains(path)
                && !base_files_map.contains_key(path.as_slice())
                && gitlinks.iter().any(|g| {
                    path.as_slice() == g.as_slice()
                        || (path.len() > g.len()
                            && path.starts_with(g.as_slice())
                            && path[g.len()] == b'/')
                })
            {
                return Ok(None);
            }
            let draft_path = BString::from(path.as_slice());
            if let Ok(Some(PathEntryKind::Directory)) = root.entry_kind(path) {
                return Ok(None);
            }
            let capture = match root.classify_entry(path, options.max_file_bytes) {
                Ok(capture) => capture,
                Err(Error::Io(error))
                    if tracked_paths.contains(path)
                        && error.kind() == std::io::ErrorKind::NotADirectory =>
                {
                    None
                }
                Err(Error::UnsupportedRepository(message))
                    if tolerate_symlink_missing
                        && tracked_paths.contains(path)
                        && message.contains("crosses a symlink") =>
                {
                    None
                }
                Err(Error::UnsupportedRepository(_))
                    if tracked_paths.contains(path)
                        && matches!(root.entry_kind(path)?, Some(PathEntryKind::Directory)) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            let Some(capture) = capture else {
                if !tracked_paths.contains(path) && !base_files_map.contains_key(path.as_slice()) {
                    // Absent untracked path: ensure we record Missing fingerprint only if needed.
                    recheck_fingerprints.push((draft_path, EntryFingerprint::Missing));
                } else {
                    recheck_fingerprints.push((draft_path, EntryFingerprint::Missing));
                }
                continue;
            };
            let fingerprint = EntryFingerprint::from_capture(&capture);
            match capture {
                EntryCapture::Symlink(target) => {
                    if changed_set.contains(path.as_slice()) {
                        return Ok(None);
                    }
                    let content = ContentId::for_bytes(&target);
                    let length = target.len() as u64;
                    merged_files.insert(
                        draft_path.clone(),
                        FileDraft {
                            path: draft_path.clone(),
                            kind: FileKind::Symlink,
                            content,
                            bytes: Some(target),
                            length,
                        },
                    );
                    recheck_fingerprints.push((draft_path, fingerprint));
                }
                EntryCapture::Regular(stamp) => {
                    if !tracked_paths.contains(path)
                        && !base_files_map.contains_key(path.as_slice())
                    {
                        match self.is_untracked_ignored_fast(&root, path, options.max_file_bytes) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(_) => return Ok(None),
                        }
                    }
                    let content = match sink {
                        CaptureSink::Validate => ContentId::for_bytes(b""),
                        CaptureSink::Hash => {
                            root.hash_regular(path, &stamp, options.max_file_bytes)?
                        }
                        CaptureSink::EnsureContent(store) => {
                            let id = root.hash_regular(path, &stamp, options.max_file_bytes)?;
                            if !store.has_content(id)? {
                                root.capture_regular_into_cas(
                                    path,
                                    &stamp,
                                    options.max_file_bytes,
                                    store,
                                )?;
                            }
                            id
                        }
                        CaptureSink::Store(store) => root.capture_regular_into_cas(
                            path,
                            &stamp,
                            options.max_file_bytes,
                            store,
                        )?,
                    };
                    refreshed.insert(&draft_path, stamp.stat, content);
                    merged_files.insert(
                        draft_path.clone(),
                        FileDraft {
                            path: draft_path.clone(),
                            kind: stamp.kind,
                            content,
                            bytes: None,
                            length: stamp.stat.size,
                        },
                    );
                    recheck_fingerprints.push((draft_path, fingerprint));
                }
            }
        }

        Ok(Some((
            merged_files.into_values().collect(),
            refreshed,
            recheck_fingerprints,
        )))
    }

    fn is_untracked_ignored_fast(
        &self,
        root: &CheckedRoot,
        path: &[u8],
        max_file_bytes: u64,
    ) -> Result<bool> {
        let excludes_file = self
            .inner
            .config_snapshot()
            .path("core.excludesFile")
            .and_then(|p| {
                p.interpolate(gix::config::path::interpolate::Context::default())
                    .ok()
                    .map(std::borrow::Cow::into_owned)
            });
        let mut buf = Vec::new();
        let mut search = gix::ignore::Search::from_git_dir(
            &self.git_dir,
            excludes_file,
            &mut buf,
            gix::ignore::search::Ignore::default(),
        )?;
        let case = if self.ignore_case() {
            gix::ignore::glob::pattern::Case::Fold
        } else {
            gix::ignore::glob::pattern::Case::Sensitive
        };
        let mut dirs: Vec<&[u8]> = vec![b""];
        for (idx, &b) in path.iter().enumerate() {
            if b == b'/' {
                dirs.push(&path[..idx]);
            }
        }
        for dir in dirs {
            let rel_gitignore = if dir.is_empty() {
                Vec::from(b".gitignore".as_slice())
            } else {
                let mut v = Vec::with_capacity(dir.len() + 11);
                v.extend_from_slice(dir);
                v.extend_from_slice(b"/.gitignore");
                v
            };
            if let Some(kind) = root.entry_kind(&rel_gitignore)? {
                if !matches!(kind, PathEntryKind::Regular | PathEntryKind::Executable) {
                    return Err(Error::UnsupportedRepository(
                        "non-regular gitignore".to_owned(),
                    ));
                }
                if let Some(captured) = root.read_entry(&rel_gitignore, max_file_bytes)? {
                    let source = self.workdir.join(OsStr::from_bytes(&rel_gitignore));
                    search.add_patterns_buffer(
                        &captured.bytes,
                        source,
                        Some(&self.workdir),
                        gix::ignore::search::Ignore::default(),
                    );
                }
            }
        }
        for (idx, &b) in path.iter().enumerate() {
            if b == b'/'
                && search
                    .pattern_matching_relative_path(BStr::new(&path[..idx]), Some(true), case)
                    .is_some_and(|m| !m.pattern.is_negative())
            {
                return Ok(true);
            }
        }
        Ok(search
            .pattern_matching_relative_path(BStr::new(path), Some(false), case)
            .is_some_and(|m| !m.pattern.is_negative()))
    }

    /// Classify and hash all eligible worktree paths, consulting and refreshing the stat cache.
    #[allow(clippy::too_many_lines)]
    fn capture_files(
        &self,
        paths: &BTreeSet<Vec<u8>>,
        tracked_paths: &BTreeSet<Vec<u8>>,
        options: AdoptOptions,
        sink: CaptureSink<'_>,
        tolerate_symlink_missing: bool,
    ) -> Result<CapturedFiles> {
        let use_cache = sink.store().is_some()
            && self.inner.config_snapshot().boolean("git2.statCache") != Some(false);
        let cache = use_cache
            .then(|| sink.store().and_then(RecoveryStore::read_stat_cache))
            .flatten();
        let mut refreshed = use_cache.then(StatCache::new);
        let root = CheckedRoot::open(&self.workdir)?;
        let mut files = Vec::with_capacity(paths.len());
        let mut entry_fingerprints = Vec::with_capacity(paths.len());
        for path in paths {
            // Capture the disk kind rather than the staged mode. Missing paths also
            // participate in the final comparison, including a tracked file replaced by a directory.
            let draft_path = BString::from(path.as_slice());
            let capture = match root.classify_entry(path, options.max_file_bytes) {
                Ok(capture) => capture,
                Err(Error::Io(error))
                    if tracked_paths.contains(path)
                        && error.kind() == std::io::ErrorKind::NotADirectory =>
                {
                    None
                }
                // A tracked path below a symlinked directory is absent from the worktree exactly
                // as Git reports it; the symlink itself is captured as an untracked entry.
                Err(Error::UnsupportedRepository(message))
                    if tolerate_symlink_missing
                        && tracked_paths.contains(path)
                        && message.contains("crosses a symlink") =>
                {
                    None
                }
                Err(Error::UnsupportedRepository(_))
                    if tracked_paths.contains(path)
                        && matches!(root.entry_kind(path)?, Some(PathEntryKind::Directory)) =>
                {
                    None
                }
                Err(error) => {
                    return Err(error);
                }
            };
            let Some(capture) = capture else {
                entry_fingerprints.push((draft_path, EntryFingerprint::Missing));
                continue;
            };
            let fingerprint = EntryFingerprint::from_capture(&capture);
            match capture {
                EntryCapture::Symlink(target) => {
                    let content = ContentId::for_bytes(&target);
                    let length = target.len() as u64;
                    files.push(FileDraft {
                        path: draft_path.clone(),
                        kind: FileKind::Symlink,
                        content,
                        bytes: Some(target),
                        length,
                    });
                    entry_fingerprints.push((draft_path, fingerprint));
                }
                EntryCapture::Regular(stamp) => {
                    let cached = cache
                        .as_ref()
                        .and_then(|entries| entries.lookup(path, &stamp.stat))
                        .filter(|id| {
                            sink.store()
                                .is_some_and(|store| store.has_content(*id).unwrap_or(false))
                        });
                    let content = match cached {
                        Some(id) => id,
                        None => match sink {
                            CaptureSink::Validate => ContentId::for_bytes(b""),
                            CaptureSink::Hash => {
                                root.hash_regular(path, &stamp, options.max_file_bytes)?
                            }
                            CaptureSink::EnsureContent(store) => {
                                let id = root.hash_regular(path, &stamp, options.max_file_bytes)?;
                                if !store.has_content(id)? {
                                    root.capture_regular_into_cas(
                                        path,
                                        &stamp,
                                        options.max_file_bytes,
                                        store,
                                    )?;
                                }
                                id
                            }
                            CaptureSink::Store(store) => root.capture_regular_into_cas(
                                path,
                                &stamp,
                                options.max_file_bytes,
                                store,
                            )?,
                        },
                    };
                    if let Some(entries) = &mut refreshed {
                        entries.insert(&draft_path, stamp.stat, content);
                    }
                    files.push(FileDraft {
                        path: draft_path.clone(),
                        kind: stamp.kind,
                        content,
                        bytes: None,
                        length: stamp.stat.size,
                    });
                    entry_fingerprints.push((draft_path, fingerprint));
                }
            }
        }
        Ok((files, refreshed, entry_fingerprints))
    }

    fn persist_draft(
        &self,
        store: &RecoveryStore,
        mut draft: ViewDraft,
        known_cas: &BTreeSet<ContentId>,
    ) -> Result<PersistedDraft> {
        let stat_cache = draft.stat_cache.take();
        let objects = ObjectStore::from_repository(self.inner.clone())?;
        let shallow_set: BTreeSet<GitOid> = draft.shallow_oids.iter().copied().collect();
        let retained = retention::retain_roots_with_known(
            store,
            &objects,
            draft.roots.iter().copied(),
            &shallow_set,
            known_cas,
        )?;
        let pseudo_ids: Vec<(BString, ContentId)> = draft
            .conflict_pseudo
            .iter()
            .map(|(p, id, _)| (p.clone(), *id))
            .collect();
        check_view_size_for_conflict(
            draft.head.len(),
            &draft.refs,
            draft.index.is_some(),
            draft.files.iter().map(|file| file.path.len()),
            retained.len(),
            draft.format,
            draft.ref_storage,
            draft.shallow_oids.len(),
            &pseudo_ids,
        )?;
        let persisted = persist_draft(store, draft, retained, known_cas)?;
        if let Some(mut cache) = stat_cache {
            cache.set_view_id(Some(persisted.view_id));
            store.write_stat_cache(&cache)?;
        }
        Ok(persisted)
    }

    /// Enumerate non-ignored untracked worktree paths with a checked directory walk.
    ///
    /// The walk applies repository ignore rules but never runs content conversion or
    /// configured executable filters. Nested repositories and special entries are
    /// ineligible rather than silently skipped.
    ///
    /// # Errors
    ///
    /// Returns an error if the walk fails or an eligible untracked entry is a nested
    /// repository or a special entry such as a FIFO, socket, or device.
    fn untracked_paths(&self, index: Option<&gix::index::State>) -> Result<Vec<Vec<u8>>> {
        let empty_index = gix::index::State::new(self.inner.object_hash());
        let expanded;
        let index = match index {
            Some(index) if index.is_sparse() => {
                expanded = expand_index_from_git_dir(&self.git_dir, index)?;
                &expanded
            }
            Some(index) => index,
            None => &empty_index,
        };
        // The skip-worktree bit must not hide untracked siblings: Git's directory walk still
        // descends into (and cleans) an excluded or skip-worktree directory when it contains
        // entries the index does not track.
        let mut walk_index = index.clone();
        if walk_index.entries().iter().any(|entry| {
            entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        }) {
            for entry in walk_index.entries_mut() {
                entry.flags.remove(gix::index::entry::Flags::SKIP_WORKTREE);
            }
        }
        let index = &walk_index;
        let should_interrupt = AtomicBool::new(false);
        let gitlinks: BTreeSet<Vec<u8>> = index
            .entries()
            .iter()
            .filter(|entry| entry.mode == gix::index::entry::Mode::COMMIT)
            .map(|entry| entry.path(index).to_vec())
            .collect();
        let mut collector = UntrackedDelegate {
            gitlinks,
            ..UntrackedDelegate::default()
        };
        let walk_options = self
            .inner
            .dirwalk_options()
            .map_err(|error| Error::Gix(error.to_string()))?
            .empty_patterns_match_prefix(false)
            .emit_untracked(gix::dir::walk::EmissionMode::Matching)
            .classify_untracked_bare_repositories(true);
        self.inner
            .dirwalk(
                index,
                std::iter::empty::<&BStr>(),
                &should_interrupt,
                walk_options,
                &mut collector,
            )
            .map_err(|error| Error::Gix(error.to_string()))?;
        if let Some((path, kind)) = collector.refused {
            return Err(Error::UnsupportedRepository(format!(
                "untracked entry {path:?} cannot be captured faithfully (disk kind {kind:?}); \
                 nested repositories and uninitialized submodules are out of recovery scope"
            )));
        }
        collector.untracked.sort_unstable();
        Ok(collector.untracked)
    }
}

impl ReadOnlyRepository {
    /// Override the configured `git2.runFilters` policy for this read-only handle.
    pub fn set_filter_policy(&mut self, policy: Option<crate::filter::FilterPolicy>) {
        self.repo.set_filter_policy(policy);
    }

    /// Capture the live worktree files without requiring an uninterrupted operation.
    pub(crate) fn capture_live_files_readonly(
        &self,
        policy: AdoptOptions,
    ) -> Result<Vec<FileRecord>> {
        self.repo.capture_live_files_readonly(policy)
    }

    /// Check the live worktree without requiring an uninterrupted operation.
    pub(crate) fn ensure_worktree_capturable(&self, policy: AdoptOptions) -> Result<()> {
        self.repo.ensure_worktree_capturable(policy)
    }

    /// Return this repository's Git object format.
    #[must_use]
    pub fn object_format(&self) -> ObjectFormat {
        self.repo.object_format()
    }

    /// Return the Git metadata directory.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        self.repo.git_dir()
    }

    /// Return the shared Git common directory.
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        self.repo.common_dir()
    }

    /// Return the root of the working tree.
    #[must_use]
    pub fn workdir(&self) -> &Path {
        self.repo.workdir()
    }

    /// Read a configuration string from this repository's combined configuration.
    #[must_use]
    pub fn config_string(&self, key: &str) -> Option<BString> {
        self.repo.config_string(key)
    }

    /// Read a configuration boolean from this repository's combined configuration.
    #[must_use]
    pub fn config_boolean(&self, key: &str) -> Option<bool> {
        self.repo.config_boolean(key)
    }

    /// Return true when a merge, rebase, cherry-pick, revert, or am is in progress.
    #[must_use]
    pub fn is_in_progress(&self) -> bool {
        self.in_progress
    }

    /// Return true when the index still carries unresolved conflict stages.
    #[must_use]
    pub fn has_unmerged_index(&self) -> bool {
        self.unmerged
    }

    /// Compare HEAD, the index, and the working tree without rename detection.
    ///
    /// # Errors
    ///
    /// Returns an error if Git metadata, objects, ignores, or working-copy paths cannot be read.
    pub fn status(&self) -> Result<crate::status::RepositoryStatus> {
        self.repo.status()
    }

    /// Compare HEAD, the index, and the working tree with optional rename detection.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::status`].
    pub fn status_with_options(
        &self,
        options: crate::status::StatusOptions,
    ) -> Result<crate::status::RepositoryStatus> {
        self.repo.status_with_options(options)
    }

    /// Render a computed status in a Git-compatible format.
    ///
    /// # Errors
    ///
    /// Returns an error when long or porcelain v2 rendering needs metadata that cannot be read.
    pub fn render_status(
        &self,
        status: &crate::status::RepositoryStatus,
        options: &crate::status::StatusRenderOptions<'_>,
    ) -> Result<Vec<u8>> {
        self.repo.render_status(status, options)
    }

    /// Compare HEAD, the index, and the working tree while limiting results to `paths`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::status`], plus invalid-pathspec errors.
    pub fn status_with_pathspec(
        &self,
        options: crate::status::StatusOptions,
        cwd: &Path,
        paths: &[std::ffi::OsString],
    ) -> Result<crate::status::RepositoryStatus> {
        self.repo.status_with_pathspec(options, cwd, paths)
    }

    /// Render a read-only diff.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::diff::diff`].
    pub fn diff(&self, cwd: &Path, options: &crate::diff::DiffOptions<'_>) -> Result<Vec<u8>> {
        crate::diff::diff(&self.repo, cwd, options)
    }

    /// Compute a structured machine-readable diffstat report.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::diff::diff_stat`].
    pub fn diff_stat(
        &self,
        cwd: &Path,
        options: &crate::diff::DiffOptions<'_>,
    ) -> Result<crate::diff::DiffStatReport> {
        crate::diff::diff_stat(&self.repo, cwd, options)
    }

    /// Resolve `git2 diff` positionals the way Git disambiguates revisions from paths.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::diff::resolve_diff_args`].
    pub fn resolve_diff_args(
        &self,
        cwd: &Path,
        args: &[std::ffi::OsString],
        after_separator: &[std::ffi::OsString],
        separator: bool,
    ) -> Result<(Vec<String>, Vec<std::ffi::OsString>)> {
        crate::diff::resolve_diff_args(&self.repo, cwd, args, after_separator, separator)
    }

    /// Resolve `git2 show` positionals, accepting tree and blob objects as revisions.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::diff::resolve_show_args`].
    pub fn resolve_show_args(
        &self,
        cwd: &Path,
        args: &[std::ffi::OsString],
        after_separator: &[std::ffi::OsString],
        separator: bool,
    ) -> Result<(Vec<String>, Vec<std::ffi::OsString>)> {
        crate::diff::resolve_show_args(&self.repo, cwd, args, after_separator, separator)
    }

    /// Return the configured `diff.renames` policy.
    #[must_use]
    pub fn configured_rewrites(&self) -> crate::diff::RewriteMode {
        crate::diff::configured_rewrites(&self.repo)
    }

    /// Resolve `git2 log` positionals the way Git disambiguates revisions from paths.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::log::resolve_log_args`].
    pub fn resolve_log_args(
        &self,
        cwd: &Path,
        args: &[std::ffi::OsString],
        after_separator: &[std::ffi::OsString],
        separator: bool,
    ) -> Result<(Vec<String>, Vec<std::ffi::OsString>)> {
        crate::log::resolve_log_args(&self.repo, cwd, args, after_separator, separator)
    }

    /// Walk commit history and write Git-compatible output.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::log::run`].
    pub fn run_log<W: std::io::Write>(
        &self,
        cwd: &Path,
        query: &crate::log::LogQuery,
        out: &mut W,
    ) -> Result<()> {
        crate::log::run(&self.repo, cwd, query, out)
    }

    /// Inspect a commit, tag, tree, or blob object.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::show::show_with`].
    pub fn show_with(
        &self,
        object: Option<&str>,
        options: &crate::show::ShowOptions<'_>,
    ) -> Result<Vec<u8>> {
        crate::show::show_with(&self.repo, object, options)
    }

    /// Inspect an object with pathspec filtering relative to `cwd`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::show::show_with_paths`].
    pub fn show_with_paths(
        &self,
        cwd: &Path,
        object: Option<&str>,
        options: &crate::show::ShowOptions<'_>,
    ) -> Result<Vec<u8>> {
        crate::show::show_with_paths(&self.repo, cwd, object, options)
    }

    /// List local branches.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::branch::list`].
    pub fn list_branches(&self) -> Result<crate::branch::BranchList> {
        crate::branch::list(&self.repo)
    }

    /// List tags.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::tag::list`].
    pub fn list_tags(&self) -> Result<Vec<crate::tag::TagEntry>> {
        crate::tag::list(&self.repo)
    }

    /// Import external changes only when the live index can be captured faithfully.
    ///
    /// A conflicted index cannot be represented by a recovery view, so read-only commands skip
    /// the import while an operation is in progress instead of failing or writing a partial view.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`LocalRepository::import_external_changes`] when the index is
    /// capturable.
    pub fn import_external_changes_if_safe(&self) -> Result<()> {
        if self.in_progress || self.unmerged {
            return Ok(());
        }
        self.repo.import_external_changes()?;
        Ok(())
    }
}

/// Collects eligible untracked entries and remembers the first unsupported one.
#[derive(Default)]
struct UntrackedDelegate {
    untracked: Vec<Vec<u8>>,
    /// Submodule worktrees are opaque. Their directories are never captured as untracked files.
    gitlinks: BTreeSet<Vec<u8>>,
    refused: Option<(BString, Option<gix::dir::entry::Kind>)>,
}

impl gix::dir::walk::Delegate for UntrackedDelegate {
    fn emit(
        &mut self,
        entry: gix::dir::EntryRef<'_>,
        _collapsed_directory_status: Option<gix::dir::entry::Status>,
    ) -> gix::dir::walk::Action {
        if !matches!(entry.status, gix::dir::entry::Status::Untracked) {
            return gix::dir::walk::Action::Continue(());
        }
        if self.gitlinks.iter().any(|gitlink| {
            crate::restore::at_or_under(entry.rela_path.as_ref(), gitlink.as_slice())
        }) {
            return gix::dir::walk::Action::Continue(());
        }
        if !matches!(
            entry.disk_kind,
            Some(gix::dir::entry::Kind::File | gix::dir::entry::Kind::Symlink)
        ) {
            // An eligible untracked entry that is not a plain file or symlink - a
            // nested repository, a special node, or a kind the walk left undetermined -
            // cannot be captured faithfully.
            self.refused = Some((entry.rela_path.clone().into_owned(), entry.disk_kind));
            return gix::dir::walk::Action::Break(());
        }
        self.untracked.push(entry.rela_path.to_vec());
        gix::dir::walk::Action::Continue(())
    }
}

/// Files, rebuilt cache, and change fingerprints produced by one worktree scan.
type CapturedFiles = (
    Vec<FileDraft>,
    Option<StatCache>,
    Vec<(BString, EntryFingerprint)>,
);

struct ViewDraft {
    head: BString,
    refs: Vec<(BString, BString)>,
    index: Option<Vec<u8>>,
    files: Vec<FileDraft>,
    roots: Vec<Root>,
    /// A rebuilt stat cache, present only for captures that may write recovery state.
    stat_cache: Option<StatCache>,
    /// Git object format of the captured repository.
    format: ObjectFormat,
    /// Reference backend of the captured repository.
    ref_storage: RefStorage,
    /// Sorted shallow graft commit IDs.
    shallow_oids: Vec<GitOid>,
    /// Sorted allowlisted conflict pseudo-files (`path`, `ContentId`, raw bytes).
    conflict_pseudo: Vec<(BString, ContentId, Vec<u8>)>,
}

/// Collect all active allowlisted conflict/sequencer pseudo-files inside `git_dir`, strictly sorted.
pub(crate) fn collect_conflict_pseudo_files(git_dir: &Path) -> Result<Vec<(BString, Vec<u8>)>> {
    const ACTIVE_MARKERS: [&[u8]; 3] = [b"MERGE_HEAD", b"CHERRY_PICK_HEAD", b"REVERT_HEAD"];
    const AUXILIARY: [&[u8]; 4] = [b"MERGE_MSG", b"MERGE_MODE", b"AUTO_MERGE", b"SQUASH_MSG"];
    const DIRS: [&str; 3] = ["rebase-apply", "rebase-merge", "sequencer"];

    let meta = CheckedRoot::open(git_dir)?;
    let mut out: BTreeMap<BString, Vec<u8>> = BTreeMap::new();
    for name in ACTIVE_MARKERS {
        if let Some(bytes) = meta.read_file_raw(name, MAX_FIELD_BYTES as u64)? {
            out.insert(BString::from(name), bytes);
        }
    }
    for dir_name in DIRS {
        let dir_path = git_dir.join(dir_name);
        if fs::symlink_metadata(&dir_path).is_ok_and(|m| m.is_dir()) {
            collect_pseudo_dir_recursive(&meta, &dir_path, dir_name.as_bytes(), &mut out)?;
        }
    }
    // Auxiliary files like `AUTO_MERGE` can linger after a completed Git rebase/merge; only
    // include them when an active conflict/sequencer operation is in progress.
    if !out.is_empty() {
        for name in AUXILIARY {
            if let Some(bytes) = meta.read_file_raw(name, MAX_FIELD_BYTES as u64)? {
                out.insert(BString::from(name), bytes);
            }
        }
    }
    Ok(out.into_iter().collect())
}

fn collect_pseudo_dir_recursive(
    meta: &CheckedRoot,
    dir_path: &Path,
    rel_prefix: &[u8],
    out: &mut BTreeMap<BString, Vec<u8>>,
) -> Result<()> {
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        if name_bytes.ends_with(b".lock") || name_bytes.starts_with(b"tmp_git2_") {
            continue;
        }
        let mut rel = Vec::with_capacity(rel_prefix.len() + 1 + name_bytes.len());
        rel.extend_from_slice(rel_prefix);
        rel.push(b'/');
        rel.extend_from_slice(name_bytes);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_pseudo_dir_recursive(meta, &entry.path(), &rel, out)?;
        } else if ft.is_file() {
            validate_conflict_pseudo_path(&rel)?;
            if let Some(bytes) = meta.read_file_raw(&rel, MAX_FIELD_BYTES as u64)? {
                out.insert(BString::from(rel), bytes);
            }
        }
    }
    Ok(())
}

/// How regular-file content is handled while building a view draft.
#[derive(Clone, Copy)]
enum CaptureSink<'a> {
    /// Classify paths and enforce limits without reading regular-file content.
    Validate,
    /// Hash content incrementally without writing to the recovery store.
    Hash,
    /// Hash incrementally and stream into CAS only when the id is not yet stored.
    EnsureContent(&'a RecoveryStore),
    /// Stream content directly into the recovery store's CAS.
    Store(&'a RecoveryStore),
}

impl CaptureSink<'_> {
    fn store(&self) -> Option<&RecoveryStore> {
        match self {
            Self::EnsureContent(store) | Self::Store(store) => Some(*store),
            Self::Validate | Self::Hash => None,
        }
    }
}

struct FileDraft {
    path: BString,
    kind: FileKind,
    content: ContentId,
    /// Symlink targets are small and kept for persistence; regular content is streamed.
    bytes: Option<Vec<u8>>,
    length: u64,
}

struct PersistedDraft {
    view_id: ContentId,
    file_count: usize,
    content_bytes: u64,
}

pub(crate) fn known_cas_for_view(view: &View) -> BTreeSet<ContentId> {
    let mut known = BTreeSet::new();
    if let Some(index) = view.index {
        known.insert(index);
    }
    for file in &view.files {
        known.insert(file.content);
    }
    for (_, content) in &view.conflict_pseudo {
        known.insert(*content);
    }
    for retained in &view.retained_objects {
        known.insert(retained.content);
    }
    known
}

fn persist_draft(
    store: &RecoveryStore,
    draft: ViewDraft,
    retained_objects: Vec<crate::recovery::RetainedObject>,
    known_cas: &BTreeSet<ContentId>,
) -> Result<PersistedDraft> {
    let (view, file_count, content_bytes) = draft_to_view(draft, retained_objects, |bytes| {
        retention::persist_cas_with_known(store, bytes, known_cas)
    })?;
    Ok(PersistedDraft {
        view_id: store.put_view(&view)?,
        file_count,
        content_bytes,
    })
}

fn build_candidate_view(
    draft: &ViewDraft,
    retained_objects: Vec<crate::recovery::RetainedObject>,
) -> (View, usize, u64) {
    let index = draft.index.as_deref().map(ContentId::for_bytes);
    let mut files = Vec::with_capacity(draft.files.len());
    let mut content_bytes = 0_u64;
    for file in &draft.files {
        content_bytes = content_bytes.saturating_add(file.length);
        files.push(FileRecord {
            path: file.path.clone(),
            kind: file.kind,
            content: file.content,
        });
    }
    let file_count = files.len();
    let view = View {
        head: draft.head.clone(),
        refs: draft.refs.clone(),
        index,
        files,
        retained_objects,
        object_format: draft.format,
        ref_storage: draft.ref_storage,
        shallow_oids: draft.shallow_oids.clone(),
        conflict_pseudo: draft
            .conflict_pseudo
            .iter()
            .map(|(p, id, _)| (p.clone(), *id))
            .collect(),
    };
    (view, file_count, content_bytes)
}

fn draft_to_view(
    draft: ViewDraft,
    retained_objects: Vec<crate::recovery::RetainedObject>,
    mut persist: impl FnMut(&[u8]) -> Result<ContentId>,
) -> Result<(View, usize, u64)> {
    let index = draft.index.as_deref().map(&mut persist).transpose()?;
    let mut files = Vec::with_capacity(draft.files.len());
    let mut content_bytes = 0_u64;
    for file in draft.files {
        content_bytes = content_bytes.saturating_add(file.length);
        // Regular files were already streamed into the CAS by the capture sink; only
        // small symlink targets still need their bytes persisted here.
        let content = match file.bytes {
            Some(bytes) => persist(&bytes)?,
            None => file.content,
        };
        debug_assert_eq!(content, file.content);
        files.push(FileRecord {
            path: file.path,
            kind: file.kind,
            content,
        });
    }
    let mut conflict_pseudo = Vec::with_capacity(draft.conflict_pseudo.len());
    for (path, expected_id, bytes) in draft.conflict_pseudo {
        let content = persist(&bytes)?;
        debug_assert_eq!(content, expected_id);
        conflict_pseudo.push((path, content));
    }
    let file_count = files.len();
    let view = View {
        head: draft.head,
        refs: draft.refs,
        index,
        files,
        retained_objects,
        object_format: draft.format,
        ref_storage: draft.ref_storage,
        shallow_oids: draft.shallow_oids,
        conflict_pseudo,
    };
    Ok((view, file_count, content_bytes))
}

/// Read `extensions.refStorage` from the effective Git config without a full repository open.
///
/// This follows `include.path`, `includeIf`, and `config.worktree` exactly like repository
/// discovery does; a hand-written parser would silently pick the wrong backend when the
/// extension lives in an included file.
///
/// # Errors
///
/// Returns an error for an unsupported value or when the config cannot be read.
pub(crate) fn ref_storage_from_config(common_dir: &Path) -> Result<RefStorage> {
    let config = gix::config::File::from_git_dir(common_dir.to_path_buf()).map_err(|error| {
        Error::Gix(format!(
            "could not read Git configuration from {}: {error}",
            common_dir.join("config").display()
        ))
    })?;
    let Some(value) = config.string("extensions.refstorage") else {
        return Ok(RefStorage::Files);
    };
    let value: &[u8] = value.as_ref();
    match value {
        value if value.eq_ignore_ascii_case(b"files") => Ok(RefStorage::Files),
        value if value.eq_ignore_ascii_case(b"reftable") => Ok(RefStorage::Reftable),
        other => Err(Error::UnsupportedRepository(format!(
            "extensions.refStorage = {:?} is not supported (expected files or reftable)",
            String::from_utf8_lossy(other)
        ))),
    }
}

pub(crate) fn current_timestamp_seconds() -> i64 {
    let now = std::time::SystemTime::now();
    match now.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(error) => -i64::try_from(error.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

fn has_promisor_pack(git_dir: &Path) -> Result<bool> {
    let pack_dir = git_dir.join("objects").join("pack");
    let entries = match fs::read_dir(pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        if entry?
            .path()
            .extension()
            .is_some_and(|extension| extension == "promisor")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_metadata(root: &CheckedRoot, path: &[u8], limit: usize) -> Result<Option<Vec<u8>>> {
    let Some(entry) = root.read_entry(path, limit as u64)? else {
        return Ok(None);
    };
    if entry.kind == FileKind::Symlink {
        return Err(Error::UnsupportedRepository(format!(
            "Git metadata {:?} must not be a symlink",
            BString::from(path)
        )));
    }
    Ok(Some(entry.bytes))
}

pub(crate) fn capture_refs(
    layout: &GitLayout,
    ref_storage: RefStorage,
) -> Result<Vec<(BString, BString)>> {
    if ref_storage == RefStorage::Reftable {
        let stack = crate::reftable::read_stack_scoped(layout.git_dir(), layout.common_dir())?;
        let mut collected: BTreeMap<BString, BString> = crate::reftable::synthesize_refs(&stack)
            .into_iter()
            .collect();
        if let Some(log) = crate::reftable::synthesize_log(&stack, b"refs/stash") {
            crate::reflog::parse_stash_log_auto(&log)?;
            collected.insert(BString::from(b"logs/refs/stash".to_vec()), log);
        }
        return Ok(collected.into_iter().collect());
    }
    // Shared refs live below the common dir; per-worktree refs live below the worktree git dir.
    // Both sets use the same view names (`refs/...`), exactly as Git's prefix rule expects.
    let common = CheckedRoot::open(layout.common_dir())?;
    let mut collected: BTreeMap<BString, BString> = BTreeMap::new();
    capture_ref_directory(&common, layout.is_linked().then_some(true), &mut collected)?;
    if layout.is_linked() {
        let worktree = CheckedRoot::open(layout.git_dir())?;
        capture_ref_directory(&worktree, Some(false), &mut collected)?;
    }
    if let Some(packed) = common.read_file_raw(b"packed-refs", MAX_FIELD_BYTES as u64)? {
        collected.insert(
            BString::from(b"packed-refs".to_vec()),
            BString::from(packed),
        );
    }
    // `git stash list` is the reflog, not the ref: dropping an entry changes only this file.
    // Capture it verbatim as one extra ref record with a reserved non-`refs/` name. Like every
    // `logs/refs/*` file it is shared state in the common dir.
    if let Some(log) = read_metadata(&common, b"logs/refs/stash", MAX_FIELD_BYTES)? {
        crate::reflog::parse_stash_log_auto(&log)?;
        collected.insert(
            BString::from(b"logs/refs/stash".to_vec()),
            BString::from(log),
        );
    }
    Ok(collected.into_iter().collect())
}

fn capture_ref_directory(
    root: &CheckedRoot,
    shared: Option<bool>,
    output: &mut BTreeMap<BString, BString>,
) -> Result<()> {
    let mut pending = vec![BString::from("refs")];
    while let Some(dir) = pending.pop() {
        for (name, kind) in root.list_dir_entries(dir.as_slice())? {
            let mut relative = dir.clone();
            relative.push(b'/');
            relative.extend_from_slice(name.as_slice());
            if kind == PathEntryKind::Directory {
                pending.push(relative);
                continue;
            }
            if name.ends_with(b".lock") {
                continue;
            }
            if shared.is_some_and(|shared| shared != crate::paths::metadata_is_shared(&relative)) {
                continue;
            }
            let value = root
                .read_file_raw(relative.as_slice(), MAX_FIELD_BYTES as u64)?
                .ok_or_else(|| {
                    Error::UnsupportedRepository(format!(
                        "Git ref {relative:?} disappeared during capture"
                    ))
                })?;
            output.insert(relative, BString::from(value));
        }
    }
    Ok(())
}

fn gitdir_from_file(path: &Path, workdir: &Path) -> Result<PathBuf> {
    let bytes = fs::read(path)?;
    let rest = bytes.strip_prefix(b"gitdir: ").ok_or_else(|| {
        Error::UnsupportedRepository(format!("unsupported `.git` file at {}", path.display()))
    })?;
    let value = rest.strip_suffix(b"\n").unwrap_or(rest);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "invalid `gitdir:` path in {}",
            path.display()
        )));
    }
    let relative = PathBuf::from(OsStr::from_bytes(value));
    let resolved = if relative.is_absolute() {
        relative
    } else {
        workdir.join(relative)
    };
    let canonical = fs::canonicalize(&resolved).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "`gitdir:` path in {} cannot be resolved",
            path.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "`gitdir:` path in {} is not a directory",
            path.display()
        )));
    }
    Ok(canonical)
}

/// Decode the raw index once, with its checksum verified and allocations bounded.
///
/// Decoding from raw bytes keeps the split-index link extension observable, which
/// [`gix::index::File::at`] dissolves silently, and bounds every decode allocation by the
/// index's own size.
///
/// # Errors
///
/// Returns an error if the index bytes are shorter than a checksum, fail checksum
/// verification, or cannot be decoded.
/// Decode an index using the repository format's checksum algorithm.
pub(crate) fn decode_index(bytes: &[u8]) -> Result<gix::index::State> {
    let format = if bytes.len() >= 32 {
        let sha1_tail = &bytes[bytes.len() - 20..];
        let sha256_tail = &bytes[bytes.len() - 32..];
        if sha1_tail.iter().all(|b| *b == 0) && !sha256_tail.iter().all(|b| *b == 0) {
            ObjectFormat::Sha1
        } else if sha1_tail.iter().all(|b| *b == 0) {
            ObjectFormat::Sha256
        } else if sha1_tail == hash_object_bytes(&bytes[..bytes.len() - 20], ObjectFormat::Sha1) {
            ObjectFormat::Sha1
        } else if sha256_tail == hash_object_bytes(&bytes[..bytes.len() - 32], ObjectFormat::Sha256)
        {
            ObjectFormat::Sha256
        } else {
            ObjectFormat::Sha1
        }
    } else {
        ObjectFormat::Sha1
    };
    decode_index_in(bytes, format)
}

/// Decode an index with an explicitly known repository object format.
pub(crate) fn decode_index_in(bytes: &[u8], format: ObjectFormat) -> Result<gix::index::State> {
    let checksum_bytes = format.raw_len();
    if bytes.len() < checksum_bytes {
        return Err(Error::Gix(
            "the index is shorter than its checksum".to_owned(),
        ));
    }
    let (data, expected) = bytes.split_at(bytes.len() - checksum_bytes);
    if !expected.iter().all(|byte| *byte == 0) {
        let digest = hash_object_bytes(data, format);
        if digest != expected {
            return Err(Error::Gix("index checksum mismatch".to_owned()));
        }
    }
    let options = gix::index::decode::Options {
        thread_limit: Some(1),
        min_extension_block_in_bytes_for_threading: usize::MAX,
        expected_checksum: None,
        alloc_limit_bytes: Some(bytes.len().saturating_mul(4)),
    };
    let (index, _) = gix::index::State::from_bytes(
        bytes,
        SystemTime::UNIX_EPOCH.into(),
        format.to_gix(),
        options,
    )
    .map_err(|error| Error::Gix(error.to_string()))?;
    // Format versions 2-4 require the mandatory `sdir` marker whenever the index contains
    // sparse-directory entries. gix derives its `is_sparse` flag from the entries themselves,
    // so a crafted index without the marker still parses and would otherwise be expanded as
    // if it were a valid sparse index. Refuse it here, before any command can use it.
    if index.entries().iter().any(|entry| entry.mode.is_sparse())
        && index_has_sdir_extension(data, format) == Some(false)
    {
        return Err(Error::UnsupportedRepository(
            "a sparse index with directory entries requires the `sdir` extension".to_owned(),
        ));
    }
    Ok(index)
}

/// Return whether a decoded index body carries the mandatory `sdir` extension.
///
/// Returns `None` when the entry block cannot be walked safely, in which case callers must not
/// infer anything from the missing answer.
fn index_has_sdir_extension(data: &[u8], format: ObjectFormat) -> Option<bool> {
    if data.len() < 12 || &data[..4] != b"DIRC" {
        return None;
    }
    let version = u32::from_be_bytes(data[4..8].try_into().ok()?);
    let count = u32::from_be_bytes(data[8..12].try_into().ok()?);
    let fixed_len = 40 + format.raw_len() + 2;
    let flags_off = 40 + format.raw_len();
    let mut pos = 12usize;
    for _ in 0..count {
        let start = pos;
        if pos.checked_add(fixed_len)? > data.len() {
            return None;
        }
        let flags = u16::from_be_bytes(data[pos + flags_off..pos + fixed_len].try_into().ok()?);
        pos += fixed_len;
        if flags & 0x4000 != 0 {
            if pos.checked_add(2)? > data.len() {
                return None;
            }
            pos += 2;
        }
        match version {
            4 => {
                loop {
                    let byte = *data.get(pos)?;
                    pos += 1;
                    if byte & 0x80 == 0 {
                        break;
                    }
                }
                let nul = data.get(pos..)?.iter().position(|byte| *byte == 0)?;
                pos = pos.checked_add(nul + 1)?;
            }
            2 | 3 => {
                let name_len = usize::from(flags & 0x0fff);
                if name_len < 0x0fff {
                    pos = pos.checked_add(name_len)?;
                    if *data.get(pos)? != 0 {
                        return None;
                    }
                    pos = pos.checked_add(1)?;
                } else {
                    let nul = data.get(pos..)?.iter().position(|byte| *byte == 0)?;
                    pos = pos.checked_add(nul + 1)?;
                }
                if pos > data.len() {
                    return None;
                }
                let entry_len = pos.checked_sub(start)?;
                let padded = entry_len.checked_add(7)? & !7;
                pos = start.checked_add(padded)?;
                if pos > data.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let mut has_sdir = false;
    while pos < data.len() {
        let signature = data.get(pos..pos.checked_add(4)?)?;
        let size = u32::from_be_bytes(data.get(pos + 4..pos + 8)?.try_into().ok()?);
        pos = pos.checked_add(8)?;
        let end = pos.checked_add(size as usize)?;
        if end > data.len() {
            return None;
        }
        if signature == b"sdir" {
            has_sdir = true;
        }
        pos = end;
    }
    Some(has_sdir)
}

fn hash_object_bytes(data: &[u8], format: ObjectFormat) -> Vec<u8> {
    match format {
        ObjectFormat::Sha1 => Sha1::digest(data).to_vec(),
        ObjectFormat::Sha256 => sha2::Sha256::digest(data).to_vec(),
    }
}

/// Expand sparse-directory entries using objects from `reader`.
///
/// The returned state always contains one entry per tracked file (and gitlink), with
/// `SKIP_WORKTREE` set for entries that came from a sparse directory. A non-sparse index is
/// returned unchanged. This is the single expansion helper used by commands that need
/// per-file entries; raw capture keeps the original sparse bytes.
///
/// # Errors
///
/// Returns an error if a sparse entry is malformed, a referenced tree is missing or is not a
/// tree, or the tree graph is malformed or cyclic.
pub(crate) fn expand_sparse_index(
    reader: &mut BoundedReader,
    index: &gix::index::State,
) -> Result<gix::index::State> {
    let format = reader.format();
    expand_sparse_index_with(index, format, |oid| {
        let object = reader.read(oid)?;
        if object.kind != ObjectKind::Tree {
            return Err(Error::CorruptObject(format!(
                "object {oid} is a {}, expected tree",
                object.kind
            )));
        }
        Ok(object.data)
    })
}

/// Expand sparse-directory entries using the object store below `git_dir`.
pub(crate) fn expand_index_from_git_dir(
    git_dir: &Path,
    index: &gix::index::State,
) -> Result<gix::index::State> {
    if !index.is_sparse() {
        return Ok(index.clone());
    }
    let objects = ObjectStore::open(git_dir)?;
    let mut reader = objects.bounded_reader(retention::MAX_OBJECT_BYTES)?;
    expand_sparse_index(&mut reader, index)
}

/// Fuzz entrypoint: expand using empty trees so arbitrary bytes cannot trigger I/O.
#[doc(hidden)]
pub fn expand_sparse_index_for_fuzz(
    index: &gix::index::State,
    format: ObjectFormat,
) -> Result<gix::index::State> {
    expand_sparse_index_with(index, format, |_| Ok(Vec::new()))
}

/// Expand a sparse index from a view, falling back to the view's retained CAS objects
/// when a tree has been pruned from the ordinary Git object database.
pub(crate) fn expand_index_from_view(
    store: &RecoveryStore,
    view: &View,
    index: &gix::index::State,
) -> Result<gix::index::State> {
    if !index.is_sparse() {
        return Ok(index.clone());
    }
    let retained: BTreeMap<GitOid, ContentId> = view
        .retained_objects
        .iter()
        .map(|object| (object.oid, object.content))
        .collect();
    let objects = ObjectStore::open(store.git_dir())?;
    let mut reader = objects.bounded_reader(retention::MAX_OBJECT_BYTES)?;
    expand_sparse_index_with(index, view.object_format, |oid| match reader.read(oid) {
        Ok(object) => {
            if object.kind != ObjectKind::Tree {
                return Err(Error::CorruptObject(format!(
                    "object {oid} is a {}, expected tree",
                    object.kind
                )));
            }
            Ok(object.data)
        }
        Err(Error::ObjectNotFound(_)) => {
            let content = retained.get(&oid).ok_or(Error::ObjectNotFound(oid))?;
            let canonical =
                store.read_content_bounded(*content, retention::MAX_OBJECT_BYTES + 32)?;
            let (kind, data) = crate::object::canonical_object_parts(&canonical)?;
            if kind != ObjectKind::Tree {
                return Err(Error::CorruptObject(format!(
                    "retained object {oid} is a {kind}, expected tree"
                )));
            }
            Ok(data.to_vec())
        }
        Err(error) => Err(error),
    })
}

pub(crate) fn expand_sparse_index_with(
    index: &gix::index::State,
    format: ObjectFormat,
    mut read_tree: impl FnMut(GitOid) -> Result<Vec<u8>>,
) -> Result<gix::index::State> {
    if !index.is_sparse() {
        return Ok(index.clone());
    }
    let mut out = gix::index::State::new(format.to_gix());
    for entry in index.entries() {
        if !entry.mode.is_sparse() {
            out.dangerously_push_entry(
                entry.stat,
                entry.id,
                entry.flags,
                entry.mode,
                entry.path(index),
            );
            continue;
        }
        let path = entry.path(index);
        let valid = entry.stage_raw() == 0
            && entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
            && path.len() > 1
            && path.ends_with(b"/");
        if !valid {
            return Err(Error::CorruptObject(format!(
                "malformed sparse-directory entry {:?}",
                BString::from(path.to_vec())
            )));
        }
        crate::paths::checked_split(&path[..path.len() - 1])?;
        let tree_oid = GitOid::from_raw(entry.id.as_slice(), format)?;
        let mut expanded = Vec::new();
        expand_tree_entries(
            path.as_bytes(),
            tree_oid,
            format,
            &mut read_tree,
            &mut expanded,
            0,
        )?;
        for (path, mode, oid) in expanded {
            out.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                oid,
                gix::index::entry::Flags::EXTENDED | gix::index::entry::Flags::SKIP_WORKTREE,
                mode,
                path.as_bstr(),
            );
        }
    }
    Ok(out)
}

fn expand_tree_entries(
    prefix: &[u8],
    tree_oid: GitOid,
    format: ObjectFormat,
    read_tree: &mut impl FnMut(GitOid) -> Result<Vec<u8>>,
    out: &mut Vec<(BString, gix::index::entry::Mode, gix::hash::ObjectId)>,
    depth: usize,
) -> Result<()> {
    if depth > 1024 {
        return Err(Error::CorruptObject(
            "tree nesting exceeds the supported depth".to_owned(),
        ));
    }
    let tree = Tree::parse_in(&read_tree(tree_oid)?, format)?;
    for entry in tree.entries {
        if entry.name.is_empty()
            || entry.name.as_slice() == b"."
            || entry.name.as_slice() == b".."
            || entry.name.as_slice() == b".git"
            || entry.name.as_slice().contains(&b'/')
            || entry.name.as_slice().contains(&0)
        {
            return Err(Error::CorruptObject(format!(
                "tree {tree_oid} contains unsafe component {:?}",
                entry.name
            )));
        }
        let mut path = prefix.to_vec();
        path.extend_from_slice(&entry.name);
        let oid = gix::ObjectId::from_bytes_or_panic(entry.oid.as_slice());
        match entry.mode {
            TreeMode::Directory => {
                path.push(b'/');
                expand_tree_entries(&path, entry.oid, format, read_tree, out, depth + 1)?;
            }
            TreeMode::File => out.push((BString::from(path), gix::index::entry::Mode::FILE, oid)),
            TreeMode::Executable => out.push((
                BString::from(path),
                gix::index::entry::Mode::FILE_EXECUTABLE,
                oid,
            )),
            TreeMode::Symlink => {
                out.push((BString::from(path), gix::index::entry::Mode::SYMLINK, oid));
            }
            TreeMode::Gitlink => {
                out.push((BString::from(path), gix::index::entry::Mode::COMMIT, oid));
            }
        }
    }
    Ok(())
}

/// Refuse index semantics that recovery cannot restore faithfully.
///
/// The same validation runs at discovery and again at capture, so the raw index bytes that
/// are about to be persisted can only carry modeled semantics even if ordinary Git
/// changed them in between.
///
/// # Errors
///
/// Returns an error if the index is split, a sparse-directory entry is malformed, or it has
/// unresolved conflict stages.
///
/// Skip-worktree entries are allowed: they are intentionally absent from the worktree and their
/// flags are restored verbatim from the raw index. Sparse-directory entries are allowed when
/// they are well formed; the caller that has repository configuration also verifies cone mode
/// and object existence. Gitlink (`160000`) entries are allowed as opaque pinned commit
/// pointers; no submodule object is retained or touched.
pub(crate) fn validate_index(index: &gix::index::State) -> Result<()> {
    validate_index_with(index, false)
}

/// Validate index semantics, optionally tolerating unresolved conflict stages.
pub(crate) fn validate_index_with(index: &gix::index::State, allow_unmerged: bool) -> Result<()> {
    if index.link().is_some() {
        return Err(Error::UnsupportedRepository(
            "split indexes are not supported".to_owned(),
        ));
    }
    let mut sparse_dirs: BTreeSet<Vec<u8>> = BTreeSet::new();
    for entry in index.entries() {
        if entry.mode.is_sparse() {
            let path = entry.path(index);
            if path.len() <= 1
                || !path.ends_with(b"/")
                || entry.stage_raw() != 0
                || !entry
                    .flags
                    .contains(gix::index::entry::Flags::SKIP_WORKTREE)
            {
                return Err(Error::UnsupportedRepository(format!(
                    "sparse index entry {:?} is malformed",
                    BString::from(path.to_vec())
                )));
            }
            crate::paths::checked_split(&path[..path.len() - 1])?;
            sparse_dirs.insert(path[..path.len() - 1].to_vec());
        }
    }
    if !sparse_dirs.is_empty() {
        // Git never writes nested `sdir` entries. Expanding both would emit duplicate paths,
        // so treat one sparse directory below another as malformed.
        for dir in &sparse_dirs {
            let mut current = dir.as_slice();
            while let Some(slash) = current.rfind_byte(b'/') {
                current = &current[..slash];
                if sparse_dirs.contains(current) {
                    return Err(Error::UnsupportedRepository(format!(
                        "sparse index entry {:?} is nested below sparse directory {:?}",
                        BString::from(dir.clone()),
                        BString::from(current.to_vec())
                    )));
                }
            }
        }
        for entry in index.entries() {
            if entry.mode.is_sparse() {
                continue;
            }
            let mut current = entry.path(index);
            while let Some(slash) = current.rfind_byte(b'/') {
                current = &current[..slash];
                if sparse_dirs.contains(current) {
                    return Err(Error::UnsupportedRepository(format!(
                        "regular index entry {:?} lies below sparse directory {:?}",
                        BString::from(entry.path(index).to_vec()),
                        BString::from(current.to_vec())
                    )));
                }
            }
        }
    }
    if !allow_unmerged {
        for entry in index.entries() {
            if entry.stage_raw() != 0 {
                return Err(Error::UnsupportedRepository(
                    "an index with unresolved conflicts is not supported".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

/// Return true when the worktree Git directory holds an in-progress operation.
pub(crate) fn repository_has_in_progress_state(git_dir: &Path) -> bool {
    for state in [
        "CHERRY_PICK_HEAD",
        "MERGE_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        if git_dir.join(state).exists() {
            return true;
        }
    }
    false
}

/// Return true if any configured remote is marked as a promisor.
fn has_promisor_remote(config: &gix::config::Snapshot<'_>, inner: &gix::Repository) -> bool {
    inner.remote_names().into_iter().any(|name| {
        let mut key = BString::from(b"remote.".to_vec());
        key.extend_from_slice(name.as_bytes());
        key.extend_from_slice(b".promisor");
        config.boolean(key.as_bstr()) == Some(true)
    })
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn capture_rejects_paths_created_after_enumeration() {
        for filename in ["tracked", "untracked"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let git = |args: &[&str]| {
                assert!(
                    std::process::Command::new("git")
                        .current_dir(root)
                        .args(args)
                        .status()
                        .unwrap()
                        .success()
                );
            };
            git(&["init", "-qb", "main"]);
            fs::write(root.join("tracked"), b"staged\n").unwrap();
            git(&["add", "tracked"]);
            fs::remove_file(root.join("tracked")).unwrap();

            let repo = LocalRepository::discover(root).unwrap();
            let result = repo.capture_draft_once_with_mode(
                CapturePolicy::default(),
                CaptureSink::Hash,
                || {
                    fs::write(root.join(filename), b"arrived during capture\n").unwrap();
                },
                true,
                false,
            );
            assert!(matches!(result, Ok(None)), "{filename}");
        }
    }
}
