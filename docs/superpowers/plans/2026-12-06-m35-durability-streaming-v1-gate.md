# Milestone 35 — Durability, Fuzzing, Streaming Retention, Stability Freeze & `v1.0` Gate Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close every remaining alpha risk and harden `git2` to its Linux `v1.0` production release gate: prove power-loss write-order durability (CI userspace write-order fault simulator + optional privileged Linux `dm-flakey` harness), expand long-running fuzzing and randomized stateful command-sequence property testing, stream Git-object retention during capture (eliminating the 128 MiB in-memory object buffer caveat) with typed packed-store errors, freeze the Format `5\n` & CLI/`--json` stability contracts, publish the formal wire-transport evaluation ADR (retaining delegated `git` for remote transport in `v1.0`), and graduate from the experimental warning on Linux.

**Architecture:**
1. **Streaming Git-object capture retention & typed packed errors (`store.rs`, `store/packed.rs`, `retention.rs`):** Add `BoundedReader::stream_blob(id, &mut writer)` streaming loose zlib blobs directly through a 64 KiB inflate+SHA-1/SHA-256 verify pipe into `RecoveryStore::put_content_from_reader` (and streaming non-delta packed blobs directly from packfile offsets, while keeping delta chains bounded cleanly), removing the 128 MiB full-object allocation caveat for blobs up to `policy.max_file_bytes` (1 GiB). Replace any remaining string-matched `Error::Gix` object-not-found checks with typed `Error::ObjectNotFound` / `Error::CorruptObject` variants across `store.rs` and `store/packed.rs`.
2. **Power-loss durability harness:**
   - **CI-runnable userspace write-order simulator (`crates/git2-core/src/recovery/disk.rs` durable-op recorder + `crates/git2-core/tests/integration/power_loss_sim.rs`):** Instrument `Directory` and `transaction.rs` under a test-only trace hook to record every ordered filesystem operation (`WriteFile`, `FsyncFile`, `Rename`, `Unlink`, `Mkdir`, `FsyncDir`). A deterministic crash-image replayer materializes subsets of un-fsynced operations (dropped trailing writes, torn partial writes, reordered un-fsynced renames across directories, dropped un-fsynced dir entries) onto a fresh temp copy of the repo and asserts that `git2 recover` / `git2 recover --rollback` + `git2 verify` + `git fsck --full --strict` ALWAYS succeed with zero data loss!
   - **Linux privileged block-layer harness (`scripts/verify-dm-flakey.sh`):** Automated loopback `ext4`/`xfs` + `dm-flakey` (`drop_writes`) crash-loop script for bare-metal / VM Linux verification before tagging `v1.0.0`.
3. **Long-running fuzzing & randomized stateful property testing:** Expand `fuzz/` corpora across all 17+ targets (including Format 5 packed CAS, reftable, sparse index, shallow, filter pkt-line, patch/mbox, rebase todo, `View` v6, JSON), add a deterministic seedable stateful command-sequence property test (`stateful_recovery_proptest.rs`) executing random sequences of `add`/`rm`/`mv`/`commit`/`branch`/`switch`/`reset`/`stash`/`merge`/`rebase`/`absorb`/`restack`/`gc`/`undo`/`redo` and verifying recovery & Git fsck invariants after every step.
4. **Stability freeze, wire-transport ADR & `v1.0` graduation:** Publish `docs/stability.md` (Format `5\n` schema freeze, backward-compatibility/migration policy, CLI & `--json` `schema_version: 1` compatibility contract), publish ADR **D056** (including the formal `gix-transport` vs delegated-`git` wire-transport evaluation retaining delegated `git` for remote network ops in `v1.0`), verify every single `v1.0` exit gate, and remove the experimental warning from `README.md`, `docs/roadmap.md`, `docs/compatibility.md`, and `docs/recovery-format.md`.

**Tech Stack:** Rust `1.98.0`, `git2-kernel`, `git2-core`, `git2-cli`, `flate2`, `gix-pack`, `cargo-fuzz`, TLC (`tla2tools.jar v1.7.4`), Verus + Kani, Linux `dmsetup` (`dm-flakey`) for optional block-layer verification.

**Spec:** [docs/roadmap.md](../../roadmap.md#L449-L466), [docs/compatibility.md](../../compatibility.md#L173-L183), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D056).

## Global Constraints

- **No experimental warning removal until EVERY gate passes:** Task 6 (removing the experimental warning) MUST run last, strictly after Tasks 1–5 plus full CI (`check.sh full`, `verify-tla.sh`, `verify-kernel.sh`, `fuzz-smoke`, `PATH=""` full local suite, and `power_loss_sim`) pass with zero open data-loss bugs.
- **Bounded RSS on 512 MiB+ capture AND Git object retention:** A repository with a committed 512 MiB blob MUST pass `adopt`, `checkpoint`, `commit`, `undo`, `restore --view`, and `verify` with peak RSS < 128 MiB (proving true streaming retention!).
- **Zero production overhead for write-order instrumentation:** The durability-op recorder hook in `disk.rs` / `transaction.rs` uses the same zero-allocation relaxed `AtomicBool` guard as `trace.rs` (no-op in normal execution).
- **Keep `publish = false` until explicit maintainer authorization:** Graduating from experimental status on Linux does NOT auto-publish to crates.io or push release tags.

## Review Focus

1. **Missing `sync_all()` on parent directory after `renameat` or `unlinkat`:** Process `abort()` tests never catch a missing directory `fsync` because the kernel page cache keeps the dentry. The userspace write-order simulator MUST drop any `Rename`/`Unlink`/`Mkdir` whose parent directory has not yet received `FsyncDir`! Any bug found MUST be fixed in `disk.rs`/`transaction.rs`/`reftable.rs`/`repack.rs`/`migrate.rs` immediately. Pinned in Task 2.
2. **Streaming retention of packed delta blobs vs non-delta blobs:** Loose blobs and non-delta packed blobs stream directly in 64 KiB chunks; packed delta blobs still enforce `MAX_DELTA_DEPTH = 64` and bounded instruction budget without silently weakening corruption checks. Pinned in Task 1.
3. **Typed packed-store error classification:** Distinguish `ObjectNotFound` from `CorruptObject` (bad CRC, truncated pack, cyclic delta, hash mismatch) and `Io` (permission denied, ENOENT on stale repacked `.pack`) via typed `gix-pack` error enum matching—zero string matching (`to_string().contains(...)`). Pinned in Task 1.
4. **Randomized command-sequence test catching subtle cross-feature interactions:** Combining e.g. sparse index + reftable + Format 5 packed CAS + shallow clone + native rebase + `gc` + `undo` in randomized sequences catches composition bugs that isolated per-feature tests miss. Pinned in Task 3.
5. **CLI & `--json` backward-compatibility regression guard:** Freeze golden JSON schema snapshots for EVERY `--json`-capable command (`schema_version: 1`) so accidental breaking key renames or exit-code changes fail CI immediately. Pinned in Task 4.

---

## File Structure

- Modify: `crates/git2-core/src/store.rs`, `crates/git2-core/src/store/packed.rs`, `crates/git2-core/src/retention.rs`, `crates/git2-core/src/recovery.rs` — streaming Git-blob capture retention (`stream_canonical_object`), typed `gix-pack` error classification (zero string matching), streaming `retention::verify` for blobs.
- Create: `crates/git2-core/src/durability_trace.rs` — zero-overhead test-only POSIX write/fsync/rename/unlink barrier recorder for the userspace power-loss simulator.
- Modify: `crates/git2-core/src/recovery/disk.rs`, `crates/git2-core/src/transaction.rs`, `crates/git2-core/src/reftable.rs`, `crates/git2-core/src/migrate.rs` — emit durability trace events (and fix any missing parent-dir `fsync` discovered by the simulator!).
- Create: `crates/git2-core/tests/integration/power_loss_sim.rs` — userspace POSIX write-order / power-loss fault injector testing `adopt`, `commit`, `reset`, `switch`, `restore --view`, `gc`, `sidecar migrate`, `reftable` compaction, and native `merge`/`rebase`.
- Create: `scripts/verify-dm-flakey.sh` — privileged Linux `dm-flakey` block-layer crash-loop verification harness.
- Create: `crates/git2-core/tests/integration/stateful_recovery_proptest.rs` — deterministic seedable randomized command-sequence model-checker testing recovery + `git fsck --full --strict` across feature combinations.
- Modify: `.github/workflows/fuzz.yml`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`, `fuzz/corpus/*` — expand corpus & scheduled fuzz duration across all 17+ targets.
- Create: `docs/stability.md` — Format `5\n` storage stability guarantee, migration policy, and CLI / `--json` `schema_version: 1` compatibility contract.
- Create: `crates/git2-cli/tests/integration/json_schema_freeze.rs` — golden `--json` schema & structured exit-code contract tests for every command.
- Modify: `README.md`, `docs/compatibility.md`, `docs/recovery-format.md`, `docs/decisions.md` (add D056 including wire-transport evaluation), `docs/roadmap.md`, `docs/runbook.md`, `docs/development.md`, `CHANGELOG.md`.

---

### Task 1: Streaming Git-Object Capture Retention & Typed Packed-Store Errors

**Files:**
- Modify: `crates/git2-core/src/store.rs`, `crates/git2-core/src/store/packed.rs`, `crates/git2-core/src/retention.rs`, `crates/git2-core/src/recovery.rs`
- Test: `crates/git2-core/tests/integration/streaming.rs`, `crates/git2-core/tests/integration/retention.rs`

**Interfaces:**
- Produces:
  - `BoundedReader::stream_blob_to_cas(&mut self, id: GitOid, store: &RecoveryStore, known_cas: &BTreeSet<ContentId>) -> Result<Option<ContentId>>` (streams loose & non-delta packed blobs in 64 KiB chunks verifying Git SHA-1/SHA-256 digest while writing to CAS via `put_content_from_reader`—zero full-blob allocation!)
  - `retention::verify` streams blob CAS entries through `CasReader` into `ObjectHasher` instead of `read_content_bounded` into a `Vec<u8>`
  - Typed `PackedObjects` error mapping in `store/packed.rs` (matching `gix_pack::data::decode::Error` / `gix_pack::bundle::find::Error` variants directly; zero string-substring matching!)

- [ ] **Step 1: Write failing 512 MiB committed-blob RSS test & typed packed-error tests**
Test cases:
- `adopt_checkpoint_and_verify_512mib_committed_blob_stays_under_128mib_rss` (loose AND packed non-delta 512 MiB blob!)
- `packed_corrupt_crc_returns_corrupt_object_not_object_not_found`
- `packed_missing_oid_returns_object_not_found_without_string_matching`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration streaming:: && cargo test -p git2-core --test integration retention::`
Expected: FAIL (currently hits `MAX_OBJECT_BYTES = 128 MiB` limit!).

- [ ] **Step 3: Implement streaming blob retention/verification and typed packed-store errors**
Keep trees/commits/tags capped reasonably (e.g. 64 MiB), while blobs stream up to `MAX_CAS_BYTES` (1 GiB) with 64 KiB chunk buffers. Verify `grep -rn "contains(\"not found\")" crates/git2-core/src/` returns zero matches.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration streaming:: && cargo test -p git2-core --test integration retention::`
Expected: PASS (512 MiB committed blob peak RSS < 128 MiB).

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/store.rs crates/git2-core/src/store/packed.rs crates/git2-core/src/retention.rs crates/git2-core/src/recovery.rs crates/git2-core/tests/integration/
git commit -m "feat(m35): stream Git blob capture/verify retention and use typed packed-store errors"
```

---

### Task 2: Userspace Power-Loss Write-Order Fault Simulator (CI) & Linux `dm-flakey` Harness

**Files:**
- Create: `crates/git2-core/src/durability_trace.rs`
- Modify: `crates/git2-core/src/lib.rs`, `recovery/disk.rs`, `transaction.rs`, `reftable.rs`, `migrate.rs`, `repack.rs`
- Create: `crates/git2-core/tests/integration/power_loss_sim.rs`, update `crates/git2-core/tests/integration/main.rs`
- Create: `scripts/verify-dm-flakey.sh`

**Interfaces:**
- Produces:
  - `durability_trace::DurabilityOp` (`CreateWrite`, `SyncFile`, `Rename`, `Unlink`, `Mkdir`, `SyncDir`) recorded only when `DURABILITY_TRACE_ENABLED` relaxed atomic is set
  - `power_loss_sim`: replays every crash point `k` across an operation's recorded op log, actively simulating:
    1. All un-fsynced `CreateWrite` truncated to 0 bytes or half-length (torn write),
    2. All un-fsynced `Rename`/`Unlink`/`Mkdir` dropped if their parent dir was not yet `SyncDir`'d,
    3. Reordered un-fsynced writes between two `SyncDir` barriers,
    and asserts `git2 recover` / `git2 recover --rollback` + `git2 verify` + `git fsck --full --strict` recover cleanly with zero lost pre-op state!
  - `scripts/verify-dm-flakey.sh`: standalone Linux root/loopback `dm-flakey` crash-loop verification script for bare-metal/VM pre-release runs

- [ ] **Step 1: Write `durability_trace.rs` and `power_loss_sim.rs` exercising `adopt`, `commit`, `reset --hard`, `switch`, `restore --view`, `gc`, `sidecar migrate`, `reftable` write+compaction, and native `merge`/`rebase`**

- [ ] **Step 2: Run `power_loss_sim` to surface any missing `sync_all()` or write-order bugs**
Run: `cargo test -p git2-core --test integration power_loss_sim::`
Expected: Fix EVERY missing file/directory `fsync` surfaced by the simulator until 100% of simulated power-loss states recover cleanly!

- [ ] **Step 3: Write `scripts/verify-dm-flakey.sh` and validate syntax (`bash -n`)**

- [ ] **Step 4: Run `power_loss_sim` and full core test suite**
Run: `cargo test -p git2-core --test integration power_loss_sim::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/durability_trace.rs crates/git2-core/src/ crates/git2-core/tests/integration/ scripts/verify-dm-flakey.sh
git commit -m "feat(m35): add CI power-loss write-order fault simulator and dm-flakey harness"
```

---

### Task 3: Long-Running Fuzzing Corpus Expansion & Randomized Stateful Command-Sequence Property Suite

**Files:**
- Create: `crates/git2-core/tests/integration/stateful_recovery_proptest.rs` (wired into `main.rs`)
- Modify: `.github/workflows/fuzz.yml`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Modify/Create: seed corpora under `fuzz/corpus/<target>/` for all 17+ fuzz targets

**Interfaces:**
- Produces:
  - Deterministic PRNG stateful command-sequence driver (`SEED` env-overridable, default 200 multi-step sequences in CI) executing random valid/invalid mixes of: worktree edits (regular/exec/symlink/non-UTF-8/binary), `add`, `rm`, `mv`, `commit`, `commit --amend`, `branch`, `switch`, `tag`, `stash`, `clean`, `reset`, `merge`, `rebase`, `cherry-pick`, `absorb`, `restack`, `gc`, `repack`, `undo`, `redo`, `restore --view` across SHA-1, SHA-256, reftable, sparse index, and shallow repo configurations
  - After every step, asserts: `git2 verify` passes, `git fsck --full --strict` passes, `git2 status -z` matches `git status --porcelain=v1 -z`, and `git2 undo` restores the exact pre-step `View` ID!

- [ ] **Step 1: Implement `stateful_recovery_proptest.rs` and expand fuzz corpora + `.github/workflows/fuzz.yml`**

- [ ] **Step 2: Run the randomized property suite and codec fuzz smoke tests**
Run: `cargo test -p git2-core --test integration stateful_recovery_proptest:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS (fix any edge-case composition bug surfaced!).

- [ ] **Step 3: Commit**
```bash
git add crates/git2-core/tests/integration/ fuzz/ .github/workflows/fuzz.yml
git commit -m "test(m35): add stateful recovery property suite and expand fuzz corpora"
```

---

### Task 4: Format `5\n` & CLI / `--json` `schema_version: 1` Stability Freeze + Wire-Transport Evaluation ADR

**Files:**
- Create: `docs/stability.md`
- Create: `crates/git2-cli/tests/integration/json_schema_freeze.rs` (wired into `main.rs`)
- Modify: `docs/decisions.md` (add **D056**: v1.0 durability, stability freeze, and formal wire-transport evaluation comparing `gix-transport` smart HTTP/SSH/credential helpers/proxies/instability vs delegated strict-argv `git`, concluding `v1.0` retains delegated `git` for remote network ops with a clear post-v1.0 re-evaluation trigger)
- Modify: `docs/recovery-format.md` (mark Format `5\n` frozen for v1.0; document additive compatibility & mandatory `sidecar migrate` contract for any future Format `6\n`)

- [ ] **Step 1: Write `json_schema_freeze.rs` pinning exact JSON keys, types, `schema_version: 1`, and structured exit codes (`0`–`6`) across every `--json`-enabled command**

- [ ] **Step 2: Write `docs/stability.md` and ADR D056 (including wire-transport evaluation matrix)**

- [ ] **Step 3: Run `json_schema_freeze` tests**
Run: `cargo test -p git2-cli --test integration json_schema_freeze::`
Expected: PASS.

- [ ] **Step 4: Commit**
```bash
git add docs/stability.md docs/decisions.md docs/recovery-format.md crates/git2-cli/tests/integration/
git commit -m "docs(m35): freeze Format 5 & CLI/JSON stability contracts and add ADR D056"
```

---

### Task 5: Full `v1.0` Linux Release Gate Verification & Experimental Warning Graduation

**Files:**
- Modify: `README.md`, `docs/roadmap.md`, `docs/compatibility.md`, `docs/design.md`, `docs/runbook.md`, `docs/development.md`, `CHANGELOG.md`
- Modify: `Cargo.toml` (version bump from `0.1.0-alpha.1` to `1.0.0-rc.1` or `1.0.0` per maintainer readiness — keeping `publish = false` until explicit publish authorization!)

- [ ] **Step 1: Run EVERY `v1.0` verification gate and record evidence**
Run all of:
1. `bash scripts/check.sh full` (fmt, clippy `-D warnings`, full workspace tests including `PATH=""` 100% zero-`git` local suite + `power_loss_sim` + `stateful_recovery_proptest` + `json_schema_freeze` + 512 MiB streaming RSS test, rustdoc `-D warnings`, release build, `scripts/demo.sh`)
2. `TLA2TOOLS_JAR=/tmp/tla2tools.jar bash scripts/verify-tla.sh` (all TLA+ specs + all 6 runtime trace validators)
3. `bash scripts/verify-kernel.sh` (all `git2-kernel` Verus proofs + Kani harnesses)
4. `cargo test -p git2-core --test integration codec_fuzz_smoke -- --nocapture` (all 17+ fuzz targets)
5. `bash scripts/compare-git.sh` & `bash scripts/benchmark.sh`
6. Check zero broken markdown links across `README.md` and `docs/*.md`

- [ ] **Step 2: Graduate from experimental warning on Linux**
Remove the "experimental / not safe for important repositories" banner from `README.md`, `docs/roadmap.md`, `docs/compatibility.md`, and `docs/recovery-format.md` (explicitly noting Linux is `v1.0`-ready while macOS/Windows remain M36 cross-platform work, and network transport remains delegated to installed `git` per D056).

- [ ] **Step 3: Re-run `bash scripts/check.sh full` to confirm docs + code + tests remain 100% green**
Expected: `All checks passed.`

- [ ] **Step 4: Commit**
```bash
git add README.md docs/ CHANGELOG.md Cargo.toml Cargo.lock
git commit -m "chore(m35): pass v1.0 Linux durability gate and graduate from experimental status"
```
