//! Native `git2 restack`: automatically replay stacked local descendant branches onto
//! amended or rebased parent branches using only standard Git refs, reflogs, and git2's
//! private oplog provenance — with ZERO custom Git ref namespaces.
//!
//! Supports `--dry-run`, `--base <rev>`, explicit branch filters, topological DAG ordering,
//! conflict pause (`--continue` / `--abort`), linked-worktree checkout guards, and single-step
//! `git2 undo`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use bstr::BString;

use crate::delegate::{self, DelegateOutcome, DelegateStatus};
use crate::history::HistoryStatus;
use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind};
use crate::plumbing::merge_base;
use crate::rebase::{self, ProgrammaticTodoPlan, TodoItem, set_head_symbolic, update_named_ref};
use crate::recovery::{ContentId, MAX_CAS_BYTES, RecoveryStore};
use crate::refs;
use crate::repository::LocalRepository;
use crate::sequencer::{
    collect_commits_in_range, ensure_index_resolved, flatten_commit_tree, materialize_tree_writes,
    read_expanded_index, read_head_state, read_shallow_set, remove_git_file_if_exists,
    resolve_commit_strict, resolve_committer, write_git_file,
};
use crate::store::ObjectStore;
use crate::transaction::{DelegatedExit, Failpoint, RecoveryRepository};
use crate::{Error, Result};

const MAX_OBJECT_BYTES: usize = MAX_CAS_BYTES;
const MAX_OPLOG_PROVENANCE_WALK: usize = 128;

/// Options for [`restack`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestackOptions {
    /// Optional explicit base revision; branches descending from this base (or its previous OIDs)
    /// are considered for restacking.
    pub base: Option<String>,
    /// Optional explicit subset of local branch names to restack.
    pub branches: Vec<String>,
    /// Preview the restack plan without mutating repository state.
    pub dry_run: bool,
}

/// One planned branch replay in topological order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestackStep {
    /// Full branch ref name (`refs/heads/<name>`).
    pub branch_ref: BString,
    /// Short branch name (`<name>`).
    pub branch: BString,
    /// Current branch tip OID before restacking.
    pub old_tip: GitOid,
    /// Historical parent OID from which this branch's unique commits start (`old_base..old_tip`).
    pub old_base: GitOid,
    /// Current parent branch ref that this branch will be rebased onto.
    pub parent_ref: BString,
    /// Target commit OID to replay onto (resolved dynamically as parent steps complete).
    pub new_base: GitOid,
    /// Number of commits that will be replayed.
    pub commits_to_replay: usize,
}

/// Read-only plan computed by [`plan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestackPlan {
    pub steps: Vec<RestackStep>,
}

/// Outcome returned by [`restack`], [`continue_restack`], or [`abort_restack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestackOutcome {
    pub status: HistoryStatus,
    pub plan: RestackPlan,
    pub updated_branches: Vec<(BString, GitOid, GitOid)>,
    pub conflicts: Vec<BString>,
    pub operation_id: Option<ContentId>,
}

/// Compute a restack plan without modifying repository state.
///
/// # Errors
///
/// Returns an error if revisions are invalid, a target branch is checked out in another linked
/// worktree, or repository metadata cannot be read.
pub fn plan(repo: &LocalRepository, options: &RestackOptions) -> Result<RestackPlan> {
    compute_restack_plan(repo, options)
}

/// Execute `git2 restack` across stacked local descendant branches in one undoable operation.
///
/// # Errors
///
/// Returns an error if preconditions fail (dirty worktree, target branch checked out in another
/// linked worktree, pending transaction, or invalid revisions).
pub fn restack(repo: &LocalRepository, options: &RestackOptions) -> Result<RestackOutcome> {
    restack_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn restack_with_hook(
    repo: &LocalRepository,
    options: &RestackOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<RestackOutcome> {
    let plan = compute_restack_plan(repo, options)?;
    if options.dry_run || plan.steps.is_empty() {
        return Ok(RestackOutcome {
            status: HistoryStatus::UpToDate,
            plan,
            updated_branches: Vec::new(),
            conflicts: Vec::new(),
            operation_id: None,
        });
    }

    // Refuse BEFORE mutation if any target branch is checked out in another linked worktree.
    ensure_branches_not_in_other_worktrees(repo, &plan.steps)?;

    // Refuse BEFORE mutation if current worktree/index has dirty tracked modifications.
    ensure_worktree_clean(repo)?;

    let (orig_head_sym, orig_head_oid_opt) = read_head_state(repo)?;
    let orig_head_oid = orig_head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot restack on an unborn HEAD".to_owned())
    })?;

    let mut recorded = String::from("restack");
    if let Some(base) = &options.base {
        recorded.push_str(" --base ");
        recorded.push_str(base);
    }
    for b in &options.branches {
        recorded.push(' ');
        recorded.push_str(b);
    }

    let workdir = repo.workdir().to_path_buf();
    let plan_clone = plan.clone();
    let updated_cell = std::sync::Arc::new(std::sync::Mutex::new(
        Vec::<(BString, GitOid, GitOid)>::new(),
    ));
    let updated_ref = std::sync::Arc::clone(&updated_cell);

    let outcome = delegate::run_native_with_conflict_journal(
        repo,
        "restack",
        BString::from(recorded),
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            execute_restack_queue(
                &live,
                &plan_clone.steps,
                orig_head_sym.as_deref().map(Vec::as_slice),
                orig_head_oid,
                &updated_ref,
            )
        },
    )?;

    Ok(restack_outcome_from_delegate(
        plan,
        updated_cell.lock().unwrap().clone(),
        outcome,
    ))
}

/// Continue a paused `git2 restack` after resolving conflicts.
///
/// # Errors
///
/// Returns an error if no `restack` operation is pending, unresolved conflicts remain, or replay fails.
pub fn continue_restack(recovery: &RecoveryRepository) -> Result<RestackOutcome> {
    continue_restack_with_hook(recovery, |_| Ok(()))
}

#[doc(hidden)]
pub fn continue_restack_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<RestackOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    let updated_cell = std::sync::Arc::new(std::sync::Mutex::new(
        Vec::<(BString, GitOid, GitOid)>::new(),
    ));
    let updated_ref = std::sync::Arc::clone(&updated_cell);

    let outcome = delegate::resume_native_with_conflict_journal(
        recovery,
        "restack",
        "continue",
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            resume_restack_queue(&live, &updated_ref)
        },
    )?;

    Ok(restack_outcome_from_delegate(
        RestackPlan::default(),
        updated_cell.lock().unwrap().clone(),
        outcome,
    ))
}

/// Abort a paused `git2 restack`, restoring every branch and worktree file to the pre-restack view.
///
/// # Errors
///
/// Returns an error if no `restack` operation is pending or rollback fails.
pub fn abort_restack(recovery: &RecoveryRepository) -> Result<RestackOutcome> {
    let outcome = delegate::abort_delegated(recovery, "restack")?;
    Ok(restack_outcome_from_delegate(
        RestackPlan::default(),
        Vec::new(),
        outcome,
    ))
}

fn restack_outcome_from_delegate(
    plan: RestackPlan,
    updated_branches: Vec<(BString, GitOid, GitOid)>,
    outcome: DelegateOutcome,
) -> RestackOutcome {
    RestackOutcome {
        status: match outcome.status {
            DelegateStatus::Applied => HistoryStatus::Applied,
            DelegateStatus::UpToDate => HistoryStatus::UpToDate,
            DelegateStatus::Stopped => HistoryStatus::Stopped,
            DelegateStatus::Aborted => HistoryStatus::Aborted,
        },
        plan,
        updated_branches,
        conflicts: outcome.conflicts,
        operation_id: outcome.operation_id,
    }
}

// =============================================================================
// Provenance Discovery (Oplog + Reflog, Zero Custom Ref Namespaces)
// =============================================================================

#[allow(clippy::too_many_lines)]
fn compute_restack_plan(repo: &LocalRepository, options: &RestackOptions) -> Result<RestackPlan> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow = read_shallow_set(repo)?;

    let branch_list = crate::branch::list(repo)?;
    let mut branches_by_ref: BTreeMap<BString, GitOid> = BTreeMap::new();
    for entry in &branch_list.branches {
        let mut full = BString::from("refs/heads/");
        full.extend_from_slice(entry.name.as_slice());
        branches_by_ref.insert(full, entry.oid);
    }

    // Collect historical previous OIDs per local branch ref from BOTH git2's private oplog
    // and standard Git reflogs (most recent first).
    let mut history_by_ref: BTreeMap<BString, Vec<GitOid>> = BTreeMap::new();
    collect_oplog_branch_provenance(repo, &mut history_by_ref);
    collect_reflog_branch_provenance(repo, &branches_by_ref, &mut history_by_ref);

    // Filter candidate branches if user passed explicit branch names.
    let allowed_refs: Option<BTreeSet<BString>> = if options.branches.is_empty() {
        None
    } else {
        let mut set = BTreeSet::new();
        for name in &options.branches {
            let full = if name.starts_with("refs/heads/") {
                BString::from(name.as_str())
            } else {
                BString::from(format!("refs/heads/{name}"))
            };
            if !branches_by_ref.contains_key(&full) {
                return Err(Error::UnsupportedRepository(format!(
                    "restack branch {name:?} does not exist locally"
                )));
            }
            set.insert(full);
        }
        Some(set)
    };

    // Determine optional base filter.
    let explicit_base_oid = match &options.base {
        Some(b) => Some(resolve_commit_strict(repo, b)?),
        None => None,
    };

    // For every local branch B, find the closest rewritten parent branch P such that:
    // - P != B
    // - some historical OID `old_P` of P is a strict ancestor of `tip(B)`
    // - current `tip(P)` is NOT an ancestor of `tip(B)`
    // - `old_P != tip(P)`
    // Picking the `old_P` with the FEWEST commits in `old_P..tip(B)` finds the immediate parent
    // in a multi-branch stack (e.g. `feat-2` picks `feat-1` rather than `main`)!
    let mut raw_steps: BTreeMap<BString, RestackStep> = BTreeMap::new();
    for (branch_ref, &tip_oid) in &branches_by_ref {
        if let Some(allowed) = &allowed_refs
            && !allowed.contains(branch_ref)
        {
            continue;
        }
        let mut best: Option<(usize, BString, GitOid, GitOid)> = None;
        for (parent_ref, &cur_parent_oid) in &branches_by_ref {
            if parent_ref == branch_ref {
                continue;
            }
            if let Some(base_oid) = explicit_base_oid
                && cur_parent_oid != base_oid
                && !merge_base::is_ancestor(&mut reader, &shallow, base_oid, cur_parent_oid)?
            {
                continue;
            }
            // If B already contains `cur_parent_oid`, it's already stacked on the latest parent.
            if cur_parent_oid == tip_oid
                || merge_base::is_ancestor(&mut reader, &shallow, cur_parent_oid, tip_oid)?
            {
                continue;
            }
            let Some(prev_oids) = history_by_ref.get(parent_ref) else {
                continue;
            };
            for &old_p in prev_oids {
                if old_p == cur_parent_oid || old_p == tip_oid {
                    continue;
                }
                if reader.read_expected(old_p, ObjectKind::Commit).is_err() {
                    continue;
                }
                if merge_base::is_ancestor(&mut reader, &shallow, old_p, tip_oid)? {
                    let count = collect_commits_in_range(&mut reader, Some(old_p), tip_oid)?.len();
                    if count == 0 {
                        continue;
                    }
                    let replace = match &best {
                        None => true,
                        Some((best_count, _, _, _)) => count < *best_count,
                    };
                    if replace {
                        best = Some((count, parent_ref.clone(), old_p, cur_parent_oid));
                    }
                    break;
                }
            }
        }
        if let Some((commits_to_replay, parent_ref, old_base, new_base)) = best {
            let short = branch_ref
                .as_slice()
                .strip_prefix(b"refs/heads/")
                .unwrap_or(branch_ref.as_slice());
            raw_steps.insert(
                branch_ref.clone(),
                RestackStep {
                    branch_ref: branch_ref.clone(),
                    branch: BString::from(short),
                    old_tip: tip_oid,
                    old_base,
                    parent_ref,
                    new_base,
                    commits_to_replay,
                },
            );
        }
    }

    // Also handle multi-level stacks where `feat-2` is currently a descendant of `feat-1`'s
    // CURRENT tip (before `feat-1` itself is restacked onto amended `main`!).
    // Fixpoint loop: if `P` is in `raw_steps`, then any branch `C` descending from `P`'s `old_tip`
    // (and not already in `raw_steps`) also needs to be restacked onto `P` after `P` moves!
    loop {
        let mut added_any = false;
        let current_moving: Vec<(BString, GitOid)> = raw_steps
            .iter()
            .map(|(r, s)| (r.clone(), s.old_tip))
            .collect();
        for (branch_ref, &tip_oid) in &branches_by_ref {
            if raw_steps.contains_key(branch_ref) {
                continue;
            }
            if let Some(allowed) = &allowed_refs
                && !allowed.contains(branch_ref)
            {
                continue;
            }
            let mut best: Option<(usize, BString, GitOid)> = None;
            for (parent_ref, parent_old_tip) in &current_moving {
                if parent_ref == branch_ref || *parent_old_tip == tip_oid {
                    continue;
                }
                if merge_base::is_ancestor(&mut reader, &shallow, *parent_old_tip, tip_oid)? {
                    let count =
                        collect_commits_in_range(&mut reader, Some(*parent_old_tip), tip_oid)?
                            .len();
                    if count == 0 {
                        continue;
                    }
                    let replace = match &best {
                        None => true,
                        Some((best_count, _, _)) => count < *best_count,
                    };
                    if replace {
                        best = Some((count, parent_ref.clone(), *parent_old_tip));
                    }
                }
            }
            if let Some((commits_to_replay, parent_ref, old_base)) = best {
                let short = branch_ref
                    .as_slice()
                    .strip_prefix(b"refs/heads/")
                    .unwrap_or(branch_ref.as_slice());
                raw_steps.insert(
                    branch_ref.clone(),
                    RestackStep {
                        branch_ref: branch_ref.clone(),
                        branch: BString::from(short),
                        old_tip: tip_oid,
                        old_base,
                        parent_ref,
                        new_base: old_base, // updated dynamically once parent step finishes!
                        commits_to_replay,
                    },
                );
                added_any = true;
            }
        }
        if !added_any {
            break;
        }
    }

    // Tighten immediate-parent links within `raw_steps`: if both `feat-2` and `feat-3` were
    // matched against `feat-1`, and `feat-2`'s `old_tip` is a strict ancestor of `feat-3`'s
    // `old_tip`, re-parent `feat-3` directly onto `feat-2` so `feat-2`'s commits are never
    // replayed twice.
    let moving_tips: Vec<(BString, GitOid)> = raw_steps
        .iter()
        .map(|(r, s)| (r.clone(), s.old_tip))
        .collect();
    for (branch_ref, step) in &mut raw_steps {
        for (other_ref, other_old_tip) in &moving_tips {
            if other_ref == branch_ref || *other_old_tip == step.old_tip {
                continue;
            }
            if merge_base::is_ancestor(&mut reader, &shallow, *other_old_tip, step.old_tip)? {
                let count =
                    collect_commits_in_range(&mut reader, Some(*other_old_tip), step.old_tip)?
                        .len();
                if count > 0 && count < step.commits_to_replay {
                    step.parent_ref = other_ref.clone();
                    step.old_base = *other_old_tip;
                    step.commits_to_replay = count;
                }
            }
        }
    }

    // Topological sort: ensure any `parent_ref` that is also in `raw_steps` runs BEFORE its children.
    let ordered = topo_sort_steps(raw_steps);
    Ok(RestackPlan { steps: ordered })
}

fn topo_sort_steps(mut remaining: BTreeMap<BString, RestackStep>) -> Vec<RestackStep> {
    let mut ordered = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let ready: Vec<BString> = remaining
            .iter()
            .filter(|(_, step)| !remaining.contains_key(&step.parent_ref))
            .map(|(k, _)| k.clone())
            .collect();
        if ready.is_empty() {
            // Cycle break: deterministic lexicographical order.
            if let Some((first_key, _)) = remaining.iter().next() {
                let k = first_key.clone();
                if let Some(step) = remaining.remove(&k) {
                    ordered.push(step);
                }
            }
        } else {
            for k in ready {
                if let Some(step) = remaining.remove(&k) {
                    ordered.push(step);
                }
            }
        }
    }
    ordered
}

fn collect_oplog_branch_provenance(
    repo: &LocalRepository,
    out: &mut BTreeMap<BString, Vec<GitOid>>,
) {
    let Ok(store) = RecoveryStore::open(repo.git_dir()) else {
        return;
    };
    let store = store.with_format(repo.object_format());
    let Ok(mut cursor) = store.head().map(Some) else {
        return;
    };
    let horizon = store.horizon().ok().flatten();
    let format = repo.object_format();

    for _ in 0..MAX_OPLOG_PROVENANCE_WALK {
        let Some(op_id) = cursor else { break };
        let Ok(op) = store.read_operation(op_id) else {
            break;
        };
        if let (Ok(before), Ok(after)) = (store.read_view(op.before), store.read_view(op.after)) {
            let after_map: BTreeMap<&[u8], &[u8]> = after
                .refs
                .iter()
                .map(|(k, v)| (k.as_slice(), v.as_slice()))
                .collect();
            for (ref_name, before_val) in &before.refs {
                if !ref_name.starts_with(b"refs/heads/") {
                    continue;
                }
                if after_map.get(ref_name.as_slice()) != Some(&before_val.as_slice())
                    && let Ok(oid) = GitOid::from_hex_for(before_val.trim_ascii(), format)
                {
                    let list = out.entry(ref_name.clone()).or_default();
                    if !list.contains(&oid) {
                        list.push(oid);
                    }
                }
            }
        }
        if horizon == Some(op_id) {
            break;
        }
        cursor = op.parent;
    }
}

fn collect_reflog_branch_provenance(
    repo: &LocalRepository,
    branches: &BTreeMap<BString, GitOid>,
    out: &mut BTreeMap<BString, Vec<GitOid>>,
) {
    let format = repo.object_format();
    let zero = crate::reflog::zero_oid_in(format);
    for ref_name in branches.keys() {
        let Ok(rel) = std::str::from_utf8(ref_name.as_slice()) else {
            continue;
        };
        let log_path = repo.common_dir().join("logs").join(rel);
        let Ok(text) = fs::read_to_string(&log_path) else {
            continue;
        };
        // Walk reflog newest-first.
        for line in text.lines().rev() {
            let mut parts = line.split_whitespace();
            let Some(old_hex) = parts.next() else {
                continue;
            };
            if let Ok(old_oid) = GitOid::from_hex_for(old_hex.as_bytes(), format)
                && old_oid != zero
            {
                let list = out.entry(ref_name.clone()).or_default();
                if !list.contains(&old_oid) {
                    list.push(old_oid);
                }
            }
        }
    }
}

// =============================================================================
// Execution Queue (Multi-Branch Replay + Conflict Pause/Continue)
// =============================================================================

fn execute_restack_queue(
    repo: &LocalRepository,
    steps: &[RestackStep],
    orig_head_sym: Option<&[u8]>,
    orig_head_oid: GitOid,
    updated_out: &std::sync::Mutex<Vec<(BString, GitOid, GitOid)>>,
) -> Result<DelegatedExit> {
    let git_dir = repo.git_dir();
    let orig_head_str = orig_head_sym.map_or_else(
        || orig_head_oid.to_hex(),
        |s| String::from_utf8_lossy(s).into_owned(),
    );
    write_restack_state(git_dir, &orig_head_str, steps)?;
    drain_restack_queue(repo, updated_out)
}

fn resume_restack_queue(
    repo: &LocalRepository,
    updated_out: &std::sync::Mutex<Vec<(BString, GitOid, GitOid)>>,
) -> Result<()> {
    let git_dir = repo.git_dir();
    let index = read_expanded_index(repo)?;
    ensure_index_resolved(&index, "restack --continue")?;

    // Finish the currently paused branch rebase first.
    if git_dir.join("rebase-merge").exists() {
        rebase::execute_rebase_continue_inline(repo)?;
    }

    // Drain remaining queued branches.
    match drain_restack_queue(repo, updated_out)? {
        DelegatedExit::Success => Ok(()),
        DelegatedExit::Failed(reason) => Err(Error::UnsupportedRepository(reason)),
    }
}

fn drain_restack_queue(
    repo: &LocalRepository,
    updated_out: &std::sync::Mutex<Vec<(BString, GitOid, GitOid)>>,
) -> Result<DelegatedExit> {
    let git_dir = repo.git_dir();
    let objects = ObjectStore::open(git_dir)?;

    loop {
        let (orig_head_str, queue) = read_restack_state(git_dir, repo.object_format())?;
        if queue.is_empty() {
            // Restore original HEAD branch + worktree cleanly and remove queue state.
            restore_original_head_after_restack(repo, &orig_head_str)?;
            clear_restack_state(git_dir)?;
            return Ok(DelegatedExit::Success);
        }

        let step = queue[0].clone();
        let remaining = &queue[1..];
        write_restack_state(git_dir, &orig_head_str, remaining)?;

        // Resolve live `new_base` from `parent_ref` (which may have been updated by an earlier step!).
        let parent_ref_str = String::from_utf8_lossy(step.parent_ref.as_slice());
        let new_base =
            refs::resolve_revision_oid(repo, &parent_ref_str, true).unwrap_or(step.new_base);
        let branch_ref_str = String::from_utf8_lossy(step.branch_ref.as_slice());
        let old_tip =
            refs::resolve_revision_oid(repo, &branch_ref_str, true).unwrap_or(step.old_tip);

        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let commits = collect_commits_in_range(&mut reader, Some(step.old_base), old_tip)?;
        if commits.is_empty() {
            let committer = resolve_committer(repo)?;
            update_named_ref(
                repo,
                step.branch_ref.as_slice(),
                Some(old_tip),
                new_base,
                &committer,
                "restack: fast-forward",
            )?;
            updated_out
                .lock()
                .unwrap()
                .push((step.branch.clone(), old_tip, new_base));
            continue;
        }

        // Build programmatic todo list for this branch.
        let mut items = Vec::with_capacity(commits.len());
        for cid in commits {
            let c = Commit::parse(&reader.read_expected(cid, ObjectKind::Commit)?)?;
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
                oid: cid.to_hex(),
                subject: subj,
            });
        }

        let prog = ProgrammaticTodoPlan {
            onto: Some(new_base),
            head_name: Some(step.branch_ref.clone()),
            orig_head: old_tip,
            items,
            command_kind: "restack".to_owned(),
        };

        // Move worktree/HEAD to `old_tip` before starting the programmatic rebase of this branch.
        let (_, cur_head_opt) = read_head_state(repo)?;
        if let Some(cur_h) = cur_head_opt
            && cur_h != old_tip
        {
            checkout_commit_tree_clean(repo, &mut reader, cur_h, old_tip)?;
            let committer = resolve_committer(repo)?;
            rebase::detach_head_to(repo, Some(cur_h), old_tip, &committer, "restack: switch")?;
        }

        match rebase::execute_programmatic_inline(repo, &prog)? {
            DelegatedExit::Success => {
                let new_tip =
                    refs::resolve_revision_oid(repo, &branch_ref_str, true).unwrap_or(new_base);
                updated_out
                    .lock()
                    .unwrap()
                    .push((step.branch.clone(), old_tip, new_tip));
            }
            DelegatedExit::Failed(reason) => {
                // Keep remaining branches persisted in `sequencer/restack-queue` so `restack --continue`
                // finishes both this paused rebase AND the remaining descendant branches!
                return Ok(DelegatedExit::Failed(reason));
            }
        }
    }
}

fn restore_original_head_after_restack(repo: &LocalRepository, orig_head: &str) -> Result<()> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, cur_head_opt) = read_head_state(repo)?;
    let committer = resolve_committer(repo)?;

    if orig_head.starts_with("refs/") {
        let target_oid = refs::resolve_revision_oid(repo, orig_head, true)?;
        if let Some(cur) = cur_head_opt
            && cur != target_oid
        {
            checkout_commit_tree_clean(repo, &mut reader, cur, target_oid)?;
        }
        set_head_symbolic(
            repo,
            orig_head.as_bytes(),
            cur_head_opt,
            target_oid,
            &committer,
            &format!("restack: returning to {orig_head}"),
        )?;
    } else if let Ok(target_oid) = GitOid::from_hex_for(orig_head.as_bytes(), repo.object_format())
    {
        if let Some(cur) = cur_head_opt
            && cur != target_oid
        {
            checkout_commit_tree_clean(repo, &mut reader, cur, target_oid)?;
        }
        rebase::detach_head_to(
            repo,
            cur_head_opt,
            target_oid,
            &committer,
            "restack: returning to detached HEAD",
        )?;
    }
    Ok(())
}

fn checkout_commit_tree_clean(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    from_oid: GitOid,
    to_oid: GitOid,
) -> Result<()> {
    let from_tree = flatten_commit_tree(reader, from_oid)?;
    let to_tree = flatten_commit_tree(reader, to_oid)?;
    let writes = materialize_tree_writes(reader, &to_tree)?;
    let idx_entries: Vec<crate::merge_engine::MergedIndexEntry> = to_tree
        .iter()
        .map(
            |(path, &(mode, oid))| crate::merge_engine::MergedIndexEntry {
                path: path.clone(),
                mode,
                oid,
                stage: 0,
            },
        )
        .collect();
    crate::sequencer::apply_worktree_and_index(
        repo,
        &from_tree,
        &writes,
        &idx_entries,
        &BTreeSet::new(),
    )
}

fn ensure_worktree_clean(repo: &LocalRepository) -> Result<()> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let Some(head_oid) = head_oid_opt else {
        return Ok(());
    };
    let head_tree = flatten_commit_tree(&mut reader, head_oid)?;
    let index = read_expanded_index(repo)?;
    crate::sequencer::check_worktree_safe_for_tree_transition(
        repo,
        &head_tree,
        &index,
        &BTreeMap::new(),
        "restack",
    )
}

fn ensure_branches_not_in_other_worktrees(
    repo: &LocalRepository,
    steps: &[RestackStep],
) -> Result<()> {
    let target_refs: BTreeSet<&[u8]> = steps.iter().map(|s| s.branch_ref.as_slice()).collect();
    let current_git_dir =
        fs::canonicalize(repo.git_dir()).unwrap_or_else(|_| repo.git_dir().to_path_buf());
    let common_dir =
        fs::canonicalize(repo.common_dir()).unwrap_or_else(|_| repo.common_dir().to_path_buf());

    // Check main worktree HEAD if we are running from a linked worktree.
    if current_git_dir != common_dir
        && let Ok(head_raw) = fs::read(common_dir.join("HEAD"))
        && let Some(sym) = refs::direct_head_symref(head_raw.trim_ascii_end())
        && target_refs.contains(sym.as_slice())
    {
        return Err(Error::UnsupportedRepository(format!(
            "cannot restack branch {}: it is checked out in another worktree",
            String::from_utf8_lossy(sym.as_slice())
        )));
    }

    // Check all linked worktrees under `<common_dir>/worktrees/*/HEAD`.
    let wt_root = common_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&wt_root) {
        for entry in entries.flatten() {
            let wt_git = fs::canonicalize(entry.path()).unwrap_or_else(|_| entry.path());
            if wt_git == current_git_dir {
                continue;
            }
            if let Ok(head_raw) = fs::read(wt_git.join("HEAD"))
                && let Some(sym) = refs::direct_head_symref(head_raw.trim_ascii_end())
                && target_refs.contains(sym.as_slice())
            {
                return Err(Error::UnsupportedRepository(format!(
                    "cannot restack branch {}: it is checked out in another worktree",
                    String::from_utf8_lossy(sym.as_slice())
                )));
            }
        }
    }
    Ok(())
}

// =============================================================================
// Queue Persistence under `.git/sequencer/restack-queue` (Cleaned by `--abort`)
// =============================================================================

fn write_restack_state(git_dir: &Path, orig_head: &str, steps: &[RestackStep]) -> Result<()> {
    fs::create_dir_all(git_dir.join("sequencer"))?;
    let mut buf = format!("ORIG {orig_head}\n");
    for s in steps {
        let _ = writeln!(
            buf,
            "STEP {} {} {} {} {} {}",
            String::from_utf8_lossy(s.branch_ref.as_slice()),
            s.old_tip.to_hex(),
            s.old_base.to_hex(),
            String::from_utf8_lossy(s.parent_ref.as_slice()),
            s.new_base.to_hex(),
            s.commits_to_replay
        );
    }
    write_git_file(git_dir, "sequencer/restack-queue", buf.as_bytes())
}

fn read_restack_state(git_dir: &Path, format: ObjectFormat) -> Result<(String, Vec<RestackStep>)> {
    let path = git_dir.join("sequencer/restack-queue");
    if !path.exists() {
        return Ok((String::new(), Vec::new()));
    }
    let text = fs::read_to_string(&path)?;
    let mut orig = String::new();
    let mut steps = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("ORIG ") {
            rest.trim().clone_into(&mut orig);
        } else if let Some(rest) = line.strip_prefix("STEP ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() == 6 {
                let branch_ref = BString::from(parts[0]);
                let short = branch_ref
                    .as_slice()
                    .strip_prefix(b"refs/heads/")
                    .unwrap_or(branch_ref.as_slice());
                steps.push(RestackStep {
                    branch: BString::from(short),
                    branch_ref,
                    old_tip: GitOid::from_hex_for(parts[1].as_bytes(), format)?,
                    old_base: GitOid::from_hex_for(parts[2].as_bytes(), format)?,
                    parent_ref: BString::from(parts[3]),
                    new_base: GitOid::from_hex_for(parts[4].as_bytes(), format)?,
                    commits_to_replay: parts[5].parse::<usize>().unwrap_or(0),
                });
            }
        }
    }
    Ok((orig, steps))
}

fn clear_restack_state(git_dir: &Path) -> Result<()> {
    remove_git_file_if_exists(git_dir, "sequencer/restack-queue")?;
    let seq = git_dir.join("sequencer");
    if seq.is_dir() && fs::read_dir(&seq).is_ok_and(|mut it| it.next().is_none()) {
        let _ = fs::remove_dir(&seq);
    }
    Ok(())
}
