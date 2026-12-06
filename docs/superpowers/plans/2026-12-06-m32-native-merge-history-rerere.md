# Milestone 32 — Native Local History, ORT Merge Engine, Conflict Views & `rerere` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate the final local dependency on installed `git` by implementing a native Rust ORT-style rename-aware three-way merge engine, native `merge`/`cherry-pick`/`revert`/`rebase` (including interactive `rebase -i` todo execution, `--autosquash`, `--exec`, `--root`, `--update-refs`, `--rebase-merges`), multi-stage index conflict views (`git2-view\0\x06`), and native `git2 rerere`—achieving a **100% zero-`git` local binary (`PATH=""`)** while preserving full Git interoperability and atomic recovery.

**Architecture:** Build `crates/git2-core/src/merge_engine.rs` on `gix-merge` (already compiled in `Cargo.lock`) plus `git2-core::plumbing::merge_base` (M30) for recursive virtual-merge-base (criss-cross) resolution, rename detection (`-M` / directory rename heuristics), three-way blob merging with `merge.conflictStyle = merge|diff3|zdiff3`, binary/symlink/mode/D-F conflict classification, and multi-stage index generation (stages 1=base, 2=ours, 3=theirs). Replace `crates/git2-core/src/history.rs`'s delegated `pending/delegated` calls with a native sequencer (`crates/git2-core/src/sequencer.rs`) running inside the 4-phase pending journal (using `Action::WritePseudoFile` tag `15` for Git-compatible `MERGE_HEAD`, `MERGE_MSG`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge/*`, `sequencer/*`). Introduce additive `git2-view\0\x06` so mid-conflict multi-stage indexes and conflict metadata can be captured cleanly in recovery views (amending D021 and lifting the "views require a resolved index" limitation), enabling `git2 checkpoint`, `git2 undo`, and `git2 restore --view` even across conflict states. Add native `crates/git2-core/src/rerere.rs` operating on standard `.git/rr-cache/<conflict-id>/{preimage,postimage,thisimage}`.

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), `gix 0.84.0` (`gix-merge`, `gix-imara-diff`, `gix-diff`), `rustix`, TLC (`tla2tools.jar v1.7.4`), `cargo-fuzz`.

**Spec:** [docs/roadmap.md](../../roadmap.md#L400-L410), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D053).

## Global Constraints

- **100% zero-`git` local binary:** Every local command in `git2`—including `merge`, `rebase` (standard & `-i`), `cherry-pick`, `revert`, `rerere`, and every existing M17/M25 conflict/history test (`history_cli.rs`, `conflict_cli.rs`, `conflict_lifecycle_cli.rs`, `conflict_review_cli.rs`, `rebase_interactive_cli.rs`)—MUST pass with `PATH=""` (zero `git` subprocesses).
- **Amends ADR D021:** `pending/delegated` remains ONLY for network transport commands (`fetch`, `pull`, `push`, `remote`, network `submodule`). All local history operations use the native 4-phase pending journal + Git-compatible sequencer state files.
- **Bidirectional Git conflict compatibility:** When `git2 merge`/`rebase`/`cherry-pick`/`revert` stops on a conflict, `.git/MERGE_HEAD`, `.git/rebase-merge/`, multi-stage `.git/index`, and worktree conflict markers MUST be understood cleanly by ordinary `git status` / `git diff` / `git fsck --full --strict`.
- **Atomic recovery & `undo`:** Even a multi-step `rebase -i` with 3 conflict pauses records ONE logical pre-operation `before_view` so `--abort` / `git2 recover --rollback` restores pre-rebase state byte-for-byte, and completing the rebase records ONE undoable operation (`git2 undo` reverts the whole rebase cleanly).
- **`rr-cache/` preservation:** `.git/rr-cache/` is never rewound or deleted by `git2 undo` or `--abort` (matching `compatibility.md`).

## Review Focus

1. **Criss-cross merges with multiple merge bases:** Naive single-base 3-way merge produces bogus conflicts or silently drops edits; `merge_engine.rs` MUST construct an in-memory recursive virtual merge base (like Git ORT) bounded by recursion depth (max 16). Pinned in Task 1.
2. **Rename/modify, rename/rename (1to2 & 2to1), and file↔directory (D/F) conflicts:** Must stage proper multi-stage index entries and write non-colliding worktree files (e.g. `path~HEAD` / `path~<branch>`) without ever overwriting untracked files or escaping the worktree. Pinned in Task 1.
3. **Multi-stage conflict views (`git2-view\0\x06`) with `REUC` vs unmerged index entries:** `View` v6 allows stage 1/2/3 index entries and retains every stage's blob OID in `retained_objects`, while `git2 verify` and `git2 gc` keep every stage blob reachable; restoring a v6 view restores the exact multi-stage index and sequencer pseudo-files cleanly. Pinned in Task 2.
4. **Interactive `rebase -i` `--update-refs` and `--rebase-merges` with conflicts, `edit`, `break`, and failed `exec`:** Stopping mid-rebase and later running `--abort` MUST restore ALL branches touched by `--update-refs`, not only `HEAD`'s branch! Pinned in Task 4.
5. **Untrusted/malformed `git-rebase-todo` edits or corrupt `.git/rr-cache/` entries:** Fuzz-hardened parser must reject invalid commands, missing commit OIDs, or oversized `rr-cache` files cleanly without panicking or corrupting the repository. Pinned in Tasks 4 & 5 + fuzz targets.

---

## File Structure

- Create: `crates/git2-core/src/merge_engine.rs` — ORT-style rename-aware 3-way tree & blob merge engine (`merge_trees`, `merge_commits_recursive`, `merge_blobs`, `MergeOutcome`, `ConflictEntry`, `ConflictKind`, `MergeOptions`).
- Create: `crates/git2-core/src/sequencer.rs` — native multi-step history sequencer (todo-list codec for `pick`/`reword`/`edit`/`squash`/`fixup`/`drop`/`exec`/`break`/`label`/`reset`/`merge`/`update-ref`, `--autosquash` re-ordering, Git-compatible `.git/rebase-merge/` & `.git/sequencer/` state persistence via `Action::WritePseudoFile`, single-`before_view` tracking across pauses).
- Create: `crates/git2-core/src/rerere.rs` — native `git2 rerere [clear|forget <pathspec>|diff|remaining|status|gc]`, conflict-ID hashing matching Git's normalized conflict hunks, `.git/rr-cache/` preimage/postimage recording and automatic resolution replay.
- Modify: `crates/git2-core/src/recovery/codec.rs`, `retention.rs`, `repository.rs`, `restore.rs`, `verify.rs`, `gc.rs` — add `VIEW_MAGIC_V6 = b"git2-view\0\x06"` (supporting multi-stage conflict index + active conflict pseudo-files + optional `shallow_oids`), retain stage 1/2/3 blobs, allow capture/restore of conflict views.
- Modify: `crates/git2-core/src/history.rs` — rewrite `merge`, `rebase`, `cherry_pick`, `revert`, `continue`, `skip`, `abort`, `edit_todo` to invoke `merge_engine.rs` + `sequencer.rs` + `rerere.rs` inside the 4-phase pending journal (removing all `run_delegated_*` calls from `history.rs`).
- Modify: `crates/git2-core/src/commit.rs`, `stage.rs`, `status.rs` — integrate native conflict-finish (`git2 commit` after native merge/cherry-pick/revert finishes the pending history session and triggers `rerere` recording), and `git2 add` conflict resolution.
- Modify: `crates/git2-core/src/fuzz_targets.rs` & Create: `fuzz/fuzz_targets/fuzz_rebase_todo_and_merge.rs`, `fuzz/fuzz_targets/fuzz_view_v6_conflict.rs`.
- Create: `spec/tla/NativeMergeSequencer.tla`, `spec/tla/NativeMergeSequencer.cfg`; update `scripts/verify-tla.sh`.
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/commands/delegated.rs`, `crates/git2-cli/src/json_out.rs` — add `git2 rerere` subcommand, wire native history outcomes + `--json`.
- Test: existing `history.rs`, `history_cli.rs`, `conflict_cli.rs`, `conflict_lifecycle_cli.rs`, `conflict_review_cli.rs`, `rebase_interactive_cli.rs`, plus new `crates/git2-core/tests/integration/merge_engine.rs`, `rerere.rs`, and `PATH=""` full coverage in `release_readiness.rs`.

---

## Binary Format Extension (`git2-view\0\x06`)

```text
magic:              11 bytes  b"git2-view\0\x06"
object_format:      u8        0x01 = SHA-1, 0x02 = SHA-256
ref_storage:        u8        0x00 = Files, 0x01 = Reftable
shallow_count:      u64       (may be 0)
shallow_oids[S]:    S * oid_len bytes, strictly ascending
conflict_count:     u64       (must be >= 1; non-conflict views keep using v2..v5)
conflict_pseudo[C]:           sorted by worktree-git-dir relative path (allowlisted)
  path:             bytes
  content:          32-byte ContentId (in CAS)
...standard View body (head, refs, multi-stage index, files, retained_objects)...
```
*Canonicality rule:* `v6` is emitted iff `conflict_pseudo` is non-empty (or the index contains unmerged stage > 0 entries). All stage 1/2/3 blob OIDs in the index are retained in `retained_objects`.

---

### Task 1: Native ORT-Style Three-Way Merge Engine (`merge_engine.rs`)

**Files:**
- Create: `crates/git2-core/src/merge_engine.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Test: `crates/git2-core/tests/integration/merge_engine.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Consumes: `plumbing::merge_base::merge_bases`, `diff` rename similarity, `gix-merge`, `object::Tree`, `store::BoundedReader`
- Produces:
  - `pub struct MergeTreeOptions { pub conflict_style: ConflictStyle, pub rename_threshold: u8, pub allow_unrelated_histories: bool, pub strategy_option: Option<MergeStrategyOption> }`
  - `pub struct MergeTreeResult { pub tree_oid: Option<GitOid>, pub clean: bool, pub index_entries: Vec<MergedIndexEntry>, pub worktree_writes: BTreeMap<BString, MergedWorktreeEntry>, pub conflicts: Vec<ConflictEntry>, pub new_objects: Vec<RawObject> }`
  - `pub fn merge_trees(objects: &mut BoundedReader, base: Option<GitOid>, ours: GitOid, theirs: GitOid, labels: (&str, &str, &str), options: &MergeTreeOptions) -> Result<MergeTreeResult>`
  - `pub fn merge_commits(objects: &mut BoundedReader, ours: GitOid, theirs: GitOid, options: &MergeTreeOptions) -> Result<MergeTreeResult>` (with recursive virtual-base construction for criss-cross merges!)

- [ ] **Step 1: Write failing unit & differential tests for `merge_engine`**
Compare resulting tree OIDs, conflict markers, and multi-stage index entries against `git merge-tree --write-tree` across:
- Clean disjoint edits, clean same-file non-overlapping edits, overlapping line conflicts (`merge`, `diff3`, `zdiff3` styles)
- Rename/modify clean merge, rename/delete conflict, rename/rename 1-to-2 & 2-to-1 conflicts
- File↔directory (D/F) conflict, mode conflict (100644 vs 100755), symlink conflict, binary conflict, submodule gitlink conflict
- Criss-cross merge (2 merge bases → virtual base resolves cleanly without false conflict!)
- Both SHA-1 and SHA-256 repositories

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration merge_engine::`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/merge_engine.rs`**
Use `gix-merge::blob` for line-level 3-way content merge and build the rename-aware tree merger + virtual-base recursion cleanly on `BoundedReader` (purely in-memory until the caller commits objects via the 4-phase journal, zero filesystem side effects during calculation!).

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration merge_engine::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/merge_engine.rs crates/git2-core/src/lib.rs crates/git2-core/tests/integration/
git commit -m "feat(m32): implement native ORT-style rename-aware three-way merge engine"
```

---

### Task 2: Multi-Stage Conflict Views (`git2-view\0\x06`) & Conflict Retention/Restore

**Files:**
- Modify: `crates/git2-core/src/recovery/codec.rs`, `retention.rs`, `repository.rs`, `restore.rs`, `verify.rs`, `gc.rs`, `fuzz_targets.rs`
- Create: `fuzz/fuzz_targets/fuzz_view_v6_conflict.rs`
- Modify: `fuzz/Cargo.toml`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Test: `crates/git2-core/tests/integration/merge_engine.rs`, `recovery_format.rs`

**Interfaces:**
- Produces:
  - `VIEW_MAGIC_V6 = b"git2-view\0\x06"`
  - `View::conflict_pseudo: Vec<(BString, ContentId)>` (strictly sorted allowlisted paths)
  - `View::has_conflicts(&self) -> bool`
  - `retention::roots` & `retention::verify` retain all stage 0/1/2/3 blob OIDs from a multi-stage index (while still refusing `REUC` resolve-undo extensions on normal capture or stripping them on conflict finalization)

- [ ] **Step 1: Write failing tests for `View` v6 encode/decode, mid-conflict capture, `verify`, `gc`, and `restore --view`**
Assert:
- Capturing a repo with stage 1/2/3 conflicts + `MERGE_HEAD` + `MERGE_MSG` emits `git2-view\0\x06`, retains all stage 1/2/3 blobs, passes `git2 verify` and `git2 gc`.
- Restoring a v6 conflict view from a clean state reconstructs exact multi-stage index + worktree conflict markers + `MERGE_HEAD` + `MERGE_MSG`; restoring back to a pre-conflict v2–v5 view removes `MERGE_HEAD`/`MERGE_MSG` and restores clean state byte-for-byte.

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration merge_engine::conflict_view`
Expected: FAIL.

- [ ] **Step 3: Implement `VIEW_MAGIC_V6`, multi-stage retention/restore, and `fuzz_view_v6_conflict`**

- [ ] **Step 4: Run tests and fuzz smoke**
Run: `cargo test -p git2-core --test integration merge_engine::conflict_view && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/recovery/codec.rs crates/git2-core/src/retention.rs crates/git2-core/src/repository.rs crates/git2-core/src/restore.rs crates/git2-core/src/verify.rs crates/git2-core/src/gc.rs crates/git2-core/src/fuzz_targets.rs fuzz/ crates/git2-core/tests/integration/
git commit -m "feat(m32): add git2-view v6 multi-stage conflict view codec, retention, and restore"
```

---

### Task 3: Native `git2 merge`, `git2 cherry-pick`, and `git2 revert` (Journaled)

**Files:**
- Create: `crates/git2-core/src/sequencer.rs` (shared state & cherry-pick/revert sequencer foundation)
- Modify: `crates/git2-core/src/history.rs`, `crates/git2-core/src/commit.rs`
- Test: `crates/git2-core/tests/integration/history.rs`, `crates/git2-cli/tests/integration/history_cli.rs`, `conflict_cli.rs`, `conflict_lifecycle_cli.rs`, `conflict_review_cli.rs`

**Interfaces:**
- Consumes: `merge_engine::merge_commits`, `merge_engine::merge_trees`, `Action::WritePseudoFile`, `View` v6, `hooks`, `signing`, `reflog`
- Produces:
  - Native `history::merge` (`--ff-only`, `--no-ff`, `-m`, `--continue`, `--abort`)
  - Native `history::cherry_pick` (`<commit>...`, ranges, `--continue`, `--abort`, `--skip`)
  - Native `history::revert` (`<commit>...`, ranges, `--continue`, `--abort`, `--skip`)
  - Single-`before_view` tracking in `.git/git2/pending/history` (or unified pending metadata) so multi-conflict `cherry-pick A..D` finishes as one undoable operation and `--abort` restores `before_view` atomically

- [ ] **Step 1: Add `PATH=""` assertions to `history.rs` / `history_cli.rs` tests for `merge`, `cherry-pick`, and `revert`**

- [ ] **Step 2: Run tests under `PATH=""` to verify failure (currently delegated)**
Run: `cargo test -p git2-core --test integration history:: && cargo test -p git2-cli --test integration history_cli::`
Expected: FAIL under `PATH=""`.

- [ ] **Step 3: Implement native `merge`, `cherry-pick`, and `revert` over `merge_engine` + `sequencer` + 4-phase journal**
Ensure dirty-worktree protection matches Git (never overwrite modified tracked or untracked files), write exact `MERGE_HEAD`/`MERGE_MSG`/`CHERRY_PICK_HEAD`/`REVERT_HEAD`/`ORIG_HEAD`/`sequencer/todo`, support `git2 commit` finishing a stopped merge/cherry-pick/revert cleanly, and emit reflog entries matching Git.

- [ ] **Step 4: Run all history + conflict suites under `PATH=""`**
Run: `cargo test -p git2-core --test integration history:: && cargo test -p git2-cli --test integration history_cli:: && cargo test -p git2-cli --test integration conflict_`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/sequencer.rs crates/git2-core/src/history.rs crates/git2-core/src/commit.rs crates/git2-core/src/lib.rs crates/git2-core/tests/integration/ crates/git2-cli/tests/integration/
git commit -m "feat(m32): replace delegated merge, cherry-pick, and revert with native journaled engine"
```

---

### Task 4: Native `git2 rebase` (Standard & Interactive `-i`) + `NativeMergeSequencer.tla`

**Files:**
- Modify: `crates/git2-core/src/sequencer.rs`, `crates/git2-core/src/history.rs`, `crates/git2-core/src/fuzz_targets.rs`
- Create: `fuzz/fuzz_targets/fuzz_rebase_todo_and_merge.rs`
- Create: `spec/tla/NativeMergeSequencer.tla`, `spec/tla/NativeMergeSequencer.cfg`
- Modify: `fuzz/Cargo.toml`, `scripts/verify-tla.sh`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Test: `crates/git2-cli/tests/integration/rebase_interactive_cli.rs`, `crates/git2-core/tests/integration/history.rs`

**Interfaces:**
- Consumes: `merge_engine`, `editor` (sequence editor `GIT_SEQUENCE_EDITOR` / `sequence.editor` / `$EDITOR`), `commit`, `reflog`, `Action::WritePseudoFile`
- Produces:
  - `sequencer::TodoItem` (`Pick`, `Reword`, `Edit`, `Squash`, `Fixup { keep_message, amend_only }`, `Drop`, `Exec`, `Break`, `Label`, `Reset`, `Merge`, `UpdateRef`) with strict `parse_todo` / `format_todo`
  - `sequencer::apply_autosquash(items: &mut Vec<TodoItem>)` matching Git's `fixup!`/`squash!`/`amend!` subject prefix matching
  - Native `history::rebase` (`--onto`, `--root`, `-i`, `--autosquash`, `-x`/`--exec`, `--update-refs`, `--rebase-merges`, `--continue`, `--abort`, `--skip`, `--edit-todo`) writing Git-compatible `.git/rebase-merge/` state inside the 4-phase journal
  - `sequencer::run_programmatic_todo(repo, plan)` reusable directly by M33 (`absorb`, `restack`, `split`, `squash`)!

- [ ] **Step 1: Add `PATH=""` assertions to `rebase_interactive_cli.rs` and write failpoint/abort tests for `--update-refs` and `--rebase-merges`**

- [ ] **Step 2: Run tests under `PATH=""` to verify failure**
Run: `cargo test -p git2-cli --test integration rebase_interactive_cli::`
Expected: FAIL under `PATH=""`.

- [ ] **Step 3: Implement full native `rebase` / `rebase -i` in `sequencer.rs` + `history.rs`, add `fuzz_rebase_todo_and_merge`, and write `spec/tla/NativeMergeSequencer.tla`**
Model multi-step pause (`Conflict` / `Edit` / `Break` / `ExecFailed`), `Continue`, `Skip`, `Abort`, crash recovery, and atomic `update-refs` publication in `NativeMergeSequencer.tla` and register in `scripts/verify-tla.sh`.

- [ ] **Step 4: Run tests + fuzz smoke + TLC**
Run: `cargo test -p git2-cli --test integration rebase_interactive_cli:: && cargo test -p git2-core --test integration history:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/sequencer.rs crates/git2-core/src/history.rs crates/git2-core/src/fuzz_targets.rs fuzz/ spec/tla/NativeMergeSequencer.* scripts/verify-tla.sh crates/git2-core/tests/integration/ crates/git2-cli/tests/integration/
git commit -m "feat(m32): implement native rebase and interactive rebase -i with TLA+ and fuzzing"
```

---

### Task 5: Native `git2 rerere`, Integration into Merge/Rebase, Full `PATH=""` Gate & Docs

**Files:**
- Create: `crates/git2-core/src/rerere.rs`
- Modify: `crates/git2-core/src/lib.rs`, `history.rs`, `sequencer.rs`, `commit.rs`
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/commands/delegated.rs`, `crates/git2-cli/src/json_out.rs`
- Modify: `crates/git2-cli/tests/integration/release_readiness.rs` (assert **100% of local commands** pass under `PATH=""`)
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/recovery-format.md`, `docs/decisions.md` (add D053, amend D021), `docs/roadmap.md`, `docs/runbook.md`, `CHANGELOG.md`
- Test: `crates/git2-core/tests/integration/rerere.rs`, `crates/git2-cli/tests/integration/rerere_cli.rs`

**Interfaces:**
- Produces:
  - `rerere::record_preimage(repo, conflict_paths)` (writes normalized conflict hunks to `<common_dir>/rr-cache/<id>/preimage` + `thisimage` when `rerere.enabled = true`)
  - `rerere::auto_resolve(repo, conflict_paths) -> Result<Vec<BString>>` (applies stored 3-way `preimage -> postimage` onto `thisimage`, auto-staging when `rerere.autoUpdate = true`)
  - `rerere::record_postimage(repo)` (called on commit / `--continue` to persist human resolutions)
  - CLI `git2 rerere [clear | forget <pathspec>... | diff | remaining | status | gc]`

- [ ] **Step 1: Write failing tests for native `rerere` across repeated rebases, `--abort` `rr-cache` preservation, and Git interoperability**
Assert:
- Conflict resolved once during `git2 rebase`, then `git2 undo` (or rebase of sibling branch hitting same conflict): `rerere` automatically replays the resolution cleanly under `PATH=""`!
- Resolutions recorded by `git rerere` are reused by `git2 rerere` and vice versa (same SHA-1/SHA-256 normalized conflict-ID algorithm over sorted conflict hunks).
- `git2 undo` and `--abort` never delete `.git/rr-cache/`.

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration rerere::`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/rerere.rs`, wire into `merge`/`rebase`/`cherry-pick`/`revert`/`commit` + CLI, expand `PATH=""` matrix, and update docs + ADR D053**

- [ ] **Step 4: Run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.`

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/ crates/git2-cli/ docs/ README.md CHANGELOG.md
git commit -m "feat(m32): implement native rerere, achieve 100% zero-git local binary, and add ADR D053"
```
