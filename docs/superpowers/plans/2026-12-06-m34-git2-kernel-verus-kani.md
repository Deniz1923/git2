# Milestone 34 — Verified `git2-kernel` (`Verus` & `Kani`) & Full TLA+ Trace Validation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Extract `git2`'s pure, syscall-free, `gix`-free safety-critical logic into an isolated `crates/git2-kernel` subcrate (honoring ADR D005), prove its core invariants deductively with **Verus** and bounded-model-check panic/overflow/codec safety with **Kani** in a dedicated pinned-toolchain CI workflow, ensure `git2-core` delegates directly to `git2-kernel` with zero duplicated logic, and achieve full end-to-end TLA+ runtime trace validation across every protocol.

**Architecture:** `crates/git2-kernel` is a tiny, `#![no_std]`-friendly (using `alloc` only, zero `std::fs`, zero `gix`, zero `rustix`, zero `unsafe`) workspace crate containing four pure verification domains:
1. **`path_guard`:** repository-relative path & pathspec safety validator (`checked_split`, `.git` component rejection, pseudo-file allowlist, checkpoint tag name validator).
2. **`journal_fsm`:** 4-phase pending-transaction state machine (`Prepared -> Applying -> Finalizing -> Committed`), idempotent recovery/rollback decision function, and native merge/rebase sequencer phase transitions.
3. **`gc_graph`:** GC reachability closure & horizon cutoff invariants (proving no node reachable from `HEAD..=horizon`, `tags`, or `pending` is ever emitted in the deletion set, and packed-CAS shared-chunk liveness).
4. **`codecs`:** bounded binary framing/bounds math and pure encode/decode round-trip parsers (`View` v2–v6, `Operation` v1–v2, `CapturePolicy`, `PendingRecord`, `DelegatedRecord`, `MutationPlan` actions 1–15, `ChunkRecipe`, `.g2i` pack index header/binary search).

`git2-core` imports `git2-kernel` directly and deletes its old duplicated copies so the verified functions ARE the production functions. Verus (`cfg(verus_keep_ghost)` / `vstd`) and Kani (`cfg(kani)`) run in a dedicated GitHub Actions workflow (`.github/workflows/verify-kernel.yml`) using their pinned toolchains without pinning back the main Rust `1.98.0` workspace toolchain. End-to-end TLC runtime trace validation (`scripts/verify-tla.sh`) expands from `PendingTransactionTrace` to cover `GcHorizonTrace`, `SidecarMigrateTrace`, `PackedCasGcTrace`, `ReftableStackTrace`, and `NativeMergeSequencerTrace`.

**Tech Stack:** Rust `1.98.0` (main workspace), `crates/git2-kernel` (zero external deps except optional `vstd` under Verus), pinned **Verus** release binary, pinned **Kani** (`cargo-kani`), pinned TLC (`tla2tools.jar v1.7.4`).

**Spec:** [docs/roadmap.md](../../roadmap.md#L428-L446), [docs/decisions.md](../../decisions.md#L88-L95) (D005), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D055).

## Global Constraints

- **Zero duplicated safety logic:** Every function extracted into `git2-kernel` MUST be deleted from `git2-core` and called directly from `git2-kernel`. No shadow/mirror copies!
- **Toolchain independence:** `cargo test --workspace --all-targets`, `cargo clippy`, and `cargo fmt` MUST stay 100% green on standard Rust `1.98.0` with zero Verus/Kani dependencies compiled into the production binary (Verus ghost annotations gated behind `#[cfg(verus_keep_ghost)]` or verified companion modules importing the exact same kernel code; Kani proofs gated behind `#[cfg(kani)]`).
- **Zero `unsafe` in `git2-kernel`:** `#![forbid(unsafe_code)]`, `#![deny(clippy::arithmetic_side_effects)]` (or checked arithmetic everywhere in codecs/bounds).
- **Deterministic, reproducible CI:** Verus and Kani versions + SHA-256 checksums are pinned in `scripts/verify-kernel.sh` and `.github/workflows/verify-kernel.yml` (matching `scripts/verify-tla.sh`'s pinned `tla2tools.jar` pattern).

## Review Focus

1. **Verus/Kani toolchain syntax compatibility with Rust `1.98.0` edition `2024`:** Verus uses its own bundled `rustc` (often trailing latest stable Rust by a few releases). Keeping `crates/git2-kernel` at `edition = "2021"` (or `rust-version` compatible with both pinned Verus and workspace `1.98.0`) while `git2-core`/`git2-cli` remain `edition = "2024"` prevents toolchain lock-in! Pinned in Task 1.
2. **Integer overflow / panic-freedom in binary codec bounds math:** Every `add_sizes`, `check_count`, `checked_field`, and slice indexing operation in `codecs` must be proven overflow-free and panic-free for arbitrary byte slices under Kani (`kani::any()`). Pinned in Task 3.
3. **Path escape edge cases (`\0`, `.git`, `.GIT` case check if applicable, leading/trailing `/`, `.` / `..`, empty components):** Verus postcondition must formally prove that if `checked_split(path)` returns `Ok((parents, leaf))`, then NO component is empty, `.`, `..`, `.git`, or contains `/` or `\0`, and joining them reconstructs `path` verbatim. Pinned in Task 2.
4. **GC deletion safety proof:** Verus must deductively prove `forall x in deletion_set: !reachable(roots, x)` for BOTH loose records AND packed-CAS chunks referenced through live recipes! Pinned in Task 2.
5. **Trace validation fidelity:** Runtime traces exported from real failpoint tests must validate against the ACTUAL `Next` relation of each TLA+ spec (never a weakened stub spec) with zero stuttering mismatches. Pinned in Task 5.

---

## File Structure

- Modify: `Cargo.toml` — add `"crates/git2-kernel"` to workspace `members` and `[workspace.dependencies]`.
- Create: `crates/git2-kernel/Cargo.toml` — zero non-dev dependencies, `edition = "2021"` (Verus/Kani compatible + compiles seamlessly in Rust `1.98.0` workspace), `unsafe_code = "forbid"`.
- Create: `crates/git2-kernel/src/lib.rs`
- Create: `crates/git2-kernel/src/path_guard.rs` — `checked_split`, `validate_tag_name`, `validate_pseudo_path`, `validate_archive_entry_path`, plus Verus specs/proofs and Kani harnesses.
- Create: `crates/git2-kernel/src/journal_fsm.rs` — `PendingPhase`, `JournalState`, `RecoveryDecision`, `SequencerPhase`, transition & idempotence proofs (Verus + Kani).
- Create: `crates/git2-kernel/src/gc_graph.rs` — `GcGraph`, `compute_reachability`, `compute_deletions`, horizon cutoff & packed-chunk liveness proofs (Verus + Kani).
- Create: `crates/git2-kernel/src/codecs.rs` — bounded framing primitives (`add_sizes`, `check_count`, `checked_field`, `take_exact`, `read_u64`, `read_bytes`), pure `Policy`/`Operation`/`View`(v2–v6)/`PendingRecord`/`DelegatedRecord`/`MutationPlan`(tags 1–15)/`ChunkRecipe`/`PackIndex` decoders & encoders + Kani panic/overflow/round-trip harnesses.
- Modify: `crates/git2-core/Cargo.toml` — depend on `git2-kernel.workspace = true`.
- Modify: `crates/git2-core/src/paths.rs`, `recovery.rs`, `recovery/codec.rs`, `recovery/pack.rs`, `transaction/codec.rs`, `transaction.rs`, `gc.rs`, `sidecar.rs`, `sequencer.rs` — replace local implementations with direct calls/re-exports to `git2-kernel`.
- Modify: `crates/git2-core/src/trace.rs` & `crates/git2-core/tests/integration/protocol_traces.rs` — emit & export runtime traces for all 6 protocols.
- Create: `spec/tla/GcHorizonTrace.tla/.cfg`, `SidecarMigrateTrace.tla/.cfg`, `PackedCasGcTrace.tla/.cfg`, `ReftableStackTrace.tla/.cfg`, `NativeMergeSequencerTrace.tla/.cfg`.
- Create: `scripts/verify-kernel.sh` — runs pinned Verus proofs + Kani harnesses locally and in CI.
- Create: `.github/workflows/verify-kernel.yml` — dedicated CI job running `scripts/verify-kernel.sh`.
- Modify: `scripts/verify-tla.sh` — validate all 6 runtime trace specs under TLC.

---

### Task 1: Scaffold `crates/git2-kernel` Workspace Boundary & Wire into `git2-core`

**Files:**
- Modify: `Cargo.toml`, `crates/git2-core/Cargo.toml`
- Create: `crates/git2-kernel/Cargo.toml`, `crates/git2-kernel/src/lib.rs`, `crates/git2-kernel/src/error.rs`

**Interfaces:**
- Produces:
  - `git2_kernel::KernelError` (pure enum, `Display`, mapped cleanly into `git2_core::Error` via `From<KernelError>`)
  - Zero external runtime deps, `#![forbid(unsafe_code)]`, `edition = "2021"` for dual Verus + Rust `1.98.0` compatibility

- [ ] **Step 1: Create `crates/git2-kernel` and add to workspace `Cargo.toml`**

- [ ] **Step 2: Verify clean build, clippy, and rustdoc on the workspace**
Run: `cargo test --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 3: Commit**
```bash
git add Cargo.toml Cargo.lock crates/git2-kernel/ crates/git2-core/Cargo.toml
git commit -m "feat(m34): scaffold isolated pure git2-kernel subcrate (D005)"
```

---

### Task 2: Extract `path_guard`, `journal_fsm`, and `gc_graph` into `git2-kernel` with Deductive Verus Proofs

**Files:**
- Create: `crates/git2-kernel/src/path_guard.rs`, `journal_fsm.rs`, `gc_graph.rs`
- Modify: `crates/git2-core/src/paths.rs`, `recovery.rs`, `sidecar.rs`, `transaction.rs`, `gc.rs`, `sequencer.rs`
- Test: `crates/git2-kernel` unit tests + existing `git2-core` integration suite

**Interfaces:**
- Produces:
  - `path_guard::{checked_split, validate_tag_name, validate_pseudo_path, validate_archive_entry_path}`
  - `journal_fsm::{PendingPhase, JournalDecision, decide_recovery, decide_rollback, next_phase, SequencerTransition}`
  - `gc_graph::{GcInput, GcResult, compute_gc_deletions}` (pure graph over integer/digest IDs: `head_chain`, `horizon_idx`, `tag_roots`, `pending_roots`, `recipes -> chunks`)

- [ ] **Step 1: Write Verus specifications & proofs + unit tests in `git2-kernel`**
Core Verus theorems to prove:
- `lemma_checked_split_no_escape`: `Ok((parents, leaf))` implies no empty component, no `.`, no `..`, no `.git`, no `/` or `\0` byte, and exact reconstruction.
- `lemma_journal_recovery_idempotent`: applying `decide_recovery` twice after any crash phase reaches a fixed point and never transitions backwards from `Committed` or drops `before_durable`.
- `lemma_gc_never_deletes_reachable`: for every `id` in `compute_gc_deletions(input)`, `id` is NOT reachable from `HEAD..=horizon`, any tag root, any active pending root, or any chunk referenced by a reachable recipe.

- [ ] **Step 2: Run unit tests to verify failure before extraction**
Run: `cargo test -p git2-kernel`
Expected: FAIL.

- [ ] **Step 3: Implement the three modules in `git2-kernel` and delete the duplicated implementations from `git2-core` (delegating directly)**

- [ ] **Step 4: Run workspace tests + Verus verification**
Run: `cargo test --workspace --all-targets`
Expected: PASS (with zero duplicated logic verified via grep).

- [ ] **Step 5: Commit**
```bash
git add crates/git2-kernel/ crates/git2-core/
git commit -m "feat(m34): extract path_guard, journal_fsm, and gc_graph into git2-kernel with Verus proofs"
```

---

### Task 3: Extract Pure Binary Codecs into `git2-kernel` with Kani Bounded Model-Checking Harnesses

**Files:**
- Create: `crates/git2-kernel/src/codecs.rs` (and submodules `codecs/view.rs`, `codecs/operation.rs`, `codecs/transaction.rs`, `codecs/pack.rs`)
- Modify: `crates/git2-core/src/recovery/codec.rs`, `crates/git2-core/src/recovery/pack.rs`, `crates/git2-core/src/transaction/codec.rs`
- Test: `crates/git2-kernel` Kani harnesses (`#[cfg(kani)]`) + `git2-core` codec & fuzz smoke tests

**Interfaces:**
- Produces:
  - Pure encode/decode functions for `Policy`, `Operation` (v1/v2), `View` (v2–v6), `PendingRecord`, `DelegatedRecord` (v6), `MutationPlan` (tags 1–15), `ChunkRecipe`, and `PackIndex` header/lookup
  - Kani harnesses (`#[kani::proof]`, `#[kani::unwind(...)]`) proving:
    1. **Panic-freedom & overflow-freedom** on arbitrary bounded byte slices for every decoder (`decode_policy`, `decode_operation`, `decode_view`, `decode_pending`, `decode_delegated`, `decode_plan`, `decode_recipe`, `decode_pack_index`)
    2. **Encode/decode round-trip identity** (`decode(&encode(&x)) == Ok(x)`) for all valid bounded structures
    3. **Strict canonicality** (non-canonical headers, unsorted arrays, trailing bytes always return `Err`)

- [ ] **Step 1: Write Kani harnesses and round-trip unit tests in `crates/git2-kernel/src/codecs.rs`**

- [ ] **Step 2: Move pure codec encode/decode bodies from `git2-core` into `git2-kernel` and re-export/wrap in `git2-core`**

- [ ] **Step 3: Run `cargo test --workspace --all-targets` and `codec_fuzz_smoke`**
Run: `cargo test --workspace --all-targets`
Expected: PASS.

- [ ] **Step 4: Commit**
```bash
git add crates/git2-kernel/ crates/git2-core/
git commit -m "feat(m34): extract binary codecs into git2-kernel with Kani panic/round-trip harnesses"
```

---

### Task 4: Pinned Verus + Kani Verification Script & Dedicated CI Workflow

**Files:**
- Create: `scripts/verify-kernel.sh`
- Create: `.github/workflows/verify-kernel.yml`

**Interfaces:**
- Produces:
  - `scripts/verify-kernel.sh`: verifies SHA-256 of pinned Verus release + runs `verus` over `crates/git2-kernel/src/lib.rs`, installs/runs pinned `cargo-kani` over all `#[kani::proof]` harnesses in `crates/git2-kernel`, exits non-zero on any proof failure or unproven assertion
  - `.github/workflows/verify-kernel.yml`: triggers on push/PR touching `crates/git2-kernel/`, `scripts/verify-kernel.sh`, or `Cargo.toml` + scheduled weekly run

- [ ] **Step 1: Implement `scripts/verify-kernel.sh` and `.github/workflows/verify-kernel.yml`**

- [ ] **Step 2: Validate script shellcheck/syntax and run Verus + Kani checks (or dry-run verify locally if tools installed)**
Run: `bash -n scripts/verify-kernel.sh`
Expected: PASS (exit 0).

- [ ] **Step 3: Commit**
```bash
git add scripts/verify-kernel.sh .github/workflows/verify-kernel.yml
git commit -m "ci(m34): add pinned Verus and Kani verification script and workflow for git2-kernel"
```

---

### Task 5: End-to-End TLA+ Runtime Trace Validation Across All Protocols & Docs Lockstep

**Files:**
- Modify: `crates/git2-core/src/trace.rs`, `crates/git2-core/src/gc.rs`, `crates/git2-core/src/migrate.rs`, `crates/git2-core/src/reftable.rs`, `crates/git2-core/src/sequencer.rs`
- Modify: `crates/git2-core/tests/integration/protocol_traces.rs`
- Create: `spec/tla/GcHorizonTrace.tla/.cfg`, `SidecarMigrateTrace.tla/.cfg`, `PackedCasGcTrace.tla/.cfg`, `ReftableStackTrace.tla/.cfg`, `NativeMergeSequencerTrace.tla/.cfg`
- Modify: `scripts/verify-tla.sh`, `spec/tla/README.md`
- Modify: `README.md`, `docs/design.md`, `docs/development.md`, `docs/decisions.md` (add D055), `docs/roadmap.md`, `CHANGELOG.md`

- [ ] **Step 1: Add trace emission hooks (`trace::emit_*`) in `gc.rs`, `migrate.rs`, `reftable.rs`, and `sequencer.rs` (zero-overhead relaxed `AtomicBool` fast path when disabled)**

- [ ] **Step 2: Write runtime trace-export integration tests in `protocol_traces.rs` covering failpoints + recovery for every protocol**

- [ ] **Step 3: Write the 5 new `*Trace.tla` / `.cfg` validator specs and wire them into `scripts/verify-tla.sh`**

- [ ] **Step 4: Run full workspace tests + `scripts/verify-tla.sh` (when `tla2tools.jar` present) + `bash scripts/check.sh full`**
Expected: `All checks passed.` and `All TLA+ specifications and runtime trace checks passed.`

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/ spec/tla/ scripts/verify-tla.sh docs/ README.md CHANGELOG.md
git commit -m "feat(m34): complete end-to-end TLA+ trace validation, docs, and ADR D055"
```
