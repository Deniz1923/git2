//! Native `git2 absorb`: automatically route staged (or `--all`) hunks into the exact
//! unpushed stack commit that owns those lines as `fixup!` commits (or `--and-rebase`
//! atomically in one undoable operation).
//!
//! Ambiguous hunks (touching lines owned by 2+ commits in the stack, or failing clean
//! commutativity past intervening commits) are NEVER guessed: they stay unabsorbed in the
//! index/worktree and are reported with competing commit OIDs.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;

use bstr::{BString, ByteSlice};
use gix::diff::blob::{Algorithm, Diff, InternedInput, sources};

use crate::delegate::{self, DelegateStatus};
use crate::merge_engine::{self, ConflictStyle, MergedIndexEntry, MergedWorktreeEntry};
use crate::object::{Commit, GitOid, ObjectKind, RawObject};
use crate::plumbing::merge_base;
use crate::rebase::{self, ProgrammaticTodoPlan, TodoItem};
use crate::recovery::{ContentId, MAX_CAS_BYTES};
use crate::repository::LocalRepository;
use crate::sequencer::{
    advance_head_ref, apply_worktree_and_index, flatten_commit_tree, read_expanded_index,
    read_head_state, read_shallow_set, resolve_author, resolve_commit_strict, resolve_committer,
    write_commit_object, write_index_with_stats, write_tree_from_stage0_index,
};
use crate::signing::SignRequest;
use crate::store::ObjectStore;
use crate::transaction::{DelegatedExit, Failpoint};
use crate::{Error, Result};

const MAX_OBJECT_BYTES: usize = MAX_CAS_BYTES;
const DEFAULT_MAX_STACK: usize = 20;

/// Options for [`absorb`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct AbsorbOptions {
    /// Explicit base revision bounding the mutable stack (`<base>..HEAD`).
    pub base: Option<String>,
    /// Immediately run a programmatic autosquash rebase to fold the created `fixup!` commits.
    pub and_rebase: bool,
    /// Absorb unstaged modifications to tracked files in addition to staged changes.
    pub all: bool,
    /// Override the pushed-commit safety boundary (`refs/remotes/*`).
    pub force_pushed: bool,
    /// Compute and return the plan without mutating the repository.
    pub dry_run: bool,
    /// Maximum number of commits walked in the mutable stack.
    pub max_stack: usize,
}

impl Default for AbsorbOptions {
    fn default() -> Self {
        Self {
            base: None,
            and_rebase: false,
            all: false,
            force_pushed: false,
            dry_run: false,
            max_stack: DEFAULT_MAX_STACK,
        }
    }
}

/// One hunk uniquely assigned to a stack commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsorbAssignment {
    pub path: BString,
    pub hunk_header: String,
    pub target_commit: GitOid,
    pub target_subject: String,
}

/// One hunk left unabsorbed because it was ambiguous, non-commuting, or unowned in the stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsorbSkipped {
    pub path: BString,
    pub hunk_header: String,
    pub reason: String,
    pub competing_commits: Vec<GitOid>,
}

/// Read-only preview of what [`absorb`] will assign and skip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AbsorbPlan {
    /// Mutable commits in chronological (oldest-first) order.
    pub stack: Vec<GitOid>,
    /// Hunks uniquely assigned to a stack commit.
    pub assignments: Vec<AbsorbAssignment>,
    /// Hunks intentionally left untouched in the index/worktree.
    pub skipped: Vec<AbsorbSkipped>,
}

/// Outcome returned by [`absorb`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsorbOutcome {
    pub plan: AbsorbPlan,
    pub created_commits: Vec<GitOid>,
    pub rewritten_head: Option<GitOid>,
    pub operation_id: Option<ContentId>,
}

#[derive(Debug, Clone)]
struct LineHunk {
    old_start: usize, // 0-based line index in `before`
    old_end: usize,   // exclusive
    new_lines: Vec<Vec<u8>>,
    header: String,
}

/// Compute an absorb plan without modifying repository state.
///
/// # Errors
///
/// Returns an error if `HEAD` is unborn or pushed (without `--base`/`--force`), or if reading
/// objects/index fails.
pub fn plan(repo: &LocalRepository, options: &AbsorbOptions) -> Result<AbsorbPlan> {
    let internal = compute_internal_plan(repo, options)?;
    Ok(internal.public)
}

/// Execute `git2 absorb` (or return a dry-run preview) inside one undoable recovery operation.
///
/// # Errors
///
/// Returns an error if preconditions fail, the repository is unadopted, or object/ref writes fail.
pub fn absorb(repo: &LocalRepository, options: &AbsorbOptions) -> Result<AbsorbOutcome> {
    absorb_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn absorb_with_hook(
    repo: &LocalRepository,
    options: &AbsorbOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<AbsorbOutcome> {
    let internal = compute_internal_plan(repo, options)?;
    if options.dry_run || internal.public.assignments.is_empty() {
        return Ok(AbsorbOutcome {
            plan: internal.public,
            created_commits: Vec::new(),
            rewritten_head: None,
            operation_id: None,
        });
    }

    let mut recorded = String::from("absorb");
    if options.and_rebase {
        recorded.push_str(" --and-rebase");
    }
    if options.all {
        recorded.push_str(" --all");
    }
    if let Some(base) = &options.base {
        recorded.push_str(" --base ");
        recorded.push_str(base);
    }

    let workdir = repo.workdir().to_path_buf();
    let opts = options.clone();
    let public_plan = internal.public.clone();
    let created_cell = std::sync::Arc::new(std::sync::Mutex::new(Vec::<GitOid>::new()));
    let created_ref = std::sync::Arc::clone(&created_cell);
    let rewritten_cell = std::sync::Arc::new(std::sync::Mutex::new(None::<GitOid>));
    let rewritten_ref = std::sync::Arc::clone(&rewritten_cell);

    let outcome = delegate::run_native_with_conflict_journal(
        repo,
        "absorb",
        BString::from(recorded),
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            let (created, rewritten) = execute_absorb(&live, &opts, &internal)?;
            *created_ref.lock().unwrap() = created;
            *rewritten_ref.lock().unwrap() = rewritten;
            Ok(DelegatedExit::Success)
        },
    )?;

    if outcome.status == DelegateStatus::Stopped {
        return Err(Error::UnsupportedRepository(
            "absorb stopped due to a conflict during --and-rebase; resolve conflicts and run `git2 rebase --continue` or `git2 rebase --abort`".to_owned(),
        ));
    }

    Ok(AbsorbOutcome {
        plan: public_plan,
        created_commits: created_cell.lock().unwrap().clone(),
        rewritten_head: *rewritten_cell.lock().unwrap(),
        operation_id: outcome.operation_id,
    })
}

struct InternalAbsorbPlan {
    public: AbsorbPlan,
    stack_base: Option<GitOid>,
    /// Map `(target_commit, path) -> Vec<LineHunk>` assigned to that commit.
    assigned_by_commit: BTreeMap<GitOid, BTreeMap<BString, Vec<LineHunk>>>,
    /// Map `path -> (head_bytes, remaining_unabsorbed_bytes, mode)` for every changed file.
    file_states: BTreeMap<BString, (Vec<u8>, Vec<u8>, u32)>,
    /// Commit subjects for formatting `fixup! <subject>`.
    subjects: BTreeMap<GitOid, String>,
}

#[allow(clippy::too_many_lines)]
fn compute_internal_plan(
    repo: &LocalRepository,
    options: &AbsorbOptions,
) -> Result<InternalAbsorbPlan> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot absorb on an unborn HEAD".to_owned())
    })?;

    let (stack, stack_base) = collect_mutable_stack(repo, &mut reader, head_oid, options)?;

    // Read HEAD tree and candidate changes (staged index, or worktree if `--all`).
    let head_tree = flatten_commit_tree(&mut reader, head_oid)?;
    let index = read_expanded_index(repo)?;
    let mut target_files: BTreeMap<BString, (u32, Vec<u8>)> = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage_raw() != 0 || entry.mode.bits() == 0o160_000 {
            continue;
        }
        let path = BString::from(entry.path(&index).as_bytes());
        let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
        let data = if options.all {
            let full = repo.workdir().join(OsStr::from_bytes(path.as_slice()));
            if full.is_file() {
                fs::read(&full)?
            } else {
                reader.read_expected(oid, ObjectKind::Blob)?
            }
        } else {
            reader.read_expected(oid, ObjectKind::Blob)?
        };
        target_files.insert(path, (entry.mode.bits(), data));
    }

    // Load commit trees and subjects for the stack.
    let mut subjects = BTreeMap::new();
    let mut commit_trees: BTreeMap<GitOid, BTreeMap<BString, (u32, GitOid)>> = BTreeMap::new();
    let mut parent_trees: BTreeMap<GitOid, BTreeMap<BString, (u32, GitOid)>> = BTreeMap::new();
    for &cid in &stack {
        let c = Commit::parse(&reader.read_expected(cid, ObjectKind::Commit)?)?;
        let subj = first_line(c.message.as_slice());
        subjects.insert(cid, subj);
        commit_trees.insert(cid, flatten_commit_tree(&mut reader, cid)?);
        let ptree = match c.parents.first().copied() {
            Some(p) => flatten_commit_tree(&mut reader, p)?,
            None => BTreeMap::new(),
        };
        parent_trees.insert(cid, ptree);
    }

    let mut assignments = Vec::new();
    let mut skipped = Vec::new();
    let mut assigned_by_commit: BTreeMap<GitOid, BTreeMap<BString, Vec<LineHunk>>> =
        BTreeMap::new();
    let mut file_states: BTreeMap<BString, (Vec<u8>, Vec<u8>, u32)> = BTreeMap::new();

    for (path, (mode, new_bytes)) in &target_files {
        let Some(&(_, head_blob_oid)) = head_tree.get(path) else {
            // Newly added file not in HEAD — cannot absorb into an earlier commit unambiguously.
            skipped.push(AbsorbSkipped {
                path: path.clone(),
                hunk_header: "new file".to_owned(),
                reason: "newly added file is not present in HEAD".to_owned(),
                competing_commits: Vec::new(),
            });
            continue;
        };
        let head_bytes = reader.read_expected(head_blob_oid, ObjectKind::Blob)?;
        if head_bytes == *new_bytes {
            continue;
        }
        if head_bytes.contains(&0) || new_bytes.contains(&0) {
            skipped.push(AbsorbSkipped {
                path: path.clone(),
                hunk_header: "binary".to_owned(),
                reason: "binary files are not absorbed automatically".to_owned(),
                competing_commits: Vec::new(),
            });
            continue;
        }

        let hunks = compute_line_hunks(&head_bytes, new_bytes);
        if hunks.is_empty() {
            continue;
        }

        // Preload file bytes across the stack for this path.
        let mut stack_file_versions: Vec<(GitOid, Vec<u8>, Vec<u8>)> = Vec::new();
        for &cid in &stack {
            let before_b = parent_trees[&cid]
                .get(path)
                .and_then(|&(_, oid)| reader.read_expected(oid, ObjectKind::Blob).ok())
                .unwrap_or_default();
            let after_b = commit_trees[&cid]
                .get(path)
                .and_then(|&(_, oid)| reader.read_expected(oid, ObjectKind::Blob).ok())
                .unwrap_or_default();
            stack_file_versions.push((cid, before_b, after_b));
        }

        let mut remaining_hunks = Vec::new();
        for hunk in hunks {
            let mut candidates = Vec::new();
            for (idx, (cid, before_b, after_b)) in stack_file_versions.iter().enumerate() {
                if before_b == after_b {
                    continue;
                }
                // Check if this commit modified lines overlapping the hunk's region in HEAD,
                // or is the commit whose diff fails to commute cleanly with `hunk` (i.e. `hunk`
                // directly depends on/modifies lines introduced by `cid`!).
                let single_hunk_bytes = apply_hunks(&head_bytes, std::slice::from_ref(&hunk));
                // Check commutativity of `single_hunk_bytes` (diff `head_bytes -> single_hunk_bytes`)
                // against every commit AFTER `cid` (indices `idx+1..stack.len()`).
                let touches_cid = commit_touches_hunk(
                    &head_bytes,
                    &single_hunk_bytes,
                    before_b,
                    after_b,
                    &stack_file_versions[idx + 1..],
                );
                if touches_cid {
                    candidates.push((*cid, idx));
                }
            }

            if candidates.len() == 1 {
                let (target_cid, target_idx) = candidates[0];
                // Verify clean commutativity past all commits newer than `target_cid`.
                let single_hunk_bytes = apply_hunks(&head_bytes, std::slice::from_ref(&hunk));
                if hunk_commutes_cleanly(
                    &head_bytes,
                    &single_hunk_bytes,
                    &stack_file_versions[target_idx].2,
                ) {
                    assignments.push(AbsorbAssignment {
                        path: path.clone(),
                        hunk_header: hunk.header.clone(),
                        target_commit: target_cid,
                        target_subject: subjects[&target_cid].clone(),
                    });
                    assigned_by_commit
                        .entry(target_cid)
                        .or_default()
                        .entry(path.clone())
                        .or_default()
                        .push(hunk);
                } else {
                    skipped.push(AbsorbSkipped {
                        path: path.clone(),
                        hunk_header: hunk.header.clone(),
                        reason: "hunk does not commute cleanly past newer commits".to_owned(),
                        competing_commits: vec![target_cid],
                    });
                    remaining_hunks.push(hunk);
                }
            } else if candidates.is_empty() {
                skipped.push(AbsorbSkipped {
                    path: path.clone(),
                    hunk_header: hunk.header.clone(),
                    reason: "no commit in the mutable stack owns these lines".to_owned(),
                    competing_commits: Vec::new(),
                });
                remaining_hunks.push(hunk);
            } else {
                skipped.push(AbsorbSkipped {
                    path: path.clone(),
                    hunk_header: hunk.header.clone(),
                    reason: "ambiguous: hunk overlaps changes from multiple commits in stack"
                        .to_owned(),
                    competing_commits: candidates.into_iter().map(|(c, _)| c).collect(),
                });
                remaining_hunks.push(hunk);
            }
        }

        let remaining_bytes = apply_hunks(&head_bytes, &remaining_hunks);
        file_states.insert(path.clone(), (head_bytes, remaining_bytes, *mode));
    }

    Ok(InternalAbsorbPlan {
        public: AbsorbPlan {
            stack,
            assignments,
            skipped,
        },
        stack_base,
        assigned_by_commit,
        file_states,
        subjects,
    })
}

/// Return true if a commit's change (`before_b -> after_b`) touches lines overlapping `hunk`.
///
/// Uses a clean reverse-3-way commutativity probe: moving the hunk (`head -> head_with_hunk`)
/// backwards across `after_b -> before_b` conflicts (or changes the same lines) iff `before_b -> after_b`
/// owns those lines!
fn commit_touches_hunk(
    head_bytes: &[u8],
    head_with_hunk: &[u8],
    commit_before: &[u8],
    commit_after: &[u8],
    later_commits: &[(GitOid, Vec<u8>, Vec<u8>)],
) -> bool {
    // First shift the hunk back through `later_commits` to `commit_after` if possible.
    let (hunk_on_after, ok) = if later_commits.is_empty() {
        (head_with_hunk.to_vec(), true)
    } else {
        merge_engine::merge_blobs(
            head_bytes,
            commit_after,
            head_with_hunk,
            ("head", "after", "hunk"),
            ConflictStyle::Merge,
            None,
        )
    };
    if !ok {
        // An intervening commit modified the same lines — check if THIS commit also touched the region.
        let c_hunks = compute_line_hunks(commit_before, commit_after);
        let h_hunks = compute_line_hunks(head_bytes, head_with_hunk);
        return c_hunks.iter().any(|ch| {
            h_hunks.iter().any(|hh| {
                ranges_overlap_or_touch(ch.old_start, ch.old_end, hh.old_start, hh.old_end)
            })
        });
    }
    // Now try to commute `hunk_on_after` backwards past `commit_after -> commit_before`.
    // If commuting backwards CONFLICTS, then this commit directly modified/created the hunk's lines!
    let (_, commutes_past_commit) = merge_engine::merge_blobs(
        commit_after,
        commit_before,
        &hunk_on_after,
        ("after", "before", "hunk"),
        ConflictStyle::Merge,
        None,
    );
    !commutes_past_commit
}

fn hunk_commutes_cleanly(head_bytes: &[u8], head_with_hunk: &[u8], target_after: &[u8]) -> bool {
    let (_, clean) = merge_engine::merge_blobs(
        head_bytes,
        target_after,
        head_with_hunk,
        ("head", "target", "hunk"),
        ConflictStyle::Merge,
        None,
    );
    clean
}

fn ranges_overlap_or_touch(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    let a_hi = a_end.max(a_start + 1);
    let b_hi = b_end.max(b_start + 1);
    a_start <= b_hi && b_start <= a_hi
}

#[allow(clippy::too_many_lines)]
fn execute_absorb(
    repo: &LocalRepository,
    options: &AbsorbOptions,
    plan: &InternalAbsorbPlan,
) -> Result<(Vec<GitOid>, Option<GitOid>)> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (head_sym, head_oid_opt) = read_head_state(repo)?;
    let mut cur_head = head_oid_opt
        .ok_or_else(|| Error::UnsupportedRepository("cannot absorb on unborn HEAD".to_owned()))?;
    let orig_head = cur_head;

    // Maintain a running map of the committed tree (starting from HEAD tree) as we append
    // one `fixup! <subject>` commit per target commit.
    let mut running_tree = flatten_commit_tree(&mut reader, cur_head)?;
    let mut running_bytes: BTreeMap<BString, Vec<u8>> = BTreeMap::new();
    for (path, (head_b, _, _)) in &plan.file_states {
        running_bytes.insert(path.clone(), head_b.clone());
    }

    let author = resolve_author(repo)?;
    let committer = resolve_committer(repo)?;
    let mut created_commits = Vec::new();

    // Emit fixup! commits in stack order (oldest target first).
    for &target_oid in &plan.public.stack {
        let Some(file_hunks) = plan.assigned_by_commit.get(&target_oid) else {
            continue;
        };
        for (path, hunks) in file_hunks {
            let head_b = &plan.file_states[path].0;
            let cur_b = &running_bytes[path];
            let hunk_delta = apply_hunks(head_b, hunks);
            let (updated, clean) = merge_engine::merge_blobs(
                head_b,
                cur_b,
                &hunk_delta,
                ("head", "cur", "hunk"),
                ConflictStyle::Merge,
                None,
            );
            if !clean {
                return Err(Error::UnsupportedRepository(format!(
                    "internal conflict applying absorbed hunks to {}",
                    String::from_utf8_lossy(path.as_slice())
                )));
            }
            let blob_oid = objects.write(&RawObject {
                kind: ObjectKind::Blob,
                data: updated.clone(),
            })?;
            let mode = plan.file_states[path].2;
            running_tree.insert(path.clone(), (mode, blob_oid));
            running_bytes.insert(path.clone(), updated);
        }

        // Write tree and `fixup! <subject>` commit.
        let mut idx_state = gix::index::State::new(repo.object_format().to_gix());
        for (path, &(mode, oid)) in &running_tree {
            let gix_mode = match mode {
                0o100_755 => gix::index::entry::Mode::FILE_EXECUTABLE,
                0o120_000 => gix::index::entry::Mode::SYMLINK,
                0o160_000 => gix::index::entry::Mode::COMMIT,
                _ => gix::index::entry::Mode::FILE,
            };
            idx_state.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                gix::ObjectId::from_bytes_or_panic(oid.as_slice()),
                gix::index::entry::Flags::empty(),
                gix_mode,
                path.as_bstr(),
            );
        }
        idx_state.sort_entries();
        let tree_oid = write_tree_from_stage0_index(&objects, &idx_state, repo.object_format())?;
        let msg = format!("fixup! {}\n", plan.subjects[&target_oid]);
        let fixup_oid = write_commit_object(
            repo,
            &objects,
            tree_oid,
            vec![cur_head],
            author.clone(),
            committer.clone(),
            msg.as_bytes(),
            SignRequest::Configured,
        )?;
        advance_head_ref(
            repo,
            &committer,
            Some(cur_head),
            fixup_oid,
            &format!("absorb: fixup! {}", plan.subjects[&target_oid]),
        )?;
        cur_head = fixup_oid;
        created_commits.push(fixup_oid);
    }

    // Update index so absorbed hunks are now clean against `cur_head`, while unabsorbed
    // (skipped) hunks remain staged/dirty on top of `cur_head`!
    let mut final_index_entries = Vec::new();
    let mut worktree_updates: BTreeMap<BString, MergedWorktreeEntry> = BTreeMap::new();
    let mut final_skipped_files = BTreeSet::new();
    for (path, &(mode, oid)) in &running_tree {
        if let Some((head_b, remaining_b, _)) = plan.file_states.get(path) {
            // Merge any remaining unabsorbed hunks onto the new committed file `running_bytes[path]`.
            let cur_b = &running_bytes[path];
            let (final_b, _) = merge_engine::merge_blobs(
                head_b,
                cur_b,
                remaining_b,
                ("head", "absorbed", "remaining"),
                ConflictStyle::Merge,
                None,
            );
            let staged_oid = if final_b == *cur_b {
                oid
            } else {
                final_skipped_files.insert(path.clone());
                objects.write(&RawObject {
                    kind: ObjectKind::Blob,
                    data: final_b.clone(),
                })?
            };
            final_index_entries.push(MergedIndexEntry {
                path: path.clone(),
                mode,
                oid: if options.all { oid } else { staged_oid },
                stage: 0,
            });
            worktree_updates.insert(
                path.clone(),
                MergedWorktreeEntry {
                    mode,
                    oid: staged_oid,
                    data: final_b,
                },
            );
        } else {
            final_index_entries.push(MergedIndexEntry {
                path: path.clone(),
                mode,
                oid,
                stage: 0,
            });
        }
    }

    // Preserve any newly added staged files that weren't in `HEAD`.
    let old_index = read_expanded_index(repo)?;
    let existing_paths: BTreeSet<BString> =
        final_index_entries.iter().map(|e| e.path.clone()).collect();
    for entry in old_index.entries() {
        let p = BString::from(entry.path(&old_index).as_bytes());
        if !existing_paths.contains(&p) {
            let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
            final_index_entries.push(MergedIndexEntry {
                path: p,
                mode: entry.mode.bits(),
                oid,
                stage: u8::try_from(entry.stage_raw()).unwrap_or(0),
            });
        }
    }
    write_index_with_stats(repo, &final_index_entries, &BTreeSet::new())?;

    // If `--and-rebase` was requested and no unabsorbed staged changes block rebase, fold now!
    let mut rewritten_head = None;
    if options.and_rebase {
        if !final_skipped_files.is_empty() {
            return Err(Error::UnsupportedRepository(
                "cannot run `--and-rebase` while unabsorbed hunks remain in the index; commit/stash them or run without `--and-rebase`".to_owned(),
            ));
        }
        // Build autosquashed todo list over `stack + created_commits`.
        let mut raw_items = Vec::new();
        for &cid in &plan.public.stack {
            raw_items.push(TodoItem::Pick {
                oid: cid.to_hex(),
                subject: plan.subjects[&cid].clone(),
            });
        }
        for &fid in &created_commits {
            let c = Commit::parse(&reader.read_expected(fid, ObjectKind::Commit)?)?;
            raw_items.push(TodoItem::Pick {
                oid: fid.to_hex(),
                subject: first_line(c.message.as_slice()),
            });
        }
        let items = rebase::apply_autosquash(raw_items);
        let prog = ProgrammaticTodoPlan {
            onto: plan.stack_base,
            head_name: head_sym,
            orig_head: cur_head,
            items,
            command_kind: "absorb".to_owned(),
        };
        let exit = rebase::execute_programmatic_inline(repo, &prog)?;
        if let DelegatedExit::Failed(reason) = exit {
            return Err(Error::UnsupportedRepository(reason));
        }
        let (_, new_h) = read_head_state(repo)?;
        rewritten_head = new_h;
        let _ = (orig_head, worktree_updates);
    } else if !worktree_updates.is_empty() {
        // Ensure worktree reflects `final_b` for touched files while keeping other files untouched.
        let mut minimal_old = BTreeMap::new();
        for path in worktree_updates.keys() {
            if let Some(&v) = running_tree.get(path) {
                minimal_old.insert(path.clone(), v);
            }
        }
        let force: BTreeSet<BString> = worktree_updates.keys().cloned().collect();
        apply_worktree_and_index(
            repo,
            &minimal_old,
            &worktree_updates,
            &final_index_entries,
            &force,
        )?;
    }

    Ok((created_commits, rewritten_head))
}

fn collect_mutable_stack(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    head_oid: GitOid,
    options: &AbsorbOptions,
) -> Result<(Vec<GitOid>, Option<GitOid>)> {
    let shallow = read_shallow_set(repo)?;

    if let Some(base_rev) = &options.base {
        let base_oid = resolve_commit_strict(repo, base_rev)?;
        if !merge_base::is_ancestor(reader, &shallow, base_oid, head_oid)? {
            return Err(Error::UnsupportedRepository(format!(
                "absorb --base {base_rev:?} is not an ancestor of HEAD"
            )));
        }
        let mut rev_stack = Vec::new();
        let mut cur = head_oid;
        while cur != base_oid && rev_stack.len() < options.max_stack {
            let c = Commit::parse(&reader.read_expected(cur, ObjectKind::Commit)?)?;
            if c.parents.len() > 1 {
                break;
            }
            rev_stack.push(cur);
            match c.parents.first().copied() {
                Some(p) => cur = p,
                None => break,
            }
        }
        rev_stack.reverse();
        return Ok((rev_stack, Some(cur)));
    }

    // Collect remote-tracking branch tips as the pushed boundary.
    let remote_tips: Vec<GitOid> = if options.force_pushed {
        Vec::new()
    } else {
        crate::branch::list(repo)?
            .remote_branches
            .into_iter()
            .map(|b| b.oid)
            .collect()
    };

    let is_pushed = |oid: GitOid, r: &mut crate::store::BoundedReader| -> Result<bool> {
        for &tip in &remote_tips {
            if merge_base::is_ancestor(r, &shallow, oid, tip)? {
                return Ok(true);
            }
        }
        Ok(false)
    };

    if !options.force_pushed && !remote_tips.is_empty() && is_pushed(head_oid, reader)? {
        return Err(Error::UnsupportedRepository(
            "HEAD is already reachable from a remote-tracking branch; pass `--base <rev>` or `--force` to absorb into pushed commits".to_owned(),
        ));
    }

    let mut rev_stack = Vec::new();
    let mut cur = Some(head_oid);
    while let Some(cid) = cur {
        if rev_stack.len() >= options.max_stack {
            break;
        }
        if !options.force_pushed && !remote_tips.is_empty() && is_pushed(cid, reader)? {
            break;
        }
        let c = Commit::parse(&reader.read_expected(cid, ObjectKind::Commit)?)?;
        if c.parents.len() > 1 {
            break;
        }
        rev_stack.push(cid);
        cur = c.parents.first().copied();
    }
    rev_stack.reverse();
    Ok((rev_stack, cur))
}

fn compute_line_hunks(before: &[u8], after: &[u8]) -> Vec<LineHunk> {
    let input = InternedInput::new(sources::byte_lines(before), sources::byte_lines(after));
    let diff = Diff::compute(Algorithm::Histogram, &input);
    let after_lines: Vec<Vec<u8>> = after
        .split_inclusive(|&b| b == b'\n')
        .map(<[u8]>::to_vec)
        .collect();
    let mut hunks = Vec::new();
    for hunk in diff.hunks() {
        let old_start = hunk.before.start as usize;
        let old_end = hunk.before.end as usize;
        let new_start = hunk.after.start as usize;
        let new_end = hunk.after.end as usize;
        let new_lines = after_lines[new_start..new_end].to_vec();
        let header = format!(
            "@@ -{},{} +{},{} @@",
            old_start + 1,
            old_end - old_start,
            new_start + 1,
            new_end - new_start
        );
        hunks.push(LineHunk {
            old_start,
            old_end,
            new_lines,
            header,
        });
    }
    hunks
}

fn apply_hunks(before: &[u8], hunks: &[LineHunk]) -> Vec<u8> {
    let before_lines: Vec<&[u8]> = before.split_inclusive(|&b| b == b'\n').collect();
    let mut out = Vec::with_capacity(before.len());
    let mut cursor = 0usize;
    for hunk in hunks {
        let start = hunk.old_start.min(before_lines.len());
        let end = hunk.old_end.min(before_lines.len());
        for line in &before_lines[cursor..start] {
            out.extend_from_slice(line);
        }
        for line in &hunk.new_lines {
            out.extend_from_slice(line);
        }
        cursor = end;
    }
    for line in &before_lines[cursor..] {
        out.extend_from_slice(line);
    }
    out
}

fn first_line(bytes: &[u8]) -> String {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    String::from_utf8_lossy(line).trim().to_owned()
}
