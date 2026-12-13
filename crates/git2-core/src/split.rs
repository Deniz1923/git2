//! Native `git2 split`: split `HEAD` (or an earlier unpushed commit) into two sequential commits
//! by pathspec, replaying descendants and updating stacked branches atomically in one undoable
//! `git2:split` operation.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;

use bstr::{BString, ByteSlice};

use crate::delegate::{self, DelegateStatus};
use crate::history::HistoryStatus;
use crate::object::{Commit, GitOid, ObjectKind};
use crate::pathspec::Pathspec;
use crate::plumbing::merge_base;
use crate::rebase::{self, ProgrammaticTodoPlan, TodoItem};
use crate::recovery::{ContentId, MAX_CAS_BYTES};
use crate::repository::LocalRepository;
use crate::sequencer::{
    advance_head_ref, check_worktree_safe_for_tree_transition, collect_commits_in_range,
    flatten_commit_tree, read_expanded_index, read_head_state, read_shallow_set,
    resolve_commit_strict, resolve_committer, write_commit_object, write_tree_from_stage0_index,
};
use crate::signing::SignRequest;
use crate::store::ObjectStore;
use crate::transaction::{DelegatedExit, Failpoint};
use crate::{Error, Result};

const MAX_OBJECT_BYTES: usize = MAX_CAS_BYTES;

/// Options for [`split`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitOptions {
    /// Target commit revision to split (`None` defaults to `HEAD`).
    pub target: Option<String>,
    /// Pathspecs selecting which changes go into the FIRST commit (the rest go into the second).
    pub paths: Vec<OsString>,
    /// Commit message for the first split commit (defaults to target's message).
    pub first_message: Option<String>,
    /// Commit message for the second split commit (defaults to target's message).
    pub second_message: Option<String>,
    /// Update stacked local branches pointing at replayed descendants (`--update-refs`).
    pub update_refs: bool,
    /// Preview the split without mutating repository state.
    pub dry_run: bool,
}

/// Read-only plan returned by [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitPlan {
    pub target_oid: GitOid,
    pub first_paths: Vec<BString>,
    pub second_paths: Vec<BString>,
    pub descendants_to_replay: usize,
}

/// Outcome returned by [`split`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitOutcome {
    pub status: HistoryStatus,
    pub plan: SplitPlan,
    pub first_oid: Option<GitOid>,
    pub second_oid: Option<GitOid>,
    pub new_head: Option<GitOid>,
    pub operation_id: Option<ContentId>,
}

/// Plan a `git2 split` without mutating repository state.
///
/// # Errors
///
/// Returns an error if the target is missing/merge/not an ancestor of `HEAD`, pathspecs are
/// invalid, or the split is degenerate (0% or 100% of changed files).
pub fn plan(repo: &LocalRepository, cwd: &Path, options: &SplitOptions) -> Result<SplitPlan> {
    let internal = compute_split_plan(repo, cwd, options)?;
    Ok(internal.public)
}

/// Execute `git2 split` inside one undoable recovery operation.
///
/// # Errors
///
/// Returns an error if the worktree is dirty, the split is degenerate, or object/ref writes fail.
pub fn split(repo: &LocalRepository, cwd: &Path, options: &SplitOptions) -> Result<SplitOutcome> {
    split_with_hook(repo, cwd, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn split_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    options: &SplitOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<SplitOutcome> {
    let internal = compute_split_plan(repo, cwd, options)?;
    if options.dry_run {
        return Ok(SplitOutcome {
            status: HistoryStatus::UpToDate,
            plan: internal.public,
            first_oid: None,
            second_oid: None,
            new_head: None,
            operation_id: None,
        });
    }

    // Refuse BEFORE mutation if worktree/index is dirty.
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let head_tree = flatten_commit_tree(&mut reader, internal.head_oid)?;
    let index = read_expanded_index(repo)?;
    check_worktree_safe_for_tree_transition(repo, &head_tree, &index, &BTreeMap::new(), "split")?;

    let mut recorded = String::from("split");
    if let Some(t) = &options.target {
        recorded.push(' ');
        recorded.push_str(t);
    }

    let workdir = repo.workdir().to_path_buf();
    let opts = options.clone();
    let public_plan = internal.public.clone();
    let result_cell = std::sync::Arc::new(std::sync::Mutex::new((None, None, None)));
    let result_ref = std::sync::Arc::clone(&result_cell);

    let outcome = delegate::run_native_with_conflict_journal(
        repo,
        "split",
        BString::from(recorded),
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            let (first_oid, second_oid, new_head) = execute_split(&live, &opts, &internal)?;
            *result_ref.lock().unwrap() = (Some(first_oid), Some(second_oid), Some(new_head));
            Ok(DelegatedExit::Success)
        },
    )?;

    let (first_oid, second_oid, new_head) = *result_cell.lock().unwrap();
    Ok(SplitOutcome {
        status: match outcome.status {
            DelegateStatus::Applied => HistoryStatus::Applied,
            DelegateStatus::UpToDate => HistoryStatus::UpToDate,
            DelegateStatus::Stopped => HistoryStatus::Stopped,
            DelegateStatus::Aborted => HistoryStatus::Aborted,
        },
        plan: public_plan,
        first_oid,
        second_oid,
        new_head,
        operation_id: outcome.operation_id,
    })
}

struct InternalSplitPlan {
    public: SplitPlan,
    head_oid: GitOid,
    parent_oid: Option<GitOid>,
    descendants: Vec<GitOid>,
}

fn compute_split_plan(
    repo: &LocalRepository,
    cwd: &Path,
    options: &SplitOptions,
) -> Result<InternalSplitPlan> {
    if options.paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "git2 split requires at least one pathspec to select changes for the first commit"
                .to_owned(),
        ));
    }
    let specs = Pathspec::parse(repo.workdir(), cwd, &options.paths)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow = read_shallow_set(repo)?;

    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt
        .ok_or_else(|| Error::UnsupportedRepository("cannot split on an unborn HEAD".to_owned()))?;
    let target_oid = match &options.target {
        Some(rev) => resolve_commit_strict(repo, rev)?,
        None => head_oid,
    };
    if target_oid != head_oid
        && !merge_base::is_ancestor(&mut reader, &shallow, target_oid, head_oid)?
    {
        return Err(Error::UnsupportedRepository(format!(
            "split target {target_oid} is not an ancestor of HEAD"
        )));
    }

    let target_commit = Commit::parse(&reader.read_expected(target_oid, ObjectKind::Commit)?)?;
    if target_commit.parents.len() > 1 {
        return Err(Error::UnsupportedRepository(
            "cannot split a merge commit".to_owned(),
        ));
    }
    let parent_oid = target_commit.parents.first().copied();
    let parent_tree = match parent_oid {
        Some(p) => flatten_commit_tree(&mut reader, p)?,
        None => BTreeMap::new(),
    };
    let target_tree = flatten_commit_tree(&mut reader, target_oid)?;

    let mut all_changed = BTreeSet::new();
    for (p, v) in &target_tree {
        if parent_tree.get(p) != Some(v) {
            all_changed.insert(p.clone());
        }
    }
    for p in parent_tree.keys() {
        if !target_tree.contains_key(p) {
            all_changed.insert(p.clone());
        }
    }

    let mut first_paths = Vec::new();
    let mut second_paths = Vec::new();
    for p in all_changed {
        if specs.matches(p.as_slice(), false) {
            first_paths.push(p);
        } else {
            second_paths.push(p);
        }
    }

    if first_paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "degenerate split: pathspecs matched none of the target commit's changed files"
                .to_owned(),
        ));
    }
    if second_paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "degenerate split: pathspecs matched all of the target commit's changed files (nothing left for second commit)".to_owned(),
        ));
    }

    let descendants = if target_oid == head_oid {
        Vec::new()
    } else {
        collect_commits_in_range(&mut reader, Some(target_oid), head_oid)?
    };

    Ok(InternalSplitPlan {
        public: SplitPlan {
            target_oid,
            first_paths,
            second_paths,
            descendants_to_replay: descendants.len(),
        },
        head_oid,
        parent_oid,
        descendants,
    })
}

#[allow(clippy::too_many_lines)]
fn execute_split(
    repo: &LocalRepository,
    options: &SplitOptions,
    plan: &InternalSplitPlan,
) -> Result<(GitOid, GitOid, GitOid)> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (head_sym, _) = read_head_state(repo)?;
    let target_commit =
        Commit::parse(&reader.read_expected(plan.public.target_oid, ObjectKind::Commit)?)?;
    let parent_tree = match plan.parent_oid {
        Some(p) => flatten_commit_tree(&mut reader, p)?,
        None => BTreeMap::new(),
    };
    let target_tree = flatten_commit_tree(&mut reader, plan.public.target_oid)?;

    // Build tree T1 = parent_tree with ONLY `first_paths` updated to `target_tree`.
    let mut first_tree_map = parent_tree;
    for path in &plan.public.first_paths {
        match target_tree.get(path) {
            Some(&entry) => {
                first_tree_map.insert(path.clone(), entry);
            }
            None => {
                first_tree_map.remove(path);
            }
        }
    }
    let first_tree_oid = write_tree_from_map(&objects, &first_tree_map, repo.object_format())?;

    let committer = resolve_committer(repo)?;
    let first_msg = options
        .first_message
        .as_deref()
        .map_or_else(|| target_commit.message.to_vec(), |m| m.as_bytes().to_vec());
    let second_msg = options
        .second_message
        .as_deref()
        .map_or_else(|| target_commit.message.to_vec(), |m| m.as_bytes().to_vec());

    let first_oid = write_commit_object(
        repo,
        &objects,
        first_tree_oid,
        plan.parent_oid.into_iter().collect(),
        target_commit.author.clone(),
        committer.clone(),
        &first_msg,
        SignRequest::Configured,
    )?;
    let second_oid = write_commit_object(
        repo,
        &objects,
        target_commit.tree,
        vec![first_oid],
        target_commit.author,
        committer.clone(),
        &second_msg,
        SignRequest::Configured,
    )?;

    if plan.descendants.is_empty() {
        // Target was HEAD: tree is identical to `target_commit.tree`, just advance HEAD to `second_oid`!
        advance_head_ref(
            repo,
            &committer,
            Some(plan.head_oid),
            second_oid,
            &format!("split: {}", &plan.public.target_oid.to_hex()[..7]),
        )?;
        return Ok((first_oid, second_oid, second_oid));
    }

    // Replay descendants onto `second_oid` via programmatic rebase (with optional `--update-refs`).
    let branch_map = if options.update_refs {
        collect_other_branches_by_oid(repo, head_sym.as_deref().map(Vec::as_slice))?
    } else {
        BTreeMap::new()
    };

    let mut items = Vec::new();
    // If another branch pointed directly at the split target commit, update it to `second_oid`!
    if let Some(refs_at_target) = branch_map.get(&plan.public.target_oid) {
        for r in refs_at_target {
            items.push(TodoItem::UpdateRef { refname: r.clone() });
        }
    }
    for &desc_oid in &plan.descendants {
        let c = Commit::parse(&reader.read_expected(desc_oid, ObjectKind::Commit)?)?;
        if c.parents.len() > 1 {
            continue;
        }
        let subj = c
            .message
            .split(|&b| b == b'\n')
            .next()
            .map(|s| String::from_utf8_lossy(s).trim().to_owned())
            .unwrap_or_default();
        items.push(TodoItem::Pick {
            oid: desc_oid.to_hex(),
            subject: subj,
        });
        if let Some(refs_here) = branch_map.get(&desc_oid) {
            for r in refs_here {
                items.push(TodoItem::UpdateRef { refname: r.clone() });
            }
        }
    }

    let prog = ProgrammaticTodoPlan {
        onto: Some(second_oid),
        head_name: head_sym,
        orig_head: plan.head_oid,
        items,
        command_kind: "split".to_owned(),
    };
    if let DelegatedExit::Failed(reason) = rebase::execute_programmatic_inline(repo, &prog)? {
        return Err(Error::UnsupportedRepository(reason));
    }
    let (_, new_head) = read_head_state(repo)?;
    Ok((first_oid, second_oid, new_head.unwrap_or(second_oid)))
}

pub(crate) fn write_tree_from_map(
    objects: &ObjectStore,
    entries: &BTreeMap<BString, (u32, GitOid)>,
    format: crate::object::ObjectFormat,
) -> Result<GitOid> {
    let mut state = gix::index::State::new(format.to_gix());
    for (path, &(mode, oid)) in entries {
        let gix_mode = match mode {
            0o100_755 => gix::index::entry::Mode::FILE_EXECUTABLE,
            0o120_000 => gix::index::entry::Mode::SYMLINK,
            0o160_000 => gix::index::entry::Mode::COMMIT,
            _ => gix::index::entry::Mode::FILE,
        };
        state.dangerously_push_entry(
            gix::index::entry::Stat::default(),
            gix::ObjectId::from_bytes_or_panic(oid.as_slice()),
            gix::index::entry::Flags::empty(),
            gix_mode,
            path.as_bstr(),
        );
    }
    state.sort_entries();
    write_tree_from_stage0_index(objects, &state, format)
}

pub(crate) fn collect_other_branches_by_oid(
    repo: &LocalRepository,
    head_sym: Option<&[u8]>,
) -> Result<BTreeMap<GitOid, Vec<String>>> {
    let mut map: BTreeMap<GitOid, Vec<String>> = BTreeMap::new();
    for b in crate::branch::list(repo)?.branches {
        let full = format!("refs/heads/{}", String::from_utf8_lossy(b.name.as_slice()));
        if head_sym == Some(full.as_bytes()) {
            continue;
        }
        map.entry(b.oid).or_default().push(full);
    }
    Ok(map)
}
