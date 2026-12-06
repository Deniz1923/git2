# Milestone 33 — Beyond-Git Ergonomics: `absorb`, `restack`, `split`, `squash` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver four high-leverage beyond-Git stacked and history workflows—`git2 absorb`, `git2 restack`, `git2 split`, and `git2 squash`—built natively on M32's merge/sequencer/`rerere` engine with 100% ordinary Git ref/object compatibility, zero custom ref namespaces, `PATH=""` offline execution, atomic conflict rollback, and one-command `git2 undo`/`redo`.

**Architecture:** All four workflows are pure planning layers over M32's `merge_engine` + `sequencer::run_programmatic_todo` + 4-phase pending journal:
- **`absorb`** (`crates/git2-core/src/absorb.rs`): inspects staged (or `--all` unstaged) hunks, walks the mutable unpushed commit stack (`base..HEAD`, bounded by upstream `@{u}` / remote-tracking refs / `--base <rev>` / default max 10 commits), checks hunk-level commutativity via inverse-patch / 3-way patch commutation against each candidate commit, and either creates `fixup!` commits or (`--and-rebase`) rewrites the stack in one atomic journaled operation.
- **`restack`** (`crates/git2-core/src/restack.rs`): discovers the tree of stacked local descendant branches rooted at a rewritten/advanced base branch (using commit ancestry + `git2` oplog/reflog provenance when a parent branch was amended/rebased, with zero custom Git refs!), computes a topological rebase plan, replays each branch cleanly via M32's native sequencer + `rerere`, and updates all moved branch refs atomically in one undoable operation.
- **`split`** (`crates/git2-core/src/split.rs`): splits `HEAD` or an arbitrary earlier unpushed commit `<rev>` into two (or more) commits using pathspecs (`-- <pathspec>...`) or interactive hunk selection (`-p`, reusing M24's `patch.rs`), then automatically replays descendant commits (and optional `--update-refs`) on top via M32's sequencer.
- **`squash`** (`crates/git2-core/src/squash.rs`): folds one or more commits (`<rev>` into its parent, `<from>..<to>`, or current staged changes `--into <rev>`) cleanly with editor/message composition (`-m`, `--no-edit`, `-e`), replaying descendants atomically in one undoable operation.

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), `git2-core` (`merge_engine`, `sequencer`, `rerere`, `patch`, `diff`, `refs`, `oplog`, `editor`, `transaction`).

**Spec:** [docs/roadmap.md](../../roadmap.md#L412-L425), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D054).

## Global Constraints

- **100% ordinary Git objects & refs:** Zero custom ref namespaces (`refs/git2/*`, `refs/stack/*`, etc. are strictly forbidden). Every commit and branch produced MUST pass `git fsck --full --strict` and work seamlessly with ordinary `git` and remote hosts.
- **100% zero-`git` (`PATH=""`):** Every command executes completely offline without `git` on `PATH`.
- **One-step `git2 undo` / `redo` & atomic rollback:** Even a 5-branch `restack` or multi-commit `absorb --and-rebase` captures one pre-operation view so `git2 undo` restores ALL touched branches, index, and worktree in one command, and conflict `--abort` rolls back every branch atomically.
- **Safety boundaries:** Never silently rewrite pushed commits (refuse commits reachable from any remote-tracking ref unless `--force-pushed` / explicit `--base`), never touch branches checked out in another linked worktree, and support `--dry-run` and `--json` (`schema_version: 1`) on all four commands.

## Review Focus

1. **Ambiguous hunk target in `git2 absorb` (two earlier commits touched the same lines):** `absorb` MUST NOT guess—leave ambiguous hunks unabsorbed (reporting exact reason and competing commit OIDs) and absorb only uniquely-commuting hunks cleanly. Pinned in Task 1.
2. **Parent branch amended/rebased before `git2 restack`:** After `branch-a` is amended from `A1` to `A2`, `branch-b` still points to a child of `A1` (so `A2` is no longer an ancestor of `branch-b`!). `restack` must use `oplog`/reflog provenance (the before/after view pair or reflog old→new OID of `branch-a`) to compute the exact `--onto A2 A1 branch-b` replay rather than replaying `A1`'s commits twice! Pinned in Task 2.
3. **`git2 restack` touching a branch checked out in another linked worktree:** Must detect and refuse BEFORE starting the mutation (preserving M18's checked-out-elsewhere invariant). Pinned in Task 2.
4. **Conflict mid-`split`, mid-`squash`, or mid-`restack`:** Must pause cleanly with M32's native sequencer + `View` v6 conflict state, supporting `--continue` / `--abort` and `git2 recover --rollback` without stranding half-rebased branches. Pinned in Tasks 2, 3, 4.
5. **Empty commit or dirty worktree during `split` / `squash` / `restack`:** Refuse dirty worktrees before mutation (except `absorb`, whose whole job is consuming staged/unstaged changes), and refuse degenerate splits (0 hunks selected or 100% hunks selected) before touching refs. Pinned in Tasks 1, 3, 4.

---

## File Structure

- Create: `crates/git2-core/src/absorb.rs` — hunk commutation analysis, target-commit matcher, fixup creation, and `--and-rebase` atomic rewrite.
- Create: `crates/git2-core/src/restack.rs` — stacked-branch topology discovery (ancestry + oplog/reflog rewrite provenance), topological replay plan, multi-branch `--continue`/`--abort`, and `--dry-run` graph preview.
- Create: `crates/git2-core/src/split.rs` — single-commit splitting (by pathspec or interactive `-p` hunks) + descendant replay.
- Create: `crates/git2-core/src/squash.rs` — commit range / single-commit / staged `--into <rev>` squashing + descendant replay.
- Modify: `crates/git2-core/src/lib.rs`, `crates/git2-core/src/recovery/codec.rs` (add `OperationKind` or command strings `git2:absorb`, `git2:restack`, `git2:split`, `git2:squash`).
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/json_out.rs` — expose `git2 absorb`, `git2 restack`, `git2 split`, `git2 squash` with `--dry-run` and `--json`.
- Test: `crates/git2-core/tests/integration/beyond_git.rs`, `crates/git2-cli/tests/integration/beyond_git_cli.rs` (wired into `main.rs`), plus `release_readiness.rs` `PATH=""` coverage.

---

### Task 1: Native `git2 absorb`

**Files:**
- Create: `crates/git2-core/src/absorb.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Test: `crates/git2-core/tests/integration/beyond_git.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Consumes: `diff` hunk extraction, `patch_codec`, `merge_engine`, `sequencer::run_programmatic_todo`, `refs`
- Produces:
  - `pub struct AbsorbOptions { pub base: Option<String>, pub and_rebase: bool, pub all: bool, pub force_pushed: bool, pub dry_run: bool, pub max_stack: usize }`
  - `pub struct AbsorbPlan { pub assignments: Vec<HunkAssignment>, pub skipped: Vec<SkippedHunk> }`
  - `pub struct AbsorbOutcome { pub plan: AbsorbPlan, pub created_commits: Vec<GitOid>, pub rewritten_head: Option<GitOid>, pub operation_id: Option<ContentId> }`
  - `pub fn absorb(repo: &LocalRepository, options: &AbsorbOptions) -> Result<AbsorbOutcome>`

- [ ] **Step 1: Write failing tests for `absorb` hunk matching, ambiguity skipping, `--and-rebase`, and one-step `undo`**
Test cases:
- `absorb_matches_disjoint_staged_hunks_to_exact_earlier_commits_and_rebases_cleanly`
- `absorb_skips_ambiguous_hunk_touching_two_commits_without_dropping_it_from_index`
- `absorb_refuses_rewriting_pushed_commits_unless_force_pushed`
- `absorb_dry_run_reports_plan_without_modifying_repo`
- `absorb_and_rebase_is_one_step_undoable_and_passes_path_empty_and_git_fsck`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration beyond_git::absorb`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/absorb.rs`**
For each staged hunk `(path, old_range, new_lines)`: walk unpushed stack `C_k .. C_1` backwards; test whether the hunk commutes cleanly past `C_k..C_{i+1}` (patch inverse commutation + no overlapping line range) and touches lines introduced/modified by `C_i`. If exactly one commit matches cleanly, assign hunk to `C_i`; otherwise record `SkippedHunk` with exact reason (`Ambiguous`, `NoMatchingCommit`, `PushedBoundary`, `BinaryOrModeChange`). Apply fixup commits or `--and-rebase` inside one journaled operation.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration beyond_git::absorb`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/absorb.rs crates/git2-core/src/lib.rs crates/git2-core/tests/integration/
git commit -m "feat(m33): implement native git2 absorb with hunk commutation and single-undo rebase"
```

---

### Task 2: Native `git2 restack` (Stacked Descendant Branch Synchronization)

**Files:**
- Create: `crates/git2-core/src/restack.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Test: `crates/git2-core/tests/integration/beyond_git.rs`

**Interfaces:**
- Consumes: `plumbing::merge_base`, `oplog`, `reflog`, `sequencer`, `rerere`, `repository` (worktree branch-checkout check)
- Produces:
  - `pub struct RestackOptions { pub base: Option<String>, pub branches: Vec<String>, pub dry_run: bool, pub continue_op: bool, pub abort_op: bool }`
  - `pub struct RestackStep { pub branch: BString, pub old_tip: GitOid, pub old_base: GitOid, pub new_base: GitOid }`
  - `pub struct RestackOutcome { pub status: HistoryStatus, pub updated_branches: Vec<(BString, GitOid, GitOid)>, pub conflicts: Vec<BString>, pub operation_id: Option<ContentId> }`
  - `pub fn restack(repo: &LocalRepository, options: &RestackOptions) -> Result<RestackOutcome>`

- [ ] **Step 1: Write failing tests for multi-branch `restack`, amend/rebase provenance, conflicts, and linked-worktree guard**
Test cases:
- `restack_replays_three_level_stack_after_base_branch_amended` (`main -> feat-1 -> feat-2 -> feat-3`; amend `feat-1`; `git2 restack` cleanly rebases `feat-2` onto new `feat-1` and `feat-3` onto new `feat-2` without duplicating old `feat-1` commit!)
- `restack_handles_branching_dag_of_descendant_branches` (`feat-1` has two children `feat-2a` and `feat-2b`)
- `restack_conflict_pauses_and_abort_atomically_restores_all_branches_and_head`
- `restack_continue_finishes_and_records_single_undoable_operation_restoring_entire_stack`
- `restack_refuses_when_descendant_branch_is_checked_out_in_another_worktree`
- `restack_creates_zero_custom_refs_and_passes_git_push_mirror_privacy`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration beyond_git::restack`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/restack.rs`**
Discover stacked relationships using:
1. Direct commit ancestry among local unpushed branches, PLUS
2. Rewrite provenance from `oplog` (before/after view ref maps) and reflog (`old_oid -> new_oid` for amended/rebased parent branches) so rewritten parent tips map cleanly to `--onto <new_parent_tip> <old_parent_tip> <child_branch>`.
Execute in topological order through M32's sequencer + `rerere` under one `before_view`, keeping `HEAD` on the user's original branch when finished.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration beyond_git::restack`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/restack.rs crates/git2-core/src/lib.rs crates/git2-core/tests/integration/beyond_git.rs
git commit -m "feat(m33): implement native git2 restack with rewrite-provenance stack discovery"
```

---

### Task 3: Native `git2 split` & `git2 squash`

**Files:**
- Create: `crates/git2-core/src/split.rs`, `crates/git2-core/src/squash.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Test: `crates/git2-core/tests/integration/beyond_git.rs`

**Interfaces:**
- Consumes: `patch` (interactive hunk selection), `pathspec`, `commit`, `editor`, `sequencer`, `merge_engine`
- Produces:
  - `pub struct SplitOptions { pub target: Option<String>, pub paths: Vec<OsString>, pub patch: bool, pub first_message: Option<String>, pub second_message: Option<String>, pub update_refs: bool, pub dry_run: bool }`
  - `pub fn split(repo: &LocalRepository, options: &SplitOptions) -> Result<SplitOutcome>`
  - `pub struct SquashOptions { pub targets: Vec<String>, pub into: Option<String>, pub message: Option<String>, pub no_edit: bool, pub update_refs: bool, pub dry_run: bool }`
  - `pub fn squash(repo: &LocalRepository, options: &SquashOptions) -> Result<SquashOutcome>`

- [ ] **Step 1: Write failing tests for `split` (pathspec & scripted `-p`) and `squash` (HEAD, range, and `--into <rev>`)**
Test cases:
- `split_head_by_pathspec_produces_two_commits_with_exact_combined_tree`
- `split_earlier_commit_with_scripted_patch_hunks_replays_descendants_and_update_refs`
- `split_refuses_empty_or_all_selected_split_before_mutation`
- `squash_head_into_parent_and_squash_range_with_message_and_descendant_replay`
- `squash_staged_changes_into_earlier_commit_and_one_step_undo_redo`
- `split_and_squash_failpoint_crash_recovery_and_path_empty`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration beyond_git::split_squash`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/split.rs` and `crates/git2-core/src/squash.rs`**
Reuse `patch.rs` scripted/interactive hunk selector for `split -p`, `editor.rs` for commit message authoring, and `sequencer.rs` for descendant replay + `--update-refs` inside one journaled operation.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration beyond_git::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/split.rs crates/git2-core/src/squash.rs crates/git2-core/src/lib.rs crates/git2-core/tests/integration/beyond_git.rs
git commit -m "feat(m33): implement native git2 split and git2 squash"
```

---

### Task 4: CLI Wiring, `--json` Schemas, `PATH=""` Matrix & Docs Lockstep

**Files:**
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/json_out.rs`
- Test: `crates/git2-cli/tests/integration/beyond_git_cli.rs`, `crates/git2-cli/tests/integration/main.rs`, `release_readiness.rs`
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/decisions.md` (add D054), `docs/roadmap.md`, `docs/runbook.md`, `CHANGELOG.md`

- [ ] **Step 1: Write failing CLI tests for `absorb`, `restack`, `split`, `squash` (`--dry-run`, `--json`, `--continue`/`--abort`, `PATH=""`, `git push --mirror` privacy)**

- [ ] **Step 2: Run CLI tests to verify failure**
Run: `cargo test -p git2-cli --test integration beyond_git_cli::`
Expected: FAIL.

- [ ] **Step 3: Wire CLI commands, JSON schemas (`schema_version: 1`), completions/manpages, and docs + ADR D054**

- [ ] **Step 4: Run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.`

- [ ] **Step 5: Commit**
```bash
git add crates/git2-cli/ docs/ README.md CHANGELOG.md
git commit -m "feat(m33): wire beyond-git CLI commands, JSON output, docs, and ADR D054"
```
