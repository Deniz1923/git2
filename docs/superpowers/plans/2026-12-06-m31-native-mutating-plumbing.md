# Milestone 31 — Native Local Mutating Plumbing, Patching & Worktree/Bisect Implementation Plan

> **Status: Delivered (2026-12-09).** Part 1 (`2e7f00e`, `53fa92b`) and Part 2 (`worktree`, `bisect`, local `submodule` plumbing, offline `PATH=""` smoke matrix, and ADR D052) are complete and verified under `bash scripts/check.sh full`.

**Goal:** Replace M25's delegated mutating plumbing (`config` writes, `apply`, `format-patch`, `am`, `worktree`, `bisect`, and local `submodule` plumbing) with native Rust inside the 4-phase pending journal so every local non-merge mutating command passes M25's full differential, undo/redo, and crash-recovery suites with `PATH=""` (zero installed `git` binary).

**Architecture:** Introduce `Action::WritePseudoFile` (plan tag `15`) into the 4-phase pending journal (`transaction/codec.rs` + `transaction.rs`) so stateful Git metadata files (`BISECT_*`, `rebase-apply/*`, `ORIG_HEAD`, worktree admin metadata) participate in crash-safe compare-and-swap transitions natively rather than through `pending/delegated`. Implement lockfile-safe `config` mutations using `gix-config` + staged `.lock` rename; a pure-Rust unified/Git-extended patch parser, generator, and 3-way-fallback applier (`apply`, `format-patch`, `am`); native linked-worktree admin management (`worktree add/list/remove/move/prune/lock/unlock` with built-in sidecar export archiving); native commit-graph midpoint bisect (`bisect start/good/bad/old/new/skip/reset/log/terms/replay/run`); and native local `submodule` plumbing (`status`/`summary`/`init`/`sync` + local-path `add`/`update`, keeping only remote URL clone/fetch delegated to network `git`).

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), `gix 0.84.0` (`gix-config`, `gix-diff`), `rustix`, TLC (`tla2tools.jar v1.7.4`), `cargo-fuzz`.

**Spec:** [docs/roadmap.md](../../roadmap.md#L390-L399), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D052).

## Global Constraints

- **Zero-`git` local execution:** Every replaced command MUST pass the existing M25 CLI & core integration tests (`patches_cli.rs`, `worktree_cli.rs`, `bisect_cli.rs`, `submodule_cli.rs`, `plumbing_cli.rs`) under `PATH=""` (except network remote-URL `submodule add`/`update` clone/fetch, which delegates only the transport fetch).
- **4-phase journal safety:** All mutating repo commands (`apply`, `am`, `worktree add/remove/prune`, `bisect`, local `submodule add/update`) MUST execute inside the 4-phase pending journal with deterministic failpoint + `abort()` crash recovery and one-step `git2 undo`/`redo` (preserving `config` writes outside recovery views per D040).
- **No silent loss of linked-worktree sidecars:** Native `worktree remove` and `worktree prune` MUST preserve D041's verified `.git2a` sidecar archiving to `<common>/git2-archives/` before removing admin directories (unless `--discard-recovery`).
- **Exact refusal parity:** Preserve every M25 refusal (`apply --reject`/`--unidiff-zero`/`--unsafe-paths`, `am --quit`/`-i`, `submodule foreach`/`deinit`/`absorbgitdirs` and `ext::` URLs).

## Review Focus

1. **Path traversal or symlink escape in untrusted `.patch` / `.mbox` files (`apply` / `am`):** A patch naming `../escape`, `/etc/passwd`, `.git/config`, or traversing a worktree symlink MUST be refused before journal `Applying` (verified via `paths::checked_split` + `CheckedRoot` + fuzzing). Pinned in Tasks 3 & 4 + `fuzz_patch_apply_and_mbox`.
2. **Binary patches (`GIT binary patch` literal + delta) and mode/rename/copy/symlink patches in `apply` & `format-patch`:** Must encode/decode base85 + zlib binary patches cleanly and preserve exact executable/symlink modes matching `git format-patch` + `git apply`. Pinned in Task 3.
3. **Linked worktree admin corruption / bidirectional link validation (`worktree remove`/`move`/`prune`):** Native `worktree` must validate `.git/worktrees/<id>/gitdir` ↔ `<wt>/.git`, refuse locked worktrees without `-f -f`, refuse removing a branch checked out elsewhere, and keep `worktree move` moving `<admin>/git2/` intact with the admin dir. Pinned in Task 5.
4. **Bisect on merge-heavy DAGs and custom terms (`--term-old`/`--term-new`, `--first-parent`, `skip`, `run`):** Midpoint selection must match Git's reachable-commit weight algorithm (minimizing `max(w, N - w)`), handle skipped commits without infinite loops, and restore exact pre-bisect `HEAD`/worktree on `bisect reset` or `git2 undo`. Pinned in Task 6.
5. **Config file formatting & comment preservation on `git2 config` writes:** Writing a key into `.git/config` must preserve existing comments, section ordering, and indentation using `gix-config`'s lossless AST + atomic `.lock` file write, never corrupting repo config. Pinned in Task 2.

---

## File Structure

- Modify: `crates/git2-core/src/transaction/codec.rs`, `crates/git2-core/src/transaction.rs`, `spec/tla/PendingTransaction.tla` — add `Action::WritePseudoFile` (tag `15`) for worktree-git-dir stateful metadata files (`BISECT_*`, `rebase-apply/*`, `ORIG_HEAD`, `MERGE_*`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `sequencer/*`).
- Create: `crates/git2-core/src/plumbing/config_write.rs` — lockfile-safe native `git2 config` writes (`--add`, `--replace-all`, `--unset`, `--unset-all`, `--rename-section`, `--remove-section`, `<key> <value>`, `--local|--global|--worktree|--file`, `--edit`).
- Create: `crates/git2-core/src/patch_codec.rs` — Git unified/extended patch parser (headers, renames, copies, mode changes, symlinks, `GIT binary patch` base85+zlib, mbox RFC 2822 / `From ` splitter) and patch generator (`format-patch`).
- Modify: `crates/git2-core/src/patches.rs` — replace delegated `apply`, `format-patch`, and `am` with native journaled implementations using `patch_codec.rs` + `Action::WritePseudoFile`.
- Modify: `crates/git2-core/src/worktree.rs` — replace delegated `worktree` (`add`, `list`, `remove`, `move`, `prune`, `lock`, `unlock`) with native Rust using `switch`/`restore` checkout helpers + `sidecar::export` + 4-phase journal.
- Modify: `crates/git2-core/src/bisect.rs` — replace delegated `bisect` (`start`, `good`/`bad`/`old`/`new`/`skip`, `reset`, `log`, `terms`, `visualize`/`view`, `replay`, `run`) with native DAG midpoint solver + 4-phase journal (`Action::WritePseudoFile`).
- Modify: `crates/git2-core/src/submodule.rs` — replace delegated `status`, `summary`, `init`, `sync`, and local-path `add`/`update` with native `.gitmodules` + gitlink + config + local-clone plumbing (keeping only remote-URL fetch/clone delegated via `network.rs`).
- Modify: `crates/git2-core/src/fuzz_targets.rs` & Create: `fuzz/fuzz_targets/fuzz_patch_apply_and_mbox.rs`.
- Test: existing `patches_cli.rs`, `worktree_cli.rs`, `bisect_cli.rs`, `submodule_cli.rs`, `plumbing_cli.rs` + new `PATH=""` failpoint tests in `crates/git2-core/tests/integration/native_mutating_plumbing.rs` and `release_readiness.rs`.

---

### Task 1: `Action::WritePseudoFile` (Plan Tag `15`) in the 4-Phase Journal

**Files:**
- Modify: `crates/git2-core/src/transaction/codec.rs`, `crates/git2-core/src/transaction.rs`, `crates/git2-core/src/fuzz_targets.rs`
- Modify: `spec/tla/PendingTransaction.tla`
- Test: `crates/git2-core/tests/integration/transaction.rs`

**Interfaces:**
- Produces:
  - `Action::WritePseudoFile { path: BString, expected_before: Option<BString>, target: Option<BString> }` (tag `15`; `path` strictly validated against an explicit allowlist of worktree-git-dir relative metadata paths: `ORIG_HEAD`, `FETCH_HEAD`, `MERGE_*`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `BISECT_*`, `rebase-apply/*`, `rebase-merge/*`, `sequencer/*` — no `..`, no symlinks, never touches `git2/`, `objects/`, or `refs/`)
  - Staged-inode lock acquisition `<path>.lock` + atomic rename/unlink + idempotent crash resume & rollback

- [x] **Step 1: Write failing tests for `Action::WritePseudoFile` encode/decode, path-allowlist rejection, and failpoint recovery**

- [x] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration transaction::pseudo_file`
Expected: FAIL.

- [x] **Step 3: Implement `Action::WritePseudoFile` (tag `15`) in `transaction/codec.rs` & `transaction.rs`**
Support nested subdirs (e.g. `rebase-apply/0001`, creating missing parent dir cleanly and pruning empty `rebase-apply/` on removal). Update `fuzz_mutation_plan` and `PendingTransaction.tla`.

- [x] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration transaction:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [x] **Step 5: Commit**
```bash
git add crates/git2-core/src/transaction/ crates/git2-core/src/transaction.rs spec/tla/PendingTransaction.tla crates/git2-core/tests/integration/transaction.rs
git commit -m "feat(m31): add Action::WritePseudoFile (tag 15) to 4-phase pending journal"
```

---

### Task 2: Native Lockfile-Safe `git2 config` Writes

**Files:**
- Create: `crates/git2-core/src/plumbing/config_write.rs`
- Modify: `crates/git2-core/src/plumbing.rs`, `crates/git2-core/src/plumbing/config_read.rs`
- Test: `crates/git2-core/tests/integration/native_mutating_plumbing.rs`, `crates/git2-cli/tests/integration/plumbing_cli.rs`

**Interfaces:**
- Produces:
  - `plumbing::config_write::run(cwd: &Path, args: &[OsString]) -> Result<i32>` (retires the last delegated path in `PlumbingCommand::Config`!)

- [x] **Step 1: Write failing differential & `PATH=""` tests for `git2 config` writes**
Cover setting values, `--add`, `--replace-all`, `--unset`, `--unset-all`, `--rename-section`, `--remove-section`, `--local`/`--global`/`--worktree`/`--file`, comment preservation, atomic `.lock` refusal on foreign lock, and `--edit` via `editor.rs`.

- [x] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration native_mutating_plumbing::config_write`
Expected: FAIL.

- [x] **Step 3: Implement `config_write.rs` using `gix::config::File` lossless mutation + `O_CREAT|O_EXCL` `.lock` fsync/rename**

- [x] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration native_mutating_plumbing::config_write && cargo test -p git2-cli --test integration plumbing_cli::`
Expected: PASS.

- [x] **Step 5: Commit**
```bash
git add crates/git2-core/src/plumbing/ crates/git2-core/src/plumbing.rs crates/git2-core/tests/integration/
git commit -m "feat(m31): implement native lockfile-safe git2 config writes"
```

---

### Task 3: Native Patch Codec (`patch_codec.rs`), `git2 apply`, and `git2 format-patch`

**Files:**
- Create: `crates/git2-core/src/patch_codec.rs`
- Modify: `crates/git2-core/src/patches.rs`, `crates/git2-core/src/lib.rs`, `crates/git2-core/src/fuzz_targets.rs`
- Create: `fuzz/fuzz_targets/fuzz_patch_apply_and_mbox.rs`
- Modify: `fuzz/Cargo.toml`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Test: `crates/git2-core/tests/integration/patches.rs`, `crates/git2-cli/tests/integration/patches_cli.rs`

**Interfaces:**
- Produces:
  - `patch_codec::parse_patch_set(bytes: &[u8]) -> Result<Vec<FilePatch>>` (unified hunks, `new file mode`, `deleted file mode`, `old/new mode`, `rename from/to`, `copy from/to`, symlinks, `GIT binary patch` literal + delta base85/zlib, `-p<n>` stripping, path-escape refusal)
  - `patch_codec::apply_hunks(base: &[u8], hunks: &[PatchHunk], options: ApplyHunkOptions) -> Result<Vec<u8>>` (exact context match, offset fuzzing, `--reverse`, `--whitespace`)
  - `patch_codec::format_commit_patch(repo, commit, index, total, options) -> Result<Vec<u8>>` (RFC 2822 headers + diff + `--stat` + `--stdout` / `-o <dir>` / `--cover-letter` / `-v <n>`)

- [x] **Step 1: Write failing tests for `patch_codec`, `git2 apply`, and `git2 format-patch` under `PATH=""`**
Cover:
- `apply --check`, `--stat`, `--numstat`, `--summary`, worktree apply, `--cached`, `--index`, `-R/--reverse`, `-p<n>`, renames, mode changes, symlinks, binary patches, path-escape refusal (`../outside`, `.git/config`, symlink traversal), failpoint crash recovery, and `git2 undo`/`redo`
- `format-patch -n`, `<range>`, `--stdout`, `-o <dir>`, `--cover-letter`, round-trip `git2 format-patch` → `git am` AND `git format-patch` → `git2 apply`

- [x] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration patches:: && cargo test -p git2-cli --test integration patches_cli::`
Expected: FAIL under `PATH=""`.

- [x] **Step 3: Implement `patch_codec.rs`, native `apply` (inside 4-phase pending journal), native `format-patch`, and `fuzz_patch_apply_and_mbox`**

- [x] **Step 4: Run tests and fuzz smoke**
Run: `cargo test -p git2-core --test integration patches:: && cargo test -p git2-cli --test integration patches_cli:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [x] **Step 5: Commit**
```bash
git add crates/git2-core/src/patch_codec.rs crates/git2-core/src/patches.rs crates/git2-core/src/lib.rs crates/git2-core/src/fuzz_targets.rs fuzz/ crates/git2-core/tests/integration/ crates/git2-cli/tests/integration/
git commit -m "feat(m31): implement native patch codec, journaled apply, and format-patch"
```

---

### Task 4: Native `git2 am` (`start`, `--continue`, `--skip`, `--abort`, `--show-current-patch`)

**Files:**
- Modify: `crates/git2-core/src/patch_codec.rs` (mbox RFC 2822 mailinfo parser: `From`, `Date`, `Subject` `[PATCH ...]` stripping, `Scissors`, in-body overrides)
- Modify: `crates/git2-core/src/patches.rs`
- Test: `crates/git2-core/tests/integration/patches.rs`, `crates/git2-cli/tests/integration/patches_cli.rs`

**Interfaces:**
- Consumes: `patch_codec`, `Action::WritePseudoFile`, `commit` tree/commit builder
- Produces:
  - Native `patches::am_start` / `am_continue` / `am_skip` / `am_abort` / `am_show_current_patch` writing Git-compatible `.git/rebase-apply/` state via `Action::WritePseudoFile` and committing each applied patch natively inside the 4-phase journal

- [x] **Step 1: Write failing `PATH=""` tests for multi-patch `am` apply, conflict stop, `--show-current-patch`, `--continue`, `--skip`, `--abort`, failpoints, and `undo`/`redo`**

- [x] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration patches::am && cargo test -p git2-cli --test integration patches_cli::am`
Expected: FAIL under `PATH=""`.

- [x] **Step 3: Implement native `am` sequencer in `patches.rs`**
On patch conflict, keep `.git/rebase-apply/{next,last,0001..,patch,msg,info,original-commit}` consistent with Git so even ordinary `git status` recognizes the stopped `am` session; `--abort` restores `before_view` and removes `rebase-apply/` atomically inside the journal.

- [x] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration patches:: && cargo test -p git2-cli --test integration patches_cli::`
Expected: PASS.

- [x] **Step 5: Commit**
```bash
git add crates/git2-core/src/patch_codec.rs crates/git2-core/src/patches.rs crates/git2-core/tests/integration/ crates/git2-cli/tests/integration/
git commit -m "feat(m31): implement native journaled git2 am sequencer"
```

---

### Task 5: Native `git2 worktree` Administration (`add`, `list`, `remove`, `move`, `prune`, `lock`, `unlock`)

**Files:**
- Modify: `crates/git2-core/src/worktree.rs`
- Test: `crates/git2-core/tests/integration/native_mutating_plumbing.rs`, `crates/git2-cli/tests/integration/worktree_cli.rs`

**Interfaces:**
- Consumes: `switch` tree-checkout helpers, `sidecar::export`, `reftable` per-worktree stack init, 4-phase journal
- Produces:
  - 100% native `worktree::{add, list, remove, move_wt, prune, lock, unlock}` with zero `git` subprocess calls

- [x] **Step 1: Write failing `PATH=""` tests covering all 7 `worktree` subcommands across files and reftable backends**
Cover:
- `worktree add [-b|-B <branch>] [--detach] [--orphan] [--no-adopt] <path> [<commit-ish>]` (creates `.git/worktrees/<id>/{gitdir,commondir,HEAD}`, `<path>/.git`, populates index & worktree with EOL/filter support, initializes per-worktree reftable if reftable repo, auto-adopts sidecar unless `--no-adopt`, refuses checked-out-elsewhere branch)
- `worktree list [--porcelain [-z]]` matching `git worktree list` byte-for-byte
- `worktree remove [-f] [--discard-recovery]` auto-archiving `<admin>/git2/` to `<common>/git2-archives/` before deleting
- `worktree move`, `worktree lock [--reason]`, `worktree unlock`, `worktree prune [-n] [--discard-recovery]`
- Failpoint crash recovery during `worktree add` / `remove` + `git fsck --full --strict`

- [x] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-cli --test integration worktree_cli::`
Expected: FAIL under `PATH=""`.

- [x] **Step 3: Implement native `worktree.rs` replacing all `run_git_*` calls**

- [x] **Step 4: Run tests**
Run: `cargo test -p git2-cli --test integration worktree_cli:: && cargo test -p git2-cli --test integration linked_worktrees_cli::`
Expected: PASS.

- [x] **Step 5: Commit**
```bash
git add crates/git2-core/src/worktree.rs crates/git2-core/tests/integration/ crates/git2-cli/tests/integration/
git commit -m "feat(m31): implement native worktree administration with sidecar archiving"
```

---

### Task 6: Native `git2 bisect` & Native Local `git2 submodule` Plumbing

**Files:**
- Modify: `crates/git2-core/src/bisect.rs`
- Modify: `crates/git2-core/src/submodule.rs`
- Modify: `crates/git2-cli/tests/integration/release_readiness.rs` (add M31 commands to `PATH=""` smoke matrix)
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/decisions.md` (add D052), `docs/roadmap.md`, `CHANGELOG.md`
- Test: `crates/git2-core/tests/integration/bisect.rs`, `submodule.rs`, `crates/git2-cli/tests/integration/bisect_cli.rs`, `submodule_cli.rs`

**Interfaces:**
- Consumes: `Action::WritePseudoFile`, `switch` detached checkout, `plumbing::config_write`, `refs`, `network` (only for remote URL `submodule add`/`update` transport)
- Produces:
  - Native `bisect`: `BISECT_START`, `BISECT_TERMS`, `BISECT_NAMES`, `BISECT_LOG`, `BISECT_EXPECTED_REV`, `refs/bisect/{bad,good-*,skip-*}` all managed inside the 4-phase journal; DAG midpoint solver with merge-weight balancing, `--first-parent`, `--no-checkout`, `replay`, `run <cmd>...` (exiting 0=good, 125=skip, 1..127=bad, >127=abort), `log`/`terms`/`visualize`
  - Native local `submodule`: `.gitmodules` parser/writer, `status`, `summary`, `init`, `sync`, and local-path `add`/`update` (creating absorbed `.git/modules/<name>` + gitdir `.git` file + `160000` index gitlink natively under `PATH=""`; delegating ONLY remote HTTP/SSH URL clone/fetch to `network.rs`)

- [x] **Step 1: Write failing `PATH=""` tests for native `bisect` and local `submodule`**
Cover:
- `bisect` full session on linear + merge DAG, custom `--term-old`/`--term-new`, `skip`, `replay`, `run`, `reset`, `git2 undo`/`redo`, and failpoint crash recovery under `PATH=""`
- `submodule status`/`summary`/`init`/`sync` and local-filesystem `submodule add`/`update` under `PATH=""` + superproject `undo`/`redo`

- [x] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-cli --test integration bisect_cli:: && cargo test -p git2-cli --test integration submodule_cli::`
Expected: FAIL under `PATH=""`.

- [x] **Step 3: Implement native `bisect.rs`, native local `submodule.rs`, expand `PATH=""` smoke matrix, and update docs + ADR D052**

- [x] **Step 4: Run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.`

- [x] **Step 5: Commit**
```bash
git add crates/git2-core/src/bisect.rs crates/git2-core/src/submodule.rs crates/git2-cli/ docs/ README.md CHANGELOG.md
git commit -m "feat(m31): implement native bisect, native local submodule plumbing, docs, and ADR D052"
```
