//! Native `git2 squash`: fold `HEAD` into its parent, fold a commit range into one commit,
//! or squash staged index changes directly `--into <rev>`, replaying descendants and updating
//! stacked branches atomically in one undoable `git2:squash` operation.

use std::collections::BTreeMap;

use bstr::BString;

use crate::delegate::{self, DelegateStatus};
use crate::history::HistoryStatus;
use crate::object::{Commit, GitOid, ObjectKind};
use crate::plumbing::merge_base;
use crate::rebase::{self, ProgrammaticTodoPlan, TodoItem};
use crate::recovery::{ContentId, MAX_CAS_BYTES};
use crate::repository::LocalRepository;
use crate::sequencer::{
    advance_head_ref, check_worktree_safe_for_tree_transition, collect_commits_in_range,
    flatten_commit_tree, read_expanded_index, read_head_state, read_shallow_set, resolve_author,
    resolve_commit_specs, resolve_commit_strict, resolve_committer, write_commit_object,
    write_tree_from_stage0_index,
};
use crate::signing::SignRequest;
use crate::split::collect_other_branches_by_oid;
use crate::store::ObjectStore;
use crate::transaction::{DelegatedExit, Failpoint};
use crate::{Error, Result};

const MAX_OBJECT_BYTES: usize = MAX_CAS_BYTES;

/// Options for [`squash`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SquashOptions {
    /// Commits or range (`<from>..<to>`) to squash; empty defaults to squashing `HEAD` into `HEAD~1`.
    pub targets: Vec<String>,
    /// Squash currently staged index changes directly into an earlier commit `<rev>`.
    pub into: Option<String>,
    /// Explicit message for the resulting squashed commit.
    pub message: Option<String>,
    /// Keep the target/base commit's message verbatim without combining folded messages.
    pub no_edit: bool,
    /// Update stacked local branches pointing at replayed descendants (`--update-refs`).
    pub update_refs: bool,
    /// Preview the squash plan without mutating repository state.
    pub dry_run: bool,
}

/// Read-only preview returned by [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquashPlan {
    /// Base commit receiving the squashed changes.
    pub base_commit: GitOid,
    /// Commits being folded into `base_commit` (empty when `staged_into` is true).
    pub folded_commits: Vec<GitOid>,
    /// True when squashing staged index changes via `--into <rev>`.
    pub staged_into: bool,
    /// Number of descendant commits replayed on top of the squashed commit.
    pub descendants_to_replay: usize,
}

/// Outcome returned by [`squash`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquashOutcome {
    pub status: HistoryStatus,
    pub plan: SquashPlan,
    pub new_commit: Option<GitOid>,
    pub new_head: Option<GitOid>,
    pub conflicts: Vec<BString>,
    pub operation_id: Option<ContentId>,
}

/// Compute a `git2 squash` plan without mutating repository state.
///
/// # Errors
///
/// Returns an error if arguments are invalid, `HEAD` has no parent, staged changes are empty
/// (with `--into`), or target commits do not form a valid linear lineage.
pub fn plan(repo: &LocalRepository, options: &SquashOptions) -> Result<SquashPlan> {
    let internal = compute_squash_plan(repo, options)?;
    Ok(internal.public)
}

/// Execute `git2 squash` inside one undoable recovery operation.
///
/// # Errors
///
/// Returns an error if preconditions fail, worktree is dirty (when squashing commits), or
/// object/ref writes fail.
pub fn squash(repo: &LocalRepository, options: &SquashOptions) -> Result<SquashOutcome> {
    squash_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn squash_with_hook(
    repo: &LocalRepository,
    options: &SquashOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<SquashOutcome> {
    let internal = compute_squash_plan(repo, options)?;
    if options.dry_run {
        return Ok(SquashOutcome {
            status: HistoryStatus::UpToDate,
            plan: internal.public,
            new_commit: None,
            new_head: None,
            conflicts: Vec::new(),
            operation_id: None,
        });
    }

    if !internal.public.staged_into {
        // Refuse dirty worktree/index before squashing commits.
        let objects = ObjectStore::open(repo.git_dir())?;
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let head_tree = flatten_commit_tree(&mut reader, internal.head_oid)?;
        let index = read_expanded_index(repo)?;
        check_worktree_safe_for_tree_transition(
            repo,
            &head_tree,
            &index,
            &BTreeMap::new(),
            "squash",
        )?;
    }

    let mut recorded = String::from("squash");
    if let Some(into) = &options.into {
        recorded.push_str(" --into ");
        recorded.push_str(into);
    }
    for t in &options.targets {
        recorded.push(' ');
        recorded.push_str(t);
    }

    let workdir = repo.workdir().to_path_buf();
    let opts = options.clone();
    let public_plan = internal.public.clone();
    let res_cell = std::sync::Arc::new(std::sync::Mutex::new((None, None)));
    let res_ref = std::sync::Arc::clone(&res_cell);

    let outcome = delegate::run_native_with_conflict_journal(
        repo,
        "squash",
        BString::from(recorded),
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            match execute_squash(&live, &opts, &internal)? {
                SquashExecResult::Done {
                    new_commit,
                    new_head,
                } => {
                    *res_ref.lock().unwrap() = (Some(new_commit), Some(new_head));
                    Ok(DelegatedExit::Success)
                }
                SquashExecResult::Conflict(msg) => Ok(DelegatedExit::Failed(msg)),
            }
        },
    )?;

    let (new_commit, new_head) = *res_cell.lock().unwrap();
    Ok(SquashOutcome {
        status: match outcome.status {
            DelegateStatus::Applied => HistoryStatus::Applied,
            DelegateStatus::UpToDate => HistoryStatus::UpToDate,
            DelegateStatus::Stopped => HistoryStatus::Stopped,
            DelegateStatus::Aborted => HistoryStatus::Aborted,
        },
        plan: public_plan,
        new_commit,
        new_head,
        conflicts: outcome.conflicts,
        operation_id: outcome.operation_id,
    })
}

struct InternalSquashPlan {
    public: SquashPlan,
    head_oid: GitOid,
    top_folded: GitOid,
    descendants: Vec<GitOid>,
}

enum SquashExecResult {
    Done {
        new_commit: GitOid,
        new_head: GitOid,
    },
    Conflict(String),
}

#[allow(clippy::too_many_lines)]
fn compute_squash_plan(
    repo: &LocalRepository,
    options: &SquashOptions,
) -> Result<InternalSquashPlan> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow = read_shallow_set(repo)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot squash on an unborn HEAD".to_owned())
    })?;

    if let Some(into_rev) = &options.into {
        if !options.targets.is_empty() {
            return Err(Error::UnsupportedRepository(
                "cannot combine `--into` with positional commit targets".to_owned(),
            ));
        }
        let target_oid = resolve_commit_strict(repo, into_rev)?;
        if target_oid != head_oid
            && !merge_base::is_ancestor(&mut reader, &shallow, target_oid, head_oid)?
        {
            return Err(Error::UnsupportedRepository(format!(
                "squash --into {into_rev:?} is not an ancestor of HEAD"
            )));
        }
        // Verify staged changes exist in index vs HEAD.
        let index = read_expanded_index(repo)?;
        let head_commit = Commit::parse(&reader.read_expected(head_oid, ObjectKind::Commit)?)?;
        let staged_tree = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;
        if staged_tree == head_commit.tree {
            return Err(Error::UnsupportedRepository(
                "no staged changes to squash with `--into`; stage changes with `git2 add` first"
                    .to_owned(),
            ));
        }
        let descendants = if target_oid == head_oid {
            Vec::new()
        } else {
            collect_commits_in_range(&mut reader, Some(target_oid), head_oid)?
        };
        return Ok(InternalSquashPlan {
            public: SquashPlan {
                base_commit: target_oid,
                folded_commits: Vec::new(),
                staged_into: true,
                descendants_to_replay: descendants.len(),
            },
            head_oid,
            top_folded: target_oid,
            descendants,
        });
    }

    // Default: squash HEAD into HEAD~1.
    if options.targets.is_empty() {
        let head_commit = Commit::parse(&reader.read_expected(head_oid, ObjectKind::Commit)?)?;
        if head_commit.parents.len() != 1 {
            return Err(Error::UnsupportedRepository(
                "git2 squash requires HEAD to have a single parent commit".to_owned(),
            ));
        }
        let base_commit = head_commit.parents[0];
        return Ok(InternalSquashPlan {
            public: SquashPlan {
                base_commit,
                folded_commits: vec![head_oid],
                staged_into: false,
                descendants_to_replay: 0,
            },
            head_oid,
            top_folded: head_oid,
            descendants: Vec::new(),
        });
    }

    // Explicit commits or `<from>..<to>` range: resolve chronologically; earliest becomes base_commit
    // (or if range `<base>..<tip>`, the range commits fold into the first commit in the range!).
    let resolved = resolve_commit_specs(repo, &options.targets)?;
    if resolved.len() < 2 {
        // Single commit target `<rev>` -> fold `<rev>` into `<rev>~1`.
        let only = resolved.first().copied().ok_or_else(|| {
            Error::UnsupportedRepository("squash range resolved to no commits".to_owned())
        })?;
        let c = Commit::parse(&reader.read_expected(only, ObjectKind::Commit)?)?;
        if c.parents.len() != 1 {
            return Err(Error::UnsupportedRepository(
                "cannot squash root or merge commit into its parent".to_owned(),
            ));
        }
        let base_commit = c.parents[0];
        if only != head_oid && !merge_base::is_ancestor(&mut reader, &shallow, only, head_oid)? {
            return Err(Error::UnsupportedRepository(format!(
                "commit {only} is not an ancestor of HEAD"
            )));
        }
        let descendants = if only == head_oid {
            Vec::new()
        } else {
            collect_commits_in_range(&mut reader, Some(only), head_oid)?
        };
        return Ok(InternalSquashPlan {
            public: SquashPlan {
                base_commit,
                folded_commits: vec![only],
                staged_into: false,
                descendants_to_replay: descendants.len(),
            },
            head_oid,
            top_folded: only,
            descendants,
        });
    }

    let base_commit = resolved[0];
    let folded_commits = resolved[1..].to_vec();
    let top_folded = *folded_commits.last().unwrap();
    if top_folded != head_oid
        && !merge_base::is_ancestor(&mut reader, &shallow, top_folded, head_oid)?
    {
        return Err(Error::UnsupportedRepository(format!(
            "squash top commit {top_folded} is not an ancestor of HEAD"
        )));
    }
    let descendants = if top_folded == head_oid {
        Vec::new()
    } else {
        collect_commits_in_range(&mut reader, Some(top_folded), head_oid)?
    };
    Ok(InternalSquashPlan {
        public: SquashPlan {
            base_commit,
            folded_commits,
            staged_into: false,
            descendants_to_replay: descendants.len(),
        },
        head_oid,
        top_folded,
        descendants,
    })
}

#[allow(clippy::too_many_lines)]
fn execute_squash(
    repo: &LocalRepository,
    options: &SquashOptions,
    plan: &InternalSquashPlan,
) -> Result<SquashExecResult> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (head_sym, _) = read_head_state(repo)?;
    let committer = resolve_committer(repo)?;

    if plan.public.staged_into {
        let index = read_expanded_index(repo)?;
        let staged_tree = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;
        let base_commit =
            Commit::parse(&reader.read_expected(plan.public.base_commit, ObjectKind::Commit)?)?;
        let msg = options
            .message
            .as_deref()
            .map_or_else(|| base_commit.message.to_vec(), |m| m.as_bytes().to_vec());

        // Fast path: `--into HEAD` is simply amending HEAD with the staged tree!
        if plan.public.base_commit == plan.head_oid {
            let new_oid = write_commit_object(
                repo,
                &objects,
                staged_tree,
                base_commit.parents,
                base_commit.author,
                committer.clone(),
                &msg,
                SignRequest::Configured,
            )?;
            advance_head_ref(
                repo,
                &committer,
                Some(plan.head_oid),
                new_oid,
                "squash --into HEAD",
            )?;
            return Ok(SquashExecResult::Done {
                new_commit: new_oid,
                new_head: new_oid,
            });
        }

        // Earlier commit `--into <rev>`: create a temporary commit for the staged changes on HEAD,
        // then run programmatic rebase over `parent(base)..temp_head` folding `temp_head` right after `base`!
        let author = resolve_author(repo)?;
        let temp_oid = write_commit_object(
            repo,
            &objects,
            staged_tree,
            vec![plan.head_oid],
            author,
            committer.clone(),
            b"fixup! squash-into\n",
            SignRequest::Configured,
        )?;
        advance_head_ref(
            repo,
            &committer,
            Some(plan.head_oid),
            temp_oid,
            "squash: stage temp",
        )?;

        let branch_map = if options.update_refs {
            collect_other_branches_by_oid(repo, head_sym.as_deref().map(Vec::as_slice))?
        } else {
            BTreeMap::new()
        };

        let mut items = Vec::new();
        items.push(TodoItem::Pick {
            oid: plan.public.base_commit.to_hex(),
            subject: first_line(base_commit.message.as_slice()),
        });
        items.push(TodoItem::Fixup {
            oid: temp_oid.to_hex(),
            subject: "squash-into".to_owned(),
            replace_message: options.message.is_some(),
            open_editor: false,
        });
        if let Some(refs_at_base) = branch_map.get(&plan.public.base_commit) {
            for r in refs_at_base {
                items.push(TodoItem::UpdateRef { refname: r.clone() });
            }
        }
        for &desc_oid in &plan.descendants {
            let c = Commit::parse(&reader.read_expected(desc_oid, ObjectKind::Commit)?)?;
            if c.parents.len() > 1 {
                continue;
            }
            items.push(TodoItem::Pick {
                oid: desc_oid.to_hex(),
                subject: first_line(c.message.as_slice()),
            });
            if let Some(refs_here) = branch_map.get(&desc_oid) {
                for r in refs_here {
                    items.push(TodoItem::UpdateRef { refname: r.clone() });
                }
            }
        }
        let onto = base_commit.parents.first().copied();
        let prog = ProgrammaticTodoPlan {
            onto,
            head_name: head_sym,
            orig_head: temp_oid,
            items,
            command_kind: "squash".to_owned(),
        };
        if let DelegatedExit::Failed(reason) = rebase::execute_programmatic_inline(repo, &prog)? {
            return Ok(SquashExecResult::Conflict(reason));
        }
        let (_, new_head) = read_head_state(repo)?;
        let h = new_head.unwrap_or(plan.head_oid);
        return Ok(SquashExecResult::Done {
            new_commit: h,
            new_head: h,
        });
    }

    // Commit-range squash mode.
    let base_commit =
        Commit::parse(&reader.read_expected(plan.public.base_commit, ObjectKind::Commit)?)?;
    let top_commit = Commit::parse(&reader.read_expected(plan.top_folded, ObjectKind::Commit)?)?;

    let final_msg = if let Some(explicit) = &options.message {
        explicit.as_bytes().to_vec()
    } else if options.no_edit {
        base_commit.message.to_vec()
    } else {
        let mut combined = base_commit.message.to_vec();
        for &folded_oid in &plan.public.folded_commits {
            let fc = Commit::parse(&reader.read_expected(folded_oid, ObjectKind::Commit)?)?;
            if !combined.ends_with(b"\n") {
                combined.push(b'\n');
            }
            combined.push(b'\n');
            combined.extend_from_slice(fc.message.as_slice());
        }
        combined
    };

    let squashed_oid = write_commit_object(
        repo,
        &objects,
        top_commit.tree,
        base_commit.parents,
        base_commit.author,
        committer.clone(),
        &final_msg,
        SignRequest::Configured,
    )?;

    if plan.descendants.is_empty() {
        advance_head_ref(
            repo,
            &committer,
            Some(plan.head_oid),
            squashed_oid,
            &format!("squash: {}", &squashed_oid.to_hex()[..7]),
        )?;
        return Ok(SquashExecResult::Done {
            new_commit: squashed_oid,
            new_head: squashed_oid,
        });
    }

    // Replay descendants onto `squashed_oid`.
    let branch_map = if options.update_refs {
        collect_other_branches_by_oid(repo, head_sym.as_deref().map(Vec::as_slice))?
    } else {
        BTreeMap::new()
    };
    let mut items = Vec::new();
    if let Some(refs_at_top) = branch_map.get(&plan.top_folded) {
        for r in refs_at_top {
            items.push(TodoItem::UpdateRef { refname: r.clone() });
        }
    }
    for &desc_oid in &plan.descendants {
        let c = Commit::parse(&reader.read_expected(desc_oid, ObjectKind::Commit)?)?;
        if c.parents.len() > 1 {
            continue;
        }
        items.push(TodoItem::Pick {
            oid: desc_oid.to_hex(),
            subject: first_line(c.message.as_slice()),
        });
        if let Some(refs_here) = branch_map.get(&desc_oid) {
            for r in refs_here {
                items.push(TodoItem::UpdateRef { refname: r.clone() });
            }
        }
    }

    let prog = ProgrammaticTodoPlan {
        onto: Some(squashed_oid),
        head_name: head_sym,
        orig_head: plan.head_oid,
        items,
        command_kind: "squash".to_owned(),
    };
    if let DelegatedExit::Failed(reason) = rebase::execute_programmatic_inline(repo, &prog)? {
        return Ok(SquashExecResult::Conflict(reason));
    }
    let (_, new_head) = read_head_state(repo)?;
    Ok(SquashExecResult::Done {
        new_commit: squashed_oid,
        new_head: new_head.unwrap_or(squashed_oid),
    })
}

fn first_line(bytes: &[u8]) -> String {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    String::from_utf8_lossy(line).trim().to_owned()
}
