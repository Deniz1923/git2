//! Native patch workflows (`apply`, `format-patch`, `am`).
//!
//! Inspection `apply` (`--check`, `--stat`, `--numstat`, `--summary`) and `format-patch` run
//! purely natively with zero `git` subprocesses. Clean `apply` mutations run inside the 4-phase
//! `pending/active` journal; `--3way` conflicts run inside `pending/delegated` using native 3-way
//! blob merging (`gix::merge::blob`) and unmerged index stages 1–3.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use bstr::{BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};

use crate::delegate::{self, DelegateOutcome, DelegateStatus};
use crate::diff::{self, DiffOptions};
use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, RawObject, Signature};
use crate::options::{long_option, option_segment, short_option};
use crate::patch_codec::{
    self, ApplyOptions, ConflictEntry, FormatPatchParams, PlannedFileOp, WhitespaceMode,
};
use crate::recovery::{FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore};
use crate::refs::{self, RevisionSet};
use crate::repository::{
    LocalRepository, decode_index_in, expand_index_from_git_dir, known_cas_for_view,
};
use crate::reset;
use crate::retention::MAX_OBJECT_BYTES;
use crate::shallow;
use crate::store::ObjectStore;
use crate::transaction::{
    self, Action, DelegatedExit, EntryState, Failpoint, MutationPlan, RecoveryRepository,
};
use crate::{Error, Result};

/// Args that only inspect a patch instead of applying it.
const APPLY_INSPECTION_FLAGS: [&str; 4] = ["--check", "--stat", "--numstat", "--summary"];

/// Args that make `git apply` leave partial or inconsistent results.
const APPLY_PARTIAL_FLAGS: [&str; 2] = ["--reject", "--unidiff-zero"];

/// Args that let a patch touch paths outside the worktree.
const APPLY_UNSAFE_FLAGS: [&str; 1] = ["--unsafe-paths"];

/// Whether an `apply` invocation inspects or mutates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// `--check`, `--stat`, `--numstat`, or `--summary` without `--apply`.
    Inspect,
    /// Everything else, which needs adoption and the pending journal.
    Mutate,
}

/// Lifecycle action requested by an `am` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmAction {
    /// Apply new patches from a mailbox.
    Start,
    /// Continue a stopped series after resolving conflicts.
    Continue,
    /// Skip the patch that stopped the series.
    Skip,
    /// Restore the pre-command view (git2 rollback, never `git am --abort`).
    Abort,
    /// Print the patch currently being applied, read-only.
    ShowCurrentPatch,
}

/// Classify `git2 apply` arguments and refuse modes that leave partial results.
///
/// # Errors
///
/// Returns an error for `--reject`, `--unidiff-zero`, or `--unsafe-paths`.
pub fn apply_mode(args: &[OsString]) -> Result<ApplyMode> {
    reject_apply_refused_flags(args)?;
    let options = option_segment(args);
    if options.iter().any(|arg| long_option(arg, "--apply")) {
        return Ok(ApplyMode::Mutate);
    }
    if options.iter().any(|arg| {
        APPLY_INSPECTION_FLAGS
            .iter()
            .any(|flag| long_option(arg, flag))
    }) {
        return Ok(ApplyMode::Inspect);
    }
    Ok(ApplyMode::Mutate)
}

#[derive(Debug)]
struct ParsedApplyArgs {
    opts: ApplyOptions,
    patch_files: Vec<OsString>,
    quiet: bool,
    help: bool,
}

#[allow(clippy::too_many_lines)]
fn parse_apply_args(args: &[OsString]) -> Result<ParsedApplyArgs> {
    let mut opts = ApplyOptions::default();
    let mut patch_files = Vec::new();
    let mut quiet = false;
    let mut help = false;
    let mut after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier {
            if bytes == b"--" {
                after_barrier = true;
                i += 1;
                continue;
            }
            if bytes == b"-h" || long_option(arg, "--help") {
                help = true;
                i += 1;
                continue;
            }
            if bytes == b"-R" || long_option(arg, "--reverse") {
                opts.reverse = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--index") {
                opts.update_index = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--cached") {
                opts.cached = true;
                opts.update_index = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--check") {
                opts.check_only = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--stat") {
                opts.stat = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--numstat") {
                opts.numstat = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--summary") {
                opts.summary = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--apply") {
                i += 1;
                continue;
            }
            if bytes == b"-3" || long_option(arg, "--3way") {
                opts.three_way = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--inaccurate-eof") {
                opts.inaccurate_eof = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--allow-empty") {
                opts.allow_empty = true;
                i += 1;
                continue;
            }
            if bytes == b"-q" || long_option(arg, "--quiet") {
                quiet = true;
                i += 1;
                continue;
            }
            if bytes == b"-v" || long_option(arg, "--verbose") || long_option(arg, "--recount") {
                i += 1;
                continue;
            }
            if let Some(rest) = bytes.strip_prefix(b"-p") {
                let val = if rest.is_empty() {
                    i += 1;
                    args.get(i)
                        .ok_or_else(|| {
                            Error::UnsupportedRepository("`-p` requires a number".to_owned())
                        })?
                        .to_string_lossy()
                        .into_owned()
                } else {
                    String::from_utf8_lossy(rest).into_owned()
                };
                opts.strip = val.parse::<usize>().map_err(|_| {
                    Error::UnsupportedRepository(format!("invalid `-p` value: {val}"))
                })?;
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--directory")? {
                opts.directory = Some(val.as_bytes().to_vec());
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--include")? {
                opts.include.push(val.to_string_lossy().into_owned());
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--exclude")? {
                opts.exclude.push(val.to_string_lossy().into_owned());
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--whitespace")? {
                let s = val.to_string_lossy();
                opts.whitespace = match s.as_ref() {
                    "nowarn" => WhitespaceMode::Nowarn,
                    "warn" => WhitespaceMode::Warn,
                    "fix" => WhitespaceMode::Fix,
                    "error" => WhitespaceMode::Error,
                    "error-all" => WhitespaceMode::ErrorAll,
                    _ => {
                        return Err(Error::UnsupportedRepository(format!(
                            "unknown --whitespace option `{s}`"
                        )));
                    }
                };
                i += 1;
                continue;
            }
            if bytes != b"-" && bytes.starts_with(b"-") {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `apply` option: {}",
                    arg.to_string_lossy()
                )));
            }
        }
        patch_files.push(arg.clone());
        i += 1;
    }

    Ok(ParsedApplyArgs {
        opts,
        patch_files,
        quiet,
        help,
    })
}

fn parse_arg_value(args: &[OsString], idx: &mut usize, name: &str) -> Result<Option<OsString>> {
    let bytes = args[*idx].as_bytes();
    let eq = [name.as_bytes(), b"="].concat();
    if let Some(rest) = bytes.strip_prefix(eq.as_slice()) {
        return Ok(Some(OsStr::from_bytes(rest).to_os_string()));
    }
    if bytes == name.as_bytes() {
        *idx += 1;
        let val = args.get(*idx).ok_or_else(|| {
            Error::UnsupportedRepository(format!("option `{name}` requires a value"))
        })?;
        return Ok(Some(val.clone()));
    }
    Ok(None)
}

fn read_patch_inputs(cwd: &Path, patch_files: &[OsString]) -> Result<Vec<u8>> {
    if patch_files.is_empty() {
        let mut buf = Vec::new();
        std::io::stdin().read_to_end(&mut buf)?;
        return Ok(buf);
    }
    let mut combined = Vec::new();
    for file in patch_files {
        if file.as_bytes() == b"-" {
            std::io::stdin().read_to_end(&mut combined)?;
        } else {
            let p = Path::new(file);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            let bytes = fs::read(&resolved).map_err(|e| {
                Error::UnsupportedRepository(format!(
                    "can't open patch '{}': {e}",
                    resolved.display()
                ))
            })?;
            combined.extend_from_slice(&bytes);
        }
    }
    Ok(combined)
}

/// Run an inspection-only `git2 apply` (`--check`, `--stat`, `--numstat`, `--summary`).
///
/// # Errors
///
/// Returns an error for a mutating invocation, a refused partial-result flag, malformed patch, or
/// failed patch check.
pub fn apply_passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    if apply_mode(args)? != ApplyMode::Inspect {
        return Err(Error::UnsupportedRepository(
            "a mutating `git2 apply` must run through the pending journal".to_owned(),
        ));
    }
    let parsed = parse_apply_args(args)?;
    if parsed.help {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "usage: git2 apply [<options>] [<patch>...]");
        return Ok(129);
    }
    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let cwd_prefix = crate::pathspec::cwd_prefix(repo.workdir(), cwd)
        .ok()
        .and_then(|p| {
            let b = p.into_os_string().into_encoded_bytes();
            (!b.is_empty()).then_some(b)
        });
    let eff_dir = parsed.opts.directory.as_deref().or(cwd_prefix.as_deref());
    let raw_bytes = read_patch_inputs(cwd, &parsed.patch_files)?;
    let file_patches =
        patch_codec::parse_patch_set(&raw_bytes, parsed.opts.strip, eff_dir, parsed.opts.reverse)?;
    let index = read_expanded_index(&repo)?;
    let plan = patch_codec::plan_apply(&repo, &index, &file_patches, &parsed.opts)?;

    if !parsed.quiet {
        let mut err = std::io::stderr().lock();
        for w in &plan.warnings {
            let _ = writeln!(err, "{w}");
        }
    }

    if parsed.opts.stat || parsed.opts.numstat || parsed.opts.summary {
        let out_bytes = patch_codec::format_stat_summary(
            &plan.stats,
            parsed.opts.stat,
            parsed.opts.numstat,
            parsed.opts.summary,
        );
        let mut out = std::io::stdout().lock();
        out.write_all(&out_bytes)?;
        out.flush()?;
    }
    Ok(0)
}

fn read_expanded_index(repo: &LocalRepository) -> Result<gix::index::State> {
    let idx_path = repo.git_dir().join("index");
    if !idx_path.exists() {
        return Ok(gix::index::State::new(repo.object_format().to_gix()));
    }
    let bytes = fs::read(&idx_path)?;
    let idx = decode_index_in(&bytes, repo.object_format())?;
    expand_index_from_git_dir(repo.git_dir(), &idx)
}

/// Apply a patch natively through the git2 recovery journal.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, another transaction or Git operation is in
/// progress, the arguments request a refused mode, or applying fails cleanly.
pub fn apply(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    apply_in(repo.workdir(), repo, args)
}

/// Apply a patch with relative patch paths resolved against `cwd`.
///
/// # Errors
///
/// Returns the same errors as [`apply`].
pub fn apply_in(cwd: &Path, repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    apply_in_with_hook(cwd, repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    apply_in_with_hook(repo.workdir(), repo, args, hook)
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn apply_in_with_hook(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    if apply_mode(args)? != ApplyMode::Mutate {
        return Err(Error::UnsupportedRepository(
            "`git2 apply --check/--stat/--numstat/--summary` is read-only; no journal is needed"
                .to_owned(),
        ));
    }
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "repository is not adopted; run `git2 adopt` before applying patches".to_owned(),
        ));
    }
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; stage resolutions with `git2 add <path>` and continue with the tool that started it, or abort it first".to_owned(),
        ));
    }

    let parsed = parse_apply_args(args)?;
    let cwd_prefix = crate::pathspec::cwd_prefix(repo.workdir(), cwd)
        .ok()
        .and_then(|p| {
            let b = p.into_os_string().into_encoded_bytes();
            (!b.is_empty()).then_some(b)
        });
    let eff_dir = parsed.opts.directory.as_deref().or(cwd_prefix.as_deref());
    let raw_bytes = read_patch_inputs(cwd, &parsed.patch_files)?;
    let file_patches =
        patch_codec::parse_patch_set(&raw_bytes, parsed.opts.strip, eff_dir, parsed.opts.reverse)?;

    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let index = read_expanded_index(repo)?;

    let plan = patch_codec::plan_apply(repo, &index, &file_patches, &parsed.opts)?;
    if !parsed.quiet {
        let mut err = std::io::stderr().lock();
        for w in &plan.warnings {
            let _ = writeln!(err, "{w}");
        }
    }

    if plan.ops.is_empty() && plan.conflicts.is_empty() {
        return Ok(DelegateOutcome {
            status: DelegateStatus::UpToDate,
            before_view: live_view_id,
            after_view: live_view_id,
            operation_id: None,
            conflicts: Vec::new(),
            stopped_clean: false,
        });
    }

    if !plan.conflicts.is_empty() {
        drop(lock);
        let workdir = repo.workdir().to_path_buf();
        let git_dir = repo.git_dir().to_path_buf();
        let format = repo.object_format();
        let ops = plan.ops;
        let conflicts = plan.conflicts;
        return delegate::run_native_with_conflict_journal(
            repo,
            "apply",
            BString::from("apply --3way"),
            true,
            Vec::new(),
            hook,
            move || {
                write_ops_and_conflicts_to_disk(&workdir, &git_dir, format, &ops, &conflicts)?;
                Ok(DelegatedExit::Failed(
                    "patch applied with 3-way merge conflicts".to_owned(),
                ))
            },
        );
    }

    // Clean apply: run natively inside 4-phase pending/active transaction.
    let known = known_cas_for_view(&live_view);
    let mut actions = Vec::new();
    let mut live_map: BTreeMap<BString, FileRecord> = live_view
        .files
        .iter()
        .cloned()
        .map(|f| (f.path.clone(), f))
        .collect();
    let mut existing_dirs: BTreeSet<BString> = BTreeSet::new();

    if !parsed.opts.cached {
        for dir in patch_codec::collect_parent_dirs(&plan.ops) {
            if !existing_dirs.contains(&dir)
                && !repo
                    .workdir()
                    .join(Path::new(OsStr::from_bytes(dir.as_slice())))
                    .exists()
            {
                actions.push(Action::EnsureDir {
                    path: dir.clone(),
                    mode: None,
                });
                existing_dirs.insert(dir);
            }
        }
        for op in &plan.ops {
            let expected_before = live_map.get(&op.rel_path).map(|f| EntryState {
                kind: f.kind,
                content: f.content,
                mode: None,
            });
            if let Some((bytes, mode)) = &op.write {
                let kind = file_kind_for_mode(*mode);
                let content = crate::retention::persist_cas_with_known(&store, bytes, &known)?;
                let target = EntryState {
                    kind,
                    content,
                    mode: None,
                };
                actions.push(Action::WriteWorktreeEntry {
                    path: op.rel_path.clone(),
                    expected_before,
                    target,
                });
                live_map.insert(
                    op.rel_path.clone(),
                    FileRecord {
                        path: op.rel_path.clone(),
                        kind,
                        content,
                    },
                );
            } else {
                if let Some(before) = expected_before {
                    actions.push(Action::RemoveWorktreeEntry {
                        path: op.rel_path.clone(),
                        expected_before: before,
                    });
                }
                live_map.remove(&op.rel_path);
            }
        }
    }

    let mut target_view = live_view.clone();
    target_view.files = live_map.into_values().collect();
    let mut target_index_bytes_to_write: Option<Vec<u8>> = None;

    if parsed.opts.update_index {
        let objects = ObjectStore::open(repo.git_dir())?;
        let mut next_index = build_updated_index(&objects, &index, &plan.ops, &[])?;
        let new_bytes = reset::serialize_index(&mut next_index, repo.object_format())?;
        let new_idx_id = crate::retention::persist_cas_with_known(&store, &new_bytes, &known)?;
        if live_view.index != Some(new_idx_id) {
            actions.push(Action::WriteIndex {
                expected_before: live_view.index,
                target: new_idx_id,
            });
            target_view.index = Some(new_idx_id);
            target_index_bytes_to_write = Some(new_bytes);
        }
    }
    let _ = &target_index_bytes_to_write;

    if actions.is_empty() {
        return Ok(DelegateOutcome {
            status: DelegateStatus::UpToDate,
            before_view: live_view_id,
            after_view: live_view_id,
            operation_id: None,
            conflicts: Vec::new(),
            stopped_clean: false,
        });
    }

    let target_view_id = store.put_view(&target_view)?;
    let mutation = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from("apply"),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let op_id = transaction::run_locked_with_hook(repo, &store, &lock, &mutation, &mut hook)?;
    Ok(DelegateOutcome {
        status: DelegateStatus::Applied,
        before_view: live_view_id,
        after_view: target_view_id,
        operation_id: Some(op_id),
        conflicts: Vec::new(),
        stopped_clean: false,
    })
}

fn file_kind_for_mode(mode: u32) -> FileKind {
    if mode == 0o120_000 {
        FileKind::Symlink
    } else if mode & 0o111 != 0 {
        FileKind::Executable
    } else {
        FileKind::Regular
    }
}

fn index_mode_for_u32(mode: u32) -> Mode {
    if mode == 0o120_000 {
        Mode::SYMLINK
    } else if mode & 0o111 != 0 {
        Mode::FILE_EXECUTABLE
    } else {
        Mode::FILE
    }
}

fn write_ops_and_conflicts_to_disk(
    workdir: &Path,
    git_dir: &Path,
    format: ObjectFormat,
    ops: &[PlannedFileOp],
    conflicts: &[ConflictEntry],
) -> Result<()> {
    for op in ops {
        let target = workdir.join(Path::new(OsStr::from_bytes(op.rel_path.as_slice())));
        match &op.write {
            Some((bytes, mode)) => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                if *mode == 0o120_000 {
                    let _ = fs::remove_file(&target);
                    std::os::unix::fs::symlink(OsStr::from_bytes(bytes), &target)?;
                } else {
                    fs::write(&target, bytes)?;
                    let perms = if *mode & 0o111 != 0 { 0o755 } else { 0o644 };
                    fs::set_permissions(&target, fs::Permissions::from_mode(perms))?;
                }
            }
            None => {
                let _ = fs::remove_file(&target);
            }
        }
    }
    for c in conflicts {
        let target = workdir.join(Path::new(OsStr::from_bytes(c.rel_path.as_slice())));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, &c.merged_worktree)?;
    }

    let objects = ObjectStore::open(git_dir)?;
    let existing = {
        let idx_path = git_dir.join("index");
        if idx_path.exists() {
            let bytes = fs::read(&idx_path)?;
            decode_index_in(&bytes, format)?
        } else {
            gix::index::State::new(format.to_gix())
        }
    };
    let mut next_index = build_updated_index(&objects, &existing, ops, conflicts)?;
    let serialized = reset::serialize_index(&mut next_index, format)?;
    fs::write(git_dir.join("index"), serialized)?;
    Ok(())
}

fn build_updated_index(
    objects: &ObjectStore,
    base: &gix::index::State,
    ops: &[PlannedFileOp],
    conflicts: &[ConflictEntry],
) -> Result<gix::index::State> {
    let format = objects.object_format();
    let mut next = gix::index::State::new(format.to_gix());
    let mut touched: BTreeSet<&[u8]> = BTreeSet::new();
    for op in ops {
        touched.insert(op.rel_path.as_slice());
    }
    for c in conflicts {
        touched.insert(c.rel_path.as_slice());
    }

    for entry in base.entries() {
        let p = entry.path(base);
        if touched.contains(p.as_bytes()) {
            continue;
        }
        next.dangerously_push_entry(entry.stat, entry.id, entry.flags, entry.mode, p);
    }

    for op in ops {
        if let Some((bytes, mode)) = &op.write {
            let oid = objects.write(&RawObject {
                kind: ObjectKind::Blob,
                data: bytes.clone(),
            })?;
            let gix_oid = gix::hash::ObjectId::from_bytes_or_panic(oid.as_slice());
            let stat = Stat {
                size: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                ..Stat::default()
            };
            next.dangerously_push_entry(
                stat,
                gix_oid,
                Flags::empty(),
                index_mode_for_u32(*mode),
                op.rel_path.as_bstr(),
            );
        }
    }

    for c in conflicts {
        for (stage_bits, opt) in [
            (Flags::STAGE_MASK, &None::<(Vec<u8>, u32)>),
            (Flags::from_bits_retain(1 << 12), &c.base_bytes),
            (Flags::from_bits_retain(2 << 12), &c.ours_bytes),
            (Flags::from_bits_retain(3 << 12), &c.theirs_bytes),
        ] {
            let _ = stage_bits;
            if let Some((bytes, mode)) = opt {
                let oid = objects.write(&RawObject {
                    kind: ObjectKind::Blob,
                    data: bytes.clone(),
                })?;
                let gix_oid = gix::hash::ObjectId::from_bytes_or_panic(oid.as_slice());
                next.dangerously_push_entry(
                    Stat::default(),
                    gix_oid,
                    stage_bits,
                    index_mode_for_u32(*mode),
                    c.rel_path.as_bstr(),
                );
            }
        }
    }

    next.sort_entries();
    Ok(next)
}

/// Run read-only native `git2 format-patch`; writes `.patch` files cleanly with zero `git` spawn.
///
/// # Errors
///
/// Returns an error if arguments or revisions are invalid or objects cannot be read.
#[allow(clippy::too_many_lines)]
pub fn format_patch(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut stdout_mode = false;
    let mut output_dir: Option<PathBuf> = None;
    let mut max_count: Option<usize> = None;
    let mut numbered: Option<bool> = None;
    let mut start_number: usize = 1;
    let mut reroll_count: Option<usize> = None;
    let mut subject_prefix = "PATCH".to_owned();
    let mut signature: Option<String> = Some(format!("git2 {}", env!("CARGO_PKG_VERSION")));
    let mut signoff = false;
    let mut cover_letter = false;
    let mut quiet = false;
    let mut root_mode = false;
    let mut suffix = ".patch".to_owned();
    let mut revs: Vec<String> = Vec::new();
    let mut after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier {
            if bytes == b"--" {
                after_barrier = true;
                i += 1;
                continue;
            }
            if bytes == b"-h" || long_option(arg, "--help") {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(
                    err,
                    "usage: git2 format-patch [<options>] [<since> | <revision-range>]"
                );
                return Ok(129);
            }
            if long_option(arg, "--stdout") {
                stdout_mode = true;
                i += 1;
                continue;
            }
            if bytes == b"-o" {
                i += 1;
                let dir = args.get(i).ok_or_else(|| {
                    Error::UnsupportedRepository("`-o` requires an output directory".to_owned())
                })?;
                output_dir = Some(resolve_cwd_path(cwd, dir));
                i += 1;
                continue;
            }
            if let Some(rest) = bytes.strip_prefix(b"-o")
                && !rest.is_empty()
            {
                output_dir = Some(resolve_cwd_path(cwd, OsStr::from_bytes(rest)));
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--output-directory")? {
                output_dir = Some(resolve_cwd_path(cwd, &val));
                i += 1;
                continue;
            }
            if bytes == b"-n" || long_option(arg, "--numbered") {
                numbered = Some(true);
                i += 1;
                continue;
            }
            if bytes == b"-N" || long_option(arg, "--no-numbered") {
                numbered = Some(false);
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--start-number")? {
                start_number = val.to_string_lossy().parse::<usize>().map_err(|_| {
                    Error::UnsupportedRepository("invalid --start-number".to_owned())
                })?;
                i += 1;
                continue;
            }
            if bytes == b"-v" || long_option(arg, "--reroll-count") {
                let val = if let Some(v) = parse_arg_value(args, &mut i, "--reroll-count")? {
                    v
                } else {
                    i += 1;
                    args.get(i)
                        .ok_or_else(|| {
                            Error::UnsupportedRepository("`-v` requires a number".to_owned())
                        })?
                        .clone()
                };
                reroll_count = Some(val.to_string_lossy().parse::<usize>().map_err(|_| {
                    Error::UnsupportedRepository("invalid reroll count".to_owned())
                })?);
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--subject-prefix")? {
                subject_prefix = val.to_string_lossy().into_owned();
                i += 1;
                continue;
            }
            if long_option(arg, "--no-signature") {
                signature = None;
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--signature")? {
                let s = val.to_string_lossy().into_owned();
                signature = (!s.is_empty()).then_some(s);
                i += 1;
                continue;
            }
            if bytes == b"-s" || long_option(arg, "--signoff") {
                signoff = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--cover-letter") {
                cover_letter = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--root") {
                root_mode = true;
                i += 1;
                continue;
            }
            if bytes == b"-q" || long_option(arg, "--quiet") {
                quiet = true;
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--suffix")? {
                suffix = val.to_string_lossy().into_owned();
                i += 1;
                continue;
            }
            if bytes.len() > 1 && bytes[0] == b'-' && bytes[1..].iter().all(u8::is_ascii_digit) {
                max_count = Some(
                    std::str::from_utf8(&bytes[1..])
                        .unwrap_or("1")
                        .parse::<usize>()
                        .unwrap_or(1),
                );
                i += 1;
                continue;
            }
            if bytes.starts_with(b"-") && bytes.len() > 1 {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `format-patch` option: {}",
                    arg.to_string_lossy()
                )));
            }
        }
        revs.push(arg.to_string_lossy().into_owned());
        i += 1;
    }

    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), repo.object_format())?;

    let commits = collect_format_patch_commits(
        &repo,
        &mut reader,
        &shallow_set,
        &revs,
        max_count,
        root_mode,
    )?;

    let signoff_str = if signoff {
        let name = repo
            .config_string("user.name")
            .unwrap_or_else(|| BString::from("Unknown"));
        let email = repo
            .config_string("user.email")
            .unwrap_or_else(|| BString::from("unknown@example.invalid"));
        Some(format!("{name} <{email}>"))
    } else {
        None
    };

    let base_diff_opts = DiffOptions::default();
    let (resolved_diff_opts, mut attributes) = diff::prepare_tree_diff(&repo, &base_diff_opts)?;
    let total = commits.len();
    let is_numbered = numbered.unwrap_or(total > 1);

    let out_dir_resolved = if stdout_mode {
        None
    } else {
        let d = output_dir.unwrap_or_else(|| cwd.to_path_buf());
        fs::create_dir_all(&d)?;
        Some(d)
    };

    let mut out_files_written = Vec::new();
    let mut stdout_buf = Vec::new();

    if cover_letter && total > 0 {
        let cover_name = format_cover_filename(start_number - 1, &suffix);
        let cover_body = format!(
            "From {} Mon Sep 17 00:00:00 2001\nSubject: [{subject_prefix} 0/{total}] *** SUBJECT HERE ***\n\n*** BLURB HERE ***\n",
            commits
                .last()
                .map_or_else(String::new, |(o, _)| o.to_hex().clone())
        );
        if let Some(d) = &out_dir_resolved {
            let path = d.join(&cover_name);
            fs::write(&path, cover_body.as_bytes())?;
            out_files_written.push(path);
        } else {
            stdout_buf.extend_from_slice(cover_body.as_bytes());
        }
    }

    for (idx, (oid, commit)) in commits.iter().enumerate() {
        let parent_tree = if let Some(&p) = commit.parents.first() {
            let praw = reader.read_expected(p, ObjectKind::Commit)?;
            Some(Commit::parse(&praw)?.tree)
        } else {
            None
        };
        let params = FormatPatchParams {
            oid: *oid,
            commit,
            parent_tree,
            index: start_number + idx,
            total,
            numbered: is_numbered,
            reroll_count,
            subject_prefix: &subject_prefix,
            signature: signature.as_deref(),
            signoff: signoff_str.as_deref(),
        };
        let patch_bytes = patch_codec::format_commit_patch(
            &repo,
            &mut reader,
            &mut attributes,
            &resolved_diff_opts,
            &params,
        )?;
        if let Some(d) = &out_dir_resolved {
            let subj_line = commit
                .message
                .split(|&b| b == b'\n')
                .next()
                .unwrap_or_default();
            let fname = patch_codec::format_patch_filename(start_number + idx, subj_line, &suffix);
            let full = d.join(fname);
            fs::write(&full, &patch_bytes)?;
            out_files_written.push(full);
        } else {
            stdout_buf.extend_from_slice(&patch_bytes);
        }
    }

    if let Some(d) = &out_dir_resolved {
        if !quiet {
            let mut stdout = std::io::stdout().lock();
            for p in &out_files_written {
                let rel = p.strip_prefix(cwd).unwrap_or(p.as_path());
                writeln!(stdout, "{}", rel.display())?;
            }
            stdout.flush()?;
        }
        let _ = d;
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&stdout_buf)?;
        stdout.flush()?;
    }
    Ok(0)
}

fn format_cover_filename(num: usize, suffix: &str) -> String {
    format!("{num:04}-cover-letter{suffix}")
}

fn resolve_cwd_path(cwd: &Path, p: &OsStr) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn collect_format_patch_commits(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    revs: &[String],
    max_count: Option<usize>,
    root_mode: bool,
) -> Result<Vec<(GitOid, Commit)>> {
    let rev_set = if revs.is_empty() {
        RevisionSet {
            include: vec![refs::resolve_revision_oid(repo, "HEAD", true)?],
            exclude: Vec::new(),
        }
    } else if revs.len() == 1 && !revs[0].contains("..") && !revs[0].starts_with('^') {
        if max_count.is_some() || root_mode {
            RevisionSet {
                include: vec![refs::resolve_revision_oid(repo, &revs[0], true)?],
                exclude: Vec::new(),
            }
        } else {
            let since = refs::resolve_revision_oid(repo, &revs[0], true)?;
            let head = refs::resolve_revision_oid(repo, "HEAD", true)?;
            RevisionSet {
                include: vec![head],
                exclude: vec![since],
            }
        }
    } else {
        let refs_str: Vec<&str> = revs.iter().map(String::as_str).collect();
        refs::resolve_revision_set(repo, &refs_str)?
    };

    let mut excluded = BTreeSet::new();
    for &ex in &rev_set.exclude {
        collect_ancestors(reader, shallow_set, ex, &mut excluded)?;
    }
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for &inc in &rev_set.include {
        post_order_commits(reader, shallow_set, inc, &excluded, &mut seen, &mut ordered)?;
    }

    if let Some(limit) = max_count
        && ordered.len() > limit
    {
        ordered.drain(0..ordered.len() - limit);
    }
    let _ = MAX_CAS_BYTES;
    Ok(ordered)
}

fn collect_ancestors(
    reader: &mut crate::store::BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    start: GitOid,
    out: &mut BTreeSet<GitOid>,
) -> Result<()> {
    let mut stack = vec![start];
    while let Some(oid) = stack.pop() {
        if !out.insert(oid) {
            continue;
        }
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        for &p in crate::shallow::effective_parents(oid, &commit, shallow_set) {
            stack.push(p);
        }
    }
    Ok(())
}

fn post_order_commits(
    reader: &mut crate::store::BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    oid: GitOid,
    excluded: &BTreeSet<GitOid>,
    seen: &mut BTreeSet<GitOid>,
    out: &mut Vec<(GitOid, Commit)>,
) -> Result<()> {
    if excluded.contains(&oid) || !seen.insert(oid) {
        return Ok(());
    }
    let raw = reader.read_expected(oid, ObjectKind::Commit)?;
    let commit = Commit::parse(&raw)?;
    for &p in crate::shallow::effective_parents(oid, &commit, shallow_set) {
        post_order_commits(reader, shallow_set, p, excluded, seen, out)?;
    }
    out.push((oid, commit));
    Ok(())
}

/// Classify `git2 am` arguments and refuse interactive and orphan-prone modes.
///
/// # Errors
///
/// Returns an error for `-i`/`--interactive`, `--quit`, several lifecycle actions at once, or
/// extra arguments next to `--continue`/`--skip`/`--abort`.
pub fn am_action(args: &[OsString]) -> Result<AmAction> {
    let options = option_segment(args);
    if options.iter().any(|arg| short_option(arg, b'i'))
        || options.iter().any(|arg| long_option(arg, "--interactive"))
    {
        return Err(Error::UnsupportedRepository(
            "interactive `git2 am -i` is not supported; run it with ordinary git".to_owned(),
        ));
    }

    let mut action = None;
    for arg in options {
        let lifecycle = [
            (AmAction::Continue, "--continue"),
            (AmAction::Skip, "--skip"),
            (AmAction::Abort, "--abort"),
            (AmAction::ShowCurrentPatch, "--show-current-patch"),
        ];
        let matches: Vec<_> = lifecycle
            .into_iter()
            .filter(|(_, flag)| long_option(arg, flag))
            .collect();
        if long_option(arg, "--quit") {
            return Err(Error::UnsupportedRepository(
                "`git2 am --quit` is refused because it would orphan the pending recovery record; use `git2 am --abort` to restore the pre-command view"
                    .to_owned(),
            ));
        }
        let found = match matches.as_slice() {
            [] => None,
            [(action, _)] => {
                let name_len = arg
                    .as_os_str()
                    .as_encoded_bytes()
                    .strip_prefix(b"--")
                    .map_or(0, |rest| {
                        rest.iter()
                            .position(|byte| *byte == b'=')
                            .unwrap_or(rest.len())
                    });
                if name_len < 3 {
                    return Err(Error::UnsupportedRepository(format!(
                        "`git2 am {}` is an ambiguous lifecycle abbreviation; spell the option out",
                        arg.to_string_lossy()
                    )));
                }
                Some(*action)
            }
            _ => {
                return Err(Error::UnsupportedRepository(format!(
                    "`git2 am {}` is an ambiguous lifecycle abbreviation; spell the option out",
                    arg.to_string_lossy()
                )));
            }
        };
        if let Some(found) = found {
            if action.is_some() {
                return Err(Error::UnsupportedRepository(
                    "`git2 am` accepts only one of --continue, --skip, --abort, or --show-current-patch"
                        .to_owned(),
                ));
            }
            action = Some(found);
        }
    }

    match action {
        None => Ok(AmAction::Start),
        Some(action @ (AmAction::Continue | AmAction::Skip | AmAction::Abort)) => {
            if options.len() != 1 {
                return Err(Error::UnsupportedRepository(
                    "`git2 am --continue/--skip/--abort` accepts no other arguments".to_owned(),
                ));
            }
            Ok(action)
        }
        Some(AmAction::ShowCurrentPatch) => Ok(AmAction::ShowCurrentPatch),
        Some(AmAction::Start) => Err(Error::UnsupportedRepository(
            "`git2 am` did not request a lifecycle action".to_owned(),
        )),
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct AmOptions {
    apply: ApplyOptions,
    three_way: bool,
    signoff: bool,
    keep_subject: bool,
    scissors: bool,
    quiet: bool,
    committer_date_is_author_date: bool,
    ignore_date: bool,
    mbox_files: Vec<OsString>,
}

#[allow(clippy::too_many_lines)]
fn parse_am_args(args: &[OsString]) -> Result<AmOptions> {
    let mut three_way = false;
    let mut signoff = false;
    let mut keep_subject = false;
    let mut scissors = false;
    let mut quiet = false;
    let mut committer_date_is_author_date = false;
    let mut ignore_date = false;
    let mut strip: usize = 1;
    let mut directory: Option<Vec<u8>> = None;
    let mut whitespace = WhitespaceMode::Warn;
    let mut mbox_files = Vec::new();
    let mut after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier {
            if bytes == b"--" {
                after_barrier = true;
                i += 1;
                continue;
            }
            if bytes == b"-3" || long_option(arg, "--3way") {
                three_way = true;
                i += 1;
                continue;
            }
            if bytes == b"-s" || long_option(arg, "--signoff") {
                signoff = true;
                i += 1;
                continue;
            }
            if bytes == b"-k" || long_option(arg, "--keep") {
                keep_subject = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--keep-cr")
                || long_option(arg, "--no-keep-cr")
                || long_option(arg, "--utf8")
                || long_option(arg, "--message-id")
                || long_option(arg, "--no-message-id")
            {
                i += 1;
                continue;
            }
            if long_option(arg, "--scissors") {
                scissors = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--no-scissors") {
                scissors = false;
                i += 1;
                continue;
            }
            if bytes == b"-q" || long_option(arg, "--quiet") {
                quiet = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--committer-date-is-author-date") {
                committer_date_is_author_date = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--ignore-date") {
                ignore_date = true;
                i += 1;
                continue;
            }
            if bytes == b"-C" {
                i += 2;
                continue;
            }
            if bytes.starts_with(b"-C") {
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--whitespace")? {
                whitespace = parse_whitespace_mode(&val.to_string_lossy())?;
                i += 1;
                continue;
            }
            if let Some(val) = parse_arg_value(args, &mut i, "--directory")? {
                directory = Some(val.as_bytes().to_vec());
                i += 1;
                continue;
            }
            if bytes == b"-p" {
                i += 1;
                let next = args.get(i).ok_or_else(|| {
                    Error::UnsupportedRepository("`-p` requires a numeric strip count".to_owned())
                })?;
                strip = next.to_string_lossy().parse::<usize>().map_err(|_| {
                    Error::UnsupportedRepository(format!(
                        "invalid strip count `{}`",
                        next.to_string_lossy()
                    ))
                })?;
                i += 1;
                continue;
            }
            if let Some(rest) = bytes.strip_prefix(b"-p") {
                strip = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| {
                        Error::UnsupportedRepository(format!(
                            "invalid strip count `{}`",
                            arg.to_string_lossy()
                        ))
                    })?;
                i += 1;
                continue;
            }
            if bytes.starts_with(b"-") && bytes.len() > 1 {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `am` option: {}",
                    arg.to_string_lossy()
                )));
            }
        }
        mbox_files.push(arg.clone());
        i += 1;
    }

    Ok(AmOptions {
        apply: ApplyOptions {
            strip,
            directory,
            three_way,
            update_index: true,
            whitespace,
            ..ApplyOptions::default()
        },
        three_way,
        signoff,
        keep_subject,
        scissors,
        quiet,
        committer_date_is_author_date,
        ignore_date,
        mbox_files,
    })
}

fn parse_whitespace_mode(s: &str) -> Result<WhitespaceMode> {
    match s {
        "nowarn" => Ok(WhitespaceMode::Nowarn),
        "warn" => Ok(WhitespaceMode::Warn),
        "fix" => Ok(WhitespaceMode::Fix),
        "error" => Ok(WhitespaceMode::Error),
        "error-all" => Ok(WhitespaceMode::ErrorAll),
        _ => Err(Error::UnsupportedRepository(format!(
            "unknown --whitespace option `{s}`"
        ))),
    }
}

/// Start native `git am` inside the `pending/delegated` recovery journal.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, another operation is in progress, options or
/// inputs are invalid, or applying fails cleanly.
pub fn am_start(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    am_start_in(repo.workdir(), repo, args)
}

/// Start a mailbox series with relative mbox paths resolved against `cwd`.
///
/// # Errors
///
/// Returns the same errors as [`am_start`].
pub fn am_start_in(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
) -> Result<DelegateOutcome> {
    am_start_in_with_hook(cwd, repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn am_start_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    am_start_in_with_hook(repo.workdir(), repo, args, hook)
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn am_start_in_with_hook(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    if am_action(args)? != AmAction::Start {
        return Err(Error::UnsupportedRepository(
            "`git2 am` lifecycle actions cannot start a new mailbox series".to_owned(),
        ));
    }
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "repository is not adopted; run `git2 adopt` before applying patches".to_owned(),
        ));
    }
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; stage resolutions with `git2 add <path>` and continue with the tool that started it, or abort it first".to_owned(),
        ));
    }
    let opts = parse_am_args(args)?;
    let raw_bytes = read_patch_inputs(cwd, &opts.mbox_files)?;
    let emails = patch_codec::split_mbox(&raw_bytes);
    if emails.is_empty() {
        return Err(Error::UnsupportedRepository(
            "mailbox contains no patches".to_owned(),
        ));
    }

    let recorded = crate::network::format_delegated_argv("am", args);

    let workdir = repo.workdir().to_path_buf();
    let git_dir = repo.git_dir().to_path_buf();
    delegate::run_native_with_conflict_journal(
        repo,
        "am",
        recorded,
        true,
        Vec::new(),
        hook,
        move || {
            let state_dir = git_dir.join("rebase-apply");
            write_am_initial_state(&state_dir, &emails, &opts)?;
            run_am_loop(&workdir, &opts, 1, emails.len())
        },
    )
}

/// Continue a stopped `am` series, keeping the original record and before view.
///
/// # Errors
///
/// Returns an error if no stopped `am` record exists, conflicts remain unmerged, nothing is
/// staged, or resuming fails.
pub fn am_continue(recovery: &RecoveryRepository) -> Result<DelegateOutcome> {
    am_continue_with_hook(recovery, |_| Ok(()))
}

#[doc(hidden)]
pub fn am_continue_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    let git_dir = recovery.git_dir().to_path_buf();
    delegate::resume_native_with_conflict_journal(recovery, "am", "continue", hook, move || {
        let state_dir = git_dir.join("rebase-apply");
        let (opts, next_idx, last_idx) = load_am_state(&state_dir)?;
        let repo = LocalRepository::discover_allowing_in_progress(&workdir)?;
        let format = repo.object_format();
        let index = read_expanded_index(&repo)?;
        if index
            .entries()
            .iter()
            .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
        {
            return Err(Error::UnsupportedRepository(
                "resolve all conflicts and stage them with `git2 add` before `git2 am --continue`"
                    .to_owned(),
            ));
        }

        let objects = ObjectStore::open(repo.git_dir())?;
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let parent_oid = read_head_oid_opt(&repo);
        let parent_tree = if let Some(p) = parent_oid {
            let raw = reader.read_expected(p, ObjectKind::Commit)?;
            Some(Commit::parse(&raw)?.tree)
        } else {
            None
        };

        let generated = crate::commit::build_trees_from_index(Some(&index), format)?;
        let root_tree = generated
            .last()
            .map(|(oid, _)| *oid)
            .ok_or_else(|| Error::CorruptObject("empty tree list".to_owned()))?;
        if Some(root_tree) == parent_tree {
            return Err(Error::UnsupportedRepository(
                "No changes - did you forget to use `git2 add`?".to_owned(),
            ));
        }

        for (_, raw_obj) in generated {
            objects.write(&raw_obj)?;
        }

        let commit_msg = fs::read(state_dir.join("msg"))?;
        let author = read_am_author(&state_dir)?;
        let mut committer = crate::commit::resolve_signature(
            &repo,
            "committer",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "GIT_COMMITTER_DATE",
            gix::date::Time::now_local_or_utc(),
        )?;
        if opts.committer_date_is_author_date {
            committer.timestamp = author.timestamp;
            committer.timezone_offset_minutes = author.timezone_offset_minutes;
        }
        let parents = parent_oid.into_iter().collect();
        let commit = Commit {
            tree: root_tree,
            parents,
            author,
            committer: committer.clone(),
            extra_headers: Vec::new(),
            message: BString::from(commit_msg),
        };
        let commit_oid = objects.write(&RawObject {
            kind: ObjectKind::Commit,
            data: commit.serialize(),
        })?;
        advance_head_for_am(
            &repo,
            &committer,
            parent_oid,
            commit_oid,
            &format!("am: {}", first_line(commit.message.as_slice())),
        )?;

        let next = next_idx + 1;
        if next > last_idx {
            let _ = fs::remove_dir_all(&state_dir);
            return Ok(());
        }
        match run_am_loop(&workdir, &opts, next, last_idx)? {
            crate::transaction::DelegatedExit::Success => Ok(()),
            crate::transaction::DelegatedExit::Failed(msg) => {
                Err(Error::UnsupportedRepository(msg))
            }
        }
    })
}

/// Skip the patch that stopped an `am` series, keeping the original record and before view.
///
/// # Errors
///
/// Returns an error if no stopped `am` record exists or resuming subsequent patches fails.
pub fn am_skip(recovery: &RecoveryRepository) -> Result<DelegateOutcome> {
    am_skip_with_hook(recovery, |_| Ok(()))
}

#[doc(hidden)]
pub fn am_skip_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    let git_dir = recovery.git_dir().to_path_buf();
    delegate::resume_native_with_conflict_journal(recovery, "am", "skip", hook, move || {
        let state_dir = git_dir.join("rebase-apply");
        let (opts, next_idx, last_idx) = load_am_state(&state_dir)?;
        let repo = LocalRepository::discover_allowing_in_progress(&workdir)?;
        restore_index_and_tracked_to_head(&repo)?;

        let next = next_idx + 1;
        if next > last_idx {
            let _ = fs::remove_dir_all(&state_dir);
            return Ok(());
        }
        match run_am_loop(&workdir, &opts, next, last_idx)? {
            crate::transaction::DelegatedExit::Success => Ok(()),
            crate::transaction::DelegatedExit::Failed(msg) => {
                Err(Error::UnsupportedRepository(msg))
            }
        }
    })
}

/// Abort a stopped `am` series with git2 rollback; `git am --abort` is never run.
///
/// # Errors
///
/// Returns an error if no stopped `am` record exists or rollback cannot restore the view.
pub fn am_abort(recovery: &RecoveryRepository) -> Result<DelegateOutcome> {
    delegate::abort_delegated(recovery, "am")
}

/// Run read-only native `git am --show-current-patch`.
///
/// # Errors
///
/// Returns an error if no repository or active `rebase-apply` state is present or readable.
pub fn am_show_current_patch(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut show_diff = false;
    for arg in args {
        let s = arg.to_string_lossy();
        if s == "--show-current-patch" || s == "--show-current-patch=raw" {
            show_diff = false;
        } else if s == "--show-current-patch=diff" {
            show_diff = true;
        }
    }
    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let state_dir = repo.git_dir().join("rebase-apply");
    let next_raw = fs::read_to_string(state_dir.join("next")).map_err(|_| {
        Error::UnsupportedRepository(
            "Resolve or start an am session first; no active rebase-apply directory".to_owned(),
        )
    })?;
    let next_idx = next_raw.trim().parse::<usize>().unwrap_or(1);
    let content = if show_diff {
        fs::read(state_dir.join("patch"))?
    } else {
        fs::read(state_dir.join(format!("{next_idx:04}")))?
    };
    let mut out = std::io::stdout().lock();
    out.write_all(&content)?;
    out.flush()?;
    Ok(0)
}

fn write_am_initial_state(state_dir: &Path, emails: &[Vec<u8>], opts: &AmOptions) -> Result<()> {
    if state_dir.exists() {
        fs::remove_dir_all(state_dir)?;
    }
    fs::create_dir_all(state_dir)?;
    fs::write(state_dir.join("last"), format!("{}\n", emails.len()))?;
    fs::write(state_dir.join("next"), "1\n")?;
    fs::write(state_dir.join("applying"), b"")?;
    fs::write(state_dir.join("utf8"), b"t\n")?;
    if opts.three_way {
        fs::write(state_dir.join("threeway"), b"t\n")?;
    }
    if opts.signoff {
        fs::write(state_dir.join("sign"), b"t\n")?;
    }
    if opts.keep_subject {
        fs::write(state_dir.join("keep"), b"t\n")?;
    }
    fs::write(
        state_dir.join("scissors"),
        if opts.scissors { b"t\n" } else { b"f\n" },
    )?;
    fs::write(
        state_dir.join("quiet"),
        if opts.quiet { b"t\n" } else { b"f\n" },
    )?;
    let ws = match opts.apply.whitespace {
        WhitespaceMode::Nowarn => "nowarn",
        WhitespaceMode::Warn => "warn",
        WhitespaceMode::Fix => "fix",
        WhitespaceMode::Error => "error",
        WhitespaceMode::ErrorAll => "error-all",
    };
    let dir_hex = opts
        .apply
        .directory
        .as_ref()
        .map_or_else(String::new, |d| encode_hex(d.as_slice()));
    let opts_text = format!(
        "strip={}\ndirectory_hex={dir_hex}\nwhitespace={ws}\nthree_way={}\nsignoff={}\nkeep_subject={}\nscissors={}\nquiet={}\ncommitter_date_is_author_date={}\nignore_date={}\n",
        opts.apply.strip,
        opts.three_way,
        opts.signoff,
        opts.keep_subject,
        opts.scissors,
        opts.quiet,
        opts.committer_date_is_author_date,
        opts.ignore_date,
    );
    fs::write(state_dir.join("git2-am-opts"), opts_text)?;
    for (idx, email) in emails.iter().enumerate() {
        fs::write(state_dir.join(format!("{:04}", idx + 1)), email)?;
    }
    Ok(())
}

fn load_am_state(state_dir: &Path) -> Result<(AmOptions, usize, usize)> {
    let next_idx = fs::read_to_string(state_dir.join("next"))?
        .trim()
        .parse::<usize>()
        .map_err(|_| Error::CorruptRecovery("invalid rebase-apply/next".to_owned()))?;
    let last_idx = fs::read_to_string(state_dir.join("last"))?
        .trim()
        .parse::<usize>()
        .map_err(|_| Error::CorruptRecovery("invalid rebase-apply/last".to_owned()))?;
    let opts_raw = fs::read_to_string(state_dir.join("git2-am-opts"))?;
    let mut strip = 1_usize;
    let mut directory: Option<Vec<u8>> = None;
    let mut whitespace = WhitespaceMode::Warn;
    let mut three_way = false;
    let mut signoff = false;
    let mut keep_subject = false;
    let mut scissors = false;
    let mut quiet = false;
    let mut committer_date_is_author_date = false;
    let mut ignore_date = false;
    for line in opts_raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "strip" => strip = v.parse().unwrap_or(1),
                "directory_hex" if !v.is_empty() => {
                    directory = decode_hex(v);
                }
                "whitespace" => {
                    whitespace = parse_whitespace_mode(v).unwrap_or(WhitespaceMode::Warn);
                }
                "three_way" => three_way = v == "true",
                "signoff" => signoff = v == "true",
                "keep_subject" => keep_subject = v == "true",
                "scissors" => scissors = v == "true",
                "quiet" => quiet = v == "true",
                "committer_date_is_author_date" => committer_date_is_author_date = v == "true",
                "ignore_date" => ignore_date = v == "true",
                _ => {}
            }
        }
    }
    Ok((
        AmOptions {
            apply: ApplyOptions {
                strip,
                directory,
                three_way,
                update_index: true,
                whitespace,
                ..ApplyOptions::default()
            },
            three_way,
            signoff,
            keep_subject,
            scissors,
            quiet,
            committer_date_is_author_date,
            ignore_date,
            mbox_files: Vec::new(),
        },
        next_idx,
        last_idx,
    ))
}

#[allow(clippy::too_many_lines)]
fn run_am_loop(
    workdir: &Path,
    opts: &AmOptions,
    start_idx: usize,
    last_idx: usize,
) -> Result<crate::transaction::DelegatedExit> {
    let repo = LocalRepository::discover_allowing_in_progress(workdir)?;
    let state_dir = repo.git_dir().join("rebase-apply");
    let format = repo.object_format();

    let signoff_identity = if opts.signoff {
        let sig = crate::commit::resolve_signature(
            &repo,
            "committer",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "GIT_COMMITTER_DATE",
            gix::date::Time::now_local_or_utc(),
        )?;
        Some(format!("{} <{}>", sig.name, sig.email))
    } else {
        None
    };

    for idx in start_idx..=last_idx {
        fs::write(state_dir.join("next"), format!("{idx}\n"))?;
        let raw_email = fs::read(state_dir.join(format!("{idx:04}")))?;
        let msg = patch_codec::parse_mailinfo(
            &raw_email,
            opts.keep_subject,
            opts.scissors,
            signoff_identity.as_deref(),
        );

        let mut commit_msg = Vec::new();
        commit_msg.extend_from_slice(msg.subject.as_slice());
        commit_msg.push(b'\n');
        if !msg.body.is_empty() {
            commit_msg.push(b'\n');
            commit_msg.extend_from_slice(msg.body.as_slice());
            if !commit_msg.ends_with(b"\n") {
                commit_msg.push(b'\n');
            }
        }
        fs::write(state_dir.join("patch"), &msg.patch_bytes)?;
        fs::write(state_dir.join("msg"), &commit_msg)?;

        let committer = crate::commit::resolve_signature(
            &repo,
            "committer",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "GIT_COMMITTER_DATE",
            gix::date::Time::now_local_or_utc(),
        )?;
        let author = resolve_am_author(&repo, &msg, &committer, opts.ignore_date)?;
        write_am_author(&state_dir, &author)?;

        if !opts.quiet {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(
                err,
                "Applying: {}",
                String::from_utf8_lossy(msg.subject.as_slice())
            );
        }

        let file_patches = match patch_codec::parse_patch_set(
            &msg.patch_bytes,
            opts.apply.strip,
            opts.apply.directory.as_deref(),
            false,
        ) {
            Ok(p) => p,
            Err(e) => {
                print_am_failure_hints(idx, msg.subject.as_slice(), &e.to_string());
                return Ok(crate::transaction::DelegatedExit::Failed(format!(
                    "Patch failed at {idx:04}"
                )));
            }
        };

        let index = read_expanded_index(&repo)?;
        let plan = match patch_codec::plan_apply(&repo, &index, &file_patches, &opts.apply) {
            Ok(p) => p,
            Err(e) => {
                print_am_failure_hints(idx, msg.subject.as_slice(), &e.to_string());
                return Ok(crate::transaction::DelegatedExit::Failed(format!(
                    "Patch failed at {idx:04}"
                )));
            }
        };

        if !plan.conflicts.is_empty() {
            write_ops_and_conflicts_to_disk(
                workdir,
                repo.git_dir(),
                format,
                &plan.ops,
                &plan.conflicts,
            )?;
            print_am_failure_hints(
                idx,
                msg.subject.as_slice(),
                "patch does not apply cleanly; 3-way merge recorded conflicts",
            );
            return Ok(crate::transaction::DelegatedExit::Failed(format!(
                "Patch failed at {idx:04}"
            )));
        }

        write_ops_and_conflicts_to_disk(workdir, repo.git_dir(), format, &plan.ops, &[])?;
        let next_index = read_expanded_index(&repo)?;
        let objects = ObjectStore::open(repo.git_dir())?;
        let parent_oid = read_head_oid_opt(&repo);
        let generated = crate::commit::build_trees_from_index(Some(&next_index), format)?;
        let root_tree = generated
            .last()
            .map(|(oid, _)| *oid)
            .ok_or_else(|| Error::CorruptObject("empty tree list".to_owned()))?;
        for (_, raw_obj) in generated {
            objects.write(&raw_obj)?;
        }

        let mut final_committer = committer;
        if opts.committer_date_is_author_date {
            final_committer.timestamp = author.timestamp;
            final_committer.timezone_offset_minutes = author.timezone_offset_minutes;
        }
        let commit = Commit {
            tree: root_tree,
            parents: parent_oid.into_iter().collect(),
            author,
            committer: final_committer.clone(),
            extra_headers: Vec::new(),
            message: BString::from(commit_msg),
        };
        let commit_oid = objects.write(&RawObject {
            kind: ObjectKind::Commit,
            data: commit.serialize(),
        })?;
        advance_head_for_am(
            &repo,
            &final_committer,
            parent_oid,
            commit_oid,
            &format!("am: {}", first_line(commit.message.as_slice())),
        )?;
    }

    let _ = fs::remove_dir_all(&state_dir);
    Ok(crate::transaction::DelegatedExit::Success)
}

fn print_am_failure_hints(idx: usize, subject: &[u8], reason: &str) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "error: {reason}");
    let _ = writeln!(
        err,
        "Patch failed at {idx:04} {}",
        String::from_utf8_lossy(subject)
    );
    let _ = writeln!(
        err,
        "hint: Use 'git2 am --show-current-patch=diff' to see the failed patch"
    );
    let _ = writeln!(
        err,
        "hint: When you have resolved this problem, run \"git2 am --continue\"."
    );
    let _ = writeln!(
        err,
        "hint: If you prefer to skip this patch, run \"git2 am --skip\" instead."
    );
    let _ = writeln!(
        err,
        "hint: To restore the original branch and stop patching, run \"git2 am --abort\"."
    );
}

fn resolve_am_author(
    repo: &LocalRepository,
    msg: &patch_codec::MboxMessage,
    committer: &Signature,
    ignore_date: bool,
) -> Result<Signature> {
    let name = if msg.author_name.is_empty() {
        repo.config_string("user.name")
            .unwrap_or_else(|| committer.name.clone())
    } else {
        msg.author_name.clone()
    };
    let email = if msg.author_email.is_empty() {
        repo.config_string("user.email")
            .unwrap_or_else(|| committer.email.clone())
    } else {
        msg.author_email.clone()
    };
    let (timestamp, timezone_offset_minutes) = if ignore_date {
        let fallback = gix::date::Time::now_local_or_utc();
        let sig = crate::commit::resolve_signature(
            repo,
            "author",
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_AUTHOR_DATE",
            fallback,
        )?;
        (sig.timestamp, sig.timezone_offset_minutes)
    } else if let Some(ts) = msg.author_timestamp {
        (ts, msg.author_tz_minutes)
    } else {
        (committer.timestamp, committer.timezone_offset_minutes)
    };
    Ok(Signature {
        name,
        email,
        timestamp,
        timezone_offset_minutes,
    })
}

fn write_am_author(state_dir: &Path, author: &Signature) -> Result<()> {
    let sign = if author.timezone_offset_minutes < 0 {
        '-'
    } else {
        '+'
    };
    let abs = author.timezone_offset_minutes.unsigned_abs();
    let tz = format!("{sign}{:02}{:02}", abs / 60, abs % 60);
    let script = format!(
        "GIT_AUTHOR_NAME='{}'\nGIT_AUTHOR_EMAIL='{}'\nGIT_AUTHOR_DATE='@{} {tz}'\n",
        String::from_utf8_lossy(author.name.as_slice()).replace('\'', "'\\''"),
        String::from_utf8_lossy(author.email.as_slice()).replace('\'', "'\\''"),
        author.timestamp,
    );
    fs::write(state_dir.join("author-script"), script)?;
    let raw = format!(
        "{}\n{}\n{}\n{}\n",
        encode_hex(author.name.as_slice()),
        encode_hex(author.email.as_slice()),
        author.timestamp,
        author.timezone_offset_minutes,
    );
    fs::write(state_dir.join("git2-am-author"), raw)?;
    Ok(())
}

fn read_am_author(state_dir: &Path) -> Result<Signature> {
    let raw = fs::read_to_string(state_dir.join("git2-am-author"))?;
    let mut lines = raw.lines();
    let name_hex = lines.next().unwrap_or_default();
    let email_hex = lines.next().unwrap_or_default();
    let timestamp_raw = lines.next().unwrap_or("0");
    let offset_raw = lines.next().unwrap_or("0");
    let name = BString::from(decode_hex(name_hex).unwrap_or_default());
    let email = BString::from(decode_hex(email_hex).unwrap_or_default());
    let timestamp = timestamp_raw.parse::<i64>().unwrap_or(0);
    let timezone_offset_minutes = offset_raw.parse::<i16>().unwrap_or(0);
    Ok(Signature {
        name,
        email,
        timestamp,
        timezone_offset_minutes,
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().as_chunks::<2>().0 {
        let hex_str = std::str::from_utf8(chunk).ok()?;
        out.push(u8::from_str_radix(hex_str, 16).ok()?);
    }
    Some(out)
}

fn first_line(msg: &[u8]) -> String {
    let line = msg.split(|&b| b == b'\n').next().unwrap_or_default();
    String::from_utf8_lossy(line).into_owned()
}

fn read_head_oid_opt(repo: &LocalRepository) -> Option<GitOid> {
    match refs::resolve_revision_oid(repo, "HEAD", true) {
        Ok(oid) => Some(oid),
        Err(Error::UnsupportedRepository(msg))
            if msg.contains("unborn")
                || msg.contains("does not point to")
                || msg.contains("ambiguous") =>
        {
            None
        }
        Err(_) => None,
    }
}

fn advance_head_for_am(
    repo: &LocalRepository,
    committer: &Signature,
    old_oid: Option<GitOid>,
    new_oid: GitOid,
    reflog_msg: &str,
) -> Result<()> {
    let format = repo.object_format();
    let old_oid_eff = old_oid.unwrap_or_else(|| crate::reflog::zero_oid_in(format));
    if repo.ref_storage() == crate::recovery::RefStorage::Reftable {
        let stack = crate::reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
        let head_raw = crate::reftable::synthesize_head(&stack)
            .ok_or_else(|| Error::CorruptRecovery("missing HEAD in reftable".to_owned()))?;
        let symref = crate::refs::direct_head_symref(head_raw.as_slice());
        let mut updates = Vec::new();
        let mut logs = Vec::new();
        let ref_val = crate::reftable::RefValue::Oid {
            oid: new_oid,
            peeled: None,
        };
        let log_val = crate::reftable::LogValue::Update {
            old_oid: old_oid_eff,
            new_oid,
            name: committer.name.clone(),
            email: committer.email.clone(),
            time: u64::try_from(committer.timestamp).unwrap_or(0),
            tz_offset: committer.timezone_offset_minutes,
            message: BString::from(reflog_msg.as_bytes()),
        };
        if let Some(branch) = &symref {
            updates.push(crate::reftable::RefUpdate {
                name: branch.clone(),
                value: Some(ref_val.clone()),
            });
            logs.push(crate::reftable::LogRecord {
                refname: branch.clone(),
                update_index: 0,
                value: log_val.clone(),
            });
        } else {
            updates.push(crate::reftable::RefUpdate {
                name: BString::from("HEAD"),
                value: Some(ref_val),
            });
        }
        logs.push(crate::reftable::LogRecord {
            refname: BString::from("HEAD"),
            update_index: 0,
            value: log_val,
        });
        let expected: Vec<(BString, Option<BString>)> =
            updates.iter().map(|u| (u.name.clone(), None)).collect();
        crate::reftable::append_updates_scoped(
            repo.git_dir(),
            repo.common_dir(),
            format,
            &expected,
            &updates,
            &logs,
        )?;
        return Ok(());
    }

    // Files backend: read loose HEAD, update branch or detached HEAD, and append reflog lines.
    let head_raw = fs::read(repo.git_dir().join("HEAD"))?;
    let symref = crate::refs::direct_head_symref(head_raw.trim_ascii_end());
    let new_hex_line = format!("{}\n", new_oid.to_hex());
    if let Some(ref_name) = &symref {
        let rel = std::str::from_utf8(ref_name.as_slice())
            .map_err(|_| Error::CorruptRecovery("non-UTF8 symref".to_owned()))?;
        let target = repo.common_dir().join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, new_hex_line.as_bytes())?;
        append_loose_reflog(
            &repo.common_dir().join("logs").join(rel),
            old_oid_eff,
            new_oid,
            committer,
            reflog_msg,
        )?;
    } else {
        fs::write(repo.git_dir().join("HEAD"), new_hex_line.as_bytes())?;
    }
    append_loose_reflog(
        &repo.git_dir().join("logs/HEAD"),
        old_oid_eff,
        new_oid,
        committer,
        reflog_msg,
    )?;
    Ok(())
}

fn append_loose_reflog(
    path: &Path,
    old_oid: GitOid,
    new_oid: GitOid,
    committer: &Signature,
    message: &str,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = Vec::new();
    line.extend_from_slice(old_oid.to_hex().as_bytes());
    line.push(b' ');
    line.extend_from_slice(new_oid.to_hex().as_bytes());
    line.push(b' ');
    line.extend_from_slice(&committer.serialize());
    line.push(b'\t');
    line.extend_from_slice(message.as_bytes());
    line.push(b'\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

fn restore_index_and_tracked_to_head(repo: &LocalRepository) -> Result<()> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let head_oid = read_head_oid_opt(repo);
    let existing = read_expanded_index(repo)?;
    let mut old_tracked = BTreeSet::new();
    for entry in existing.entries() {
        old_tracked.insert(BString::from(entry.path(&existing).as_bytes()));
    }

    let mut target_files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    let mut head_tree = None;
    if let Some(oid) = head_oid {
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        head_tree = Some(commit.tree);
        reset::flatten_tree(
            &mut reader,
            commit.tree,
            b"",
            &mut target_files,
            &mut gitlinks,
        )?;
    }

    for path in &old_tracked {
        if !target_files.contains_key(path) {
            let full = repo
                .workdir()
                .join(Path::new(OsStr::from_bytes(path.as_slice())));
            let _ = fs::remove_file(&full);
        }
    }
    for (path, (kind, blob_oid)) in &target_files {
        let obj = reader.read_expected(*blob_oid, ObjectKind::Blob)?;
        let full = repo
            .workdir()
            .join(Path::new(OsStr::from_bytes(path.as_slice())));
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        match kind {
            FileKind::Symlink => {
                let _ = fs::remove_file(&full);
                std::os::unix::fs::symlink(OsStr::from_bytes(&obj), &full)?;
            }
            FileKind::Executable => {
                let _ = fs::remove_file(&full);
                fs::write(&full, &obj)?;
                fs::set_permissions(&full, fs::Permissions::from_mode(0o755))?;
            }
            FileKind::Regular => {
                let _ = fs::remove_file(&full);
                fs::write(&full, &obj)?;
                fs::set_permissions(&full, fs::Permissions::from_mode(0o644))?;
            }
        }
    }

    let new_index = reset::build_written_index_bytes(
        repo,
        &target_files,
        &gitlinks,
        &BTreeSet::new(),
        head_tree,
    )?;
    fs::write(repo.git_dir().join("index"), new_index)?;
    Ok(())
}

fn reject_apply_refused_flags(args: &[OsString]) -> Result<()> {
    let options = option_segment(args);
    for arg in options {
        for flag in APPLY_PARTIAL_FLAGS {
            if long_option(arg, flag) {
                return Err(Error::UnsupportedRepository(format!(
                    "`git2 apply {flag}` can leave partial or inconsistent results; commit the result or use ordinary git if you accept that risk"
                )));
            }
        }
        for flag in APPLY_UNSAFE_FLAGS {
            if long_option(arg, flag) {
                return Err(Error::UnsupportedRepository(format!(
                    "`git2 apply {flag}` would let a patch touch paths outside the worktree; refusing"
                )));
            }
        }
    }
    Ok(())
}
