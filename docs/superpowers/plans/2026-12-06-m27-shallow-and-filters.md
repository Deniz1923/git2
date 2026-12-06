# Milestone 27 — Shallow Clones & Safe External Filters / Git LFS Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Support shallow repositories (`.git/shallow`) and external clean/smudge/process filters (including Git LFS) safely inside Format `4\n` recovery stores, delivering full Git parity on filter drivers plus offline byte-for-byte `undo`/`restore --view` recovery without re-running filters.

**Architecture:** Shallow boundary OIDs are parsed from `<common_dir>/shallow`, stored additively in `git2-view\0\x05` (non-shallow repos keep emitting v2/v3/v4 unchanged), honored by `retention.rs` so commit-parent traversal stops cleanly at shallow grafts while still requiring trees/blobs/non-shallow parents, and restored transactionally via `Action::WriteShallow` (tag `14`) with staged-inode `shallow.lock`. External filters extend `RepoFilter` in `crates/git2-core/src/filter.rs` (extracted from `stage.rs`) to execute `clean`, `smudge`, and Git's long-running `process` pkt-line v2 protocol under a `git2.runFilters = auto|true|false` trust policy (global/system drivers trusted in `auto`; repo-local drivers require explicit opt-in), while recovery capture/restore always reads and restores raw worktree bytes and raw index pointers without invoking filters.

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), `gix 0.84.0` (`gix-filter`, `gix-packetline`, `gix-shallow`), `rustix`, TLC (`tla2tools.jar v1.7.4`), `cargo-fuzz`.

**Spec:** [docs/roadmap.md](../../roadmap.md#L342-L350), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADRs D047, D048).

## Global Constraints

- Strictly additive within Format `4\n`: non-shallow repos continue writing `git2-view\0\x02`/`\x03`/`\x04` byte-for-byte; `git2-view\0\x05` is emitted only when `shallow_oids` is non-empty.
- `unsafe_code = "forbid"`, `clippy::all` + `clippy::pedantic` clean, zero `todo!()` placeholders, zero `#[ignore]` tests.
- Capture and `restore --view` / `undo` / `redo` MUST NEVER invoke external filters; they capture and restore exact worktree bytes and exact index bytes offline (`PATH=""` verified).
- Filter processes must respect `policy.max_file_bytes` and a configurable timeout (`git2.filterTimeoutSeconds`, default `300`), never follow symlinks, and never invoke shell interpolation for `process` command arguments outside Git's documented `sh -c` semantics when explicitly trusted.
- Linked worktrees share `<common_dir>/shallow`; shallow grafts apply identically across SHA-1 and SHA-256 repositories and across files and reftable backends.

## Review Focus

1. **Corrupt or unsorted `.git/shallow` file (duplicate OIDs, non-hex lines, wrong hash width, trailing garbage):** Must refuse before capture/mutation with `Error::CorruptObject` / `Error::UnsupportedRepository`, never silently drop a graft line. Pinned in Task 1.
2. **Shallow graft whose commit object itself is missing vs whose parent is missing:** A shallow graft commit MUST exist locally (error if absent); only its *parents* are pruned by the graft boundary. Pinned in Task 2.
3. **Untrusted repo-local `.git/config` defining `filter.evil.clean = "touch /tmp/pwned"`:** Under default `git2.runFilters = auto`, repo-local filter commands MUST be refused before spawning any child process, whereas global `~/.gitconfig` `filter.lfs.process` succeeds out of the box. Pinned in Task 4.
4. **Filter process returning `status=error` or `status=abort` or exceeding `max_file_bytes` mid-stream:** Must abort cleanly before journal `Applying`, leaving worktree/index untouched and killing/reaping the filter child cleanly. Pinned in Task 5.
5. **Unshallow / deepen / `fetch --depth` external change:** After `git fetch --unshallow` removes `.git/shallow`, `git2 undo` must restore `.git/shallow` (via `Action::WriteShallow`) and `git2 redo` must remove it again cleanly, surviving failpoints at `shallow.lock`. Pinned in Task 3.

---

## File Structure

- Create: `crates/git2-core/src/shallow.rs` — parse, validate, format, and lock-update `<common_dir>/shallow` (SHA-1 & SHA-256).
- Create: `crates/git2-core/src/filter.rs` — trust policy (`FilterTrust`, `git2.runFilters`), clean/smudge one-shot runner, long-running `filter.<name>.process` pkt-line v2 client, bounded streaming I/O, and unified `RepoFilter` extracted from `stage.rs`.
- Modify: `crates/git2-core/src/recovery/codec.rs` — add `VIEW_MAGIC_V5 = b"git2-view\0\x05"`, `View::shallow_oids: Vec<GitOid>`, strict sorted encode/decode, size accounting.
- Modify: `crates/git2-core/src/retention.rs` — pass `shallow_oids: &BTreeSet<GitOid>` into `walk` / `Graph` so commit parents of shallow OIDs are skipped while tree/commit itself remain required.
- Modify: `crates/git2-core/src/transaction/codec.rs` & `crates/git2-core/src/transaction.rs` — add `Action::WriteShallow` (tag `14`), staged-inode `shallow.lock` apply/recover/rollback, shallow consistency fingerprinting in `consistency.rs`.
- Modify: `crates/git2-core/src/repository.rs` — remove unconditional shallow refusal at `repository.rs:487`, capture `shallow_oids` from `<common_dir>/shallow` into `View`, validate shallow grafts.
- Modify: `crates/git2-core/src/stage.rs`, `switch.rs`, `reset.rs`, `restore_path.rs`, `stash.rs`, `patch.rs`, `diff.rs` — migrate `RepoFilter` import to `crate::filter`, pass filter policy (`--run-filters`/`--no-filters`), ensure raw capture on views and filtered conversion on staging/checkout.
- Modify: `crates/git2-core/src/verify.rs`, `gc.rs`, `view_inspect.rs`, `restore.rs`, `oplog.rs`, `json.rs` — handle `View::shallow_oids` in verification, diffs, restore planning, and `--json`.
- Modify: `crates/git2-core/src/fuzz_targets.rs` & Create: `fuzz/fuzz_targets/fuzz_shallow_and_filter_pktline.rs`.
- Create: `spec/tla/ShallowRetention.tla`, `spec/tla/ShallowRetention.cfg`, update `scripts/verify-tla.sh`.
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/local.rs` — add `--run-filters` / `--no-filters` where relevant (`add`, `switch`, `reset`, `restore`, `checkout`, `stash`), expose shallow info in `show --view` / `status --json`.
- Test: `crates/git2-core/tests/integration/shallow.rs`, `crates/git2-core/tests/integration/filters_lfs.rs`, `crates/git2-cli/tests/integration/shallow_filters_cli.rs` (wired into `main.rs`).

---

## Binary Format Extensions (Additive inside Format `4\n`)

### `git2-view\0\x05` (Shallow-aware View)
```text
magic:              11 bytes  b"git2-view\0\x05"
object_format:      u8        0x01 = SHA-1, 0x02 = SHA-256
ref_storage:        u8        0x00 = Files, 0x01 = Reftable
shallow_count:      u64       must be >= 1 (canonicality: empty shallow emits v2/v3/v4)
shallow_oids[N]:    N * oid_len bytes, strictly ascending by byte order
...standard View body (head, refs, index, files, retained_objects)...
```
*Canonicality rule:* `View::encode` emits `v5` iff `!self.shallow_oids.is_empty()`. Decoding `v5` with `shallow_count == 0` or unsorted/duplicate `shallow_oids` returns `Error::CorruptRecovery`.

### `MutationPlan` Action Tag `14`: `WriteShallow`
```text
tag:                u8        14
has_expected:       u8        0 or 1
expected_before:    bytes     (present if has_expected == 1; exact canonical shallow file bytes)
has_target:         u8        0 or 1
target:             bytes     (present if has_target == 1)
```

---

### Task 1: Shallow File Parser, Validator, and `git2-view\0\x05` Codec

**Files:**
- Create: `crates/git2-core/src/shallow.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Modify: `crates/git2-core/src/recovery/codec.rs`
- Modify: `crates/git2-core/src/fuzz_targets.rs`
- Test: `crates/git2-core/tests/integration/shallow.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Produces:
  - `shallow::parse_shallow_bytes(bytes: &[u8], format: ObjectFormat) -> Result<Vec<GitOid>>` (sorted, deduplicated check — rejects duplicates, invalid hex, wrong length, missing trailing LF on non-empty, or blank lines)
  - `shallow::format_shallow_bytes(oids: &[GitOid]) -> Vec<u8>` (each OID lowercase hex + `\n`, strictly sorted)
  - `shallow::read_shallow_file(common_dir: &Path, format: ObjectFormat) -> Result<Option<(Vec<u8>, Vec<GitOid>)>>`
  - `View::shallow_oids: Vec<GitOid>` (default empty in v2/v3/v4; encoded/decoded in `VIEW_MAGIC_V5`)

- [ ] **Step 1: Write failing unit & codec tests for `shallow::parse_shallow_bytes` and `View` v5 round-trip**

```rust
#[test]
fn shallow_parse_rejects_corrupt_and_duplicate_entries() {
    let oid = GitOid::from_hex_in(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", ObjectFormat::Sha1).unwrap();
    let valid = format!("{oid}\n");
    assert_eq!(parse_shallow_bytes(valid.as_bytes(), ObjectFormat::Sha1).unwrap(), vec![oid]);
    // Duplicate rejected
    let dup = format!("{oid}\n{oid}\n");
    assert!(parse_shallow_bytes(dup.as_bytes(), ObjectFormat::Sha1).is_err());
    // Wrong width rejected
    assert!(parse_shallow_bytes(valid.as_bytes(), ObjectFormat::Sha256).is_err());
    // Trailing garbage / missing newline rejected
    assert!(parse_shallow_bytes(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", ObjectFormat::Sha1).is_err());
}

#[test]
fn view_v5_round_trip_and_canonical_rejection() {
    // Non-empty shallow_oids encodes with VIEW_MAGIC_V5 for both SHA-1/SHA-256 and Files/Reftable.
    // Empty shallow_oids still encodes with v2/v3/v4 (byte-identical to pre-M27).
    // Hand-crafted v5 with shallow_count == 0 or unsorted shallow_oids returns Error::CorruptRecovery.
}
```

- [ ] **Step 2: Run tests to verify they fail**
Run: `cargo test -p git2-core --test integration shallow::`
Expected: FAIL (module/field not defined).

- [ ] **Step 3: Implement `crates/git2-core/src/shallow.rs` and `VIEW_MAGIC_V5` in `recovery/codec.rs`**
Enforce `MAX_RECORDS`, checked size arithmetic in `View::encoded_size`, strict ascending order on `shallow_oids`, and `shallow_count >= 1` for v5. Update `fuzz_view_decode` so v5 is exercised immediately.

- [ ] **Step 4: Run tests and clippy**
Run: `cargo test -p git2-core --test integration shallow:: && cargo clippy -p git2-core --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/shallow.rs crates/git2-core/src/lib.rs crates/git2-core/src/recovery/codec.rs crates/git2-core/tests/integration/
git commit -m "feat(m27): add shallow file parser and git2-view v5 shallow codec"
```

---

### Task 2: Graft-Bounded Object Retention, Discovery Unlock & Consistency Fingerprinting

**Files:**
- Modify: `crates/git2-core/src/retention.rs`
- Modify: `crates/git2-core/src/repository.rs`
- Modify: `crates/git2-core/src/consistency.rs`
- Modify: `crates/git2-core/src/verify.rs`
- Test: `crates/git2-core/tests/integration/shallow.rs`

**Interfaces:**
- Consumes: `shallow::read_shallow_file`, `View::shallow_oids`
- Produces:
  - `retention::retain_roots_shallow(store, objects, roots, shallow: &BTreeSet<GitOid>, known_cas) -> Result<Vec<RetainedObject>>` (and internal `Graph::with_shallow`)
  - Updated `retention::verify(store, view)` honoring `view.shallow_oids`
  - `MetadataFingerprint` includes `<common_dir>/shallow` raw bytes/hash so concurrent `git fetch --deepen` triggers capture retry

- [ ] **Step 1: Write failing integration tests for shallow adoption, retention, and missing-graft rejection**
Test fixtures created with real `git clone --depth=1 file://...` (both SHA-1 and SHA-256, and reftable):
- `adopt_shallow_clone_succeeds_and_retains_reachable_objects_stopping_at_graft`
- `shallow_graft_commit_itself_missing_is_refused` (remove graft commit loose object, verify `adopt`/`verify` fails with `ObjectNotFound` / `CorruptRecovery`)
- `shallow_non_graft_parent_missing_is_refused` (depth=2, delete middle commit -> must still fail)
- `git2_verify_passes_on_shallow_view_and_detects_tampered_shallow_oids`

- [ ] **Step 2: Run tests to verify they fail**
Run: `cargo test -p git2-core --test integration shallow::`
Expected: FAIL with `"shallow clones are not supported"`.

- [ ] **Step 3: Update `retention.rs`, `repository.rs`, `consistency.rs`, and `verify.rs`**
In `retention.rs::Graph::visit`, when visiting `ObjectKind::Commit`, always enqueue the commit's `tree`, and enqueue `commit.parents` **only if** `!self.shallow.contains(&id)`. In `repository.rs`, remove the unconditional shallow refusal, read `<common_dir>/shallow`, verify every shallow OID parses validly, and populate `View::shallow_oids`. Also verify that `git2 log` / `rev-parse` / `diff` respect shallow boundaries cleanly without erroring on missing graft parents.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration shallow::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/retention.rs crates/git2-core/src/repository.rs crates/git2-core/src/consistency.rs crates/git2-core/src/verify.rs crates/git2-core/tests/integration/shallow.rs
git commit -m "feat(m27): bound object retention at shallow grafts and unlock shallow discovery"
```

---

### Task 3: Transactional `Action::WriteShallow` (Tag `14`), Restore, Undo/Redo, GC & Crash Matrix

**Files:**
- Modify: `crates/git2-core/src/transaction/codec.rs`
- Modify: `crates/git2-core/src/transaction.rs`
- Modify: `crates/git2-core/src/restore.rs`
- Modify: `crates/git2-core/src/oplog.rs`, `view_inspect.rs`, `gc.rs`, `sidecar.rs`
- Create: `spec/tla/ShallowRetention.tla`, `spec/tla/ShallowRetention.cfg`
- Modify: `scripts/verify-tla.sh`
- Test: `crates/git2-core/tests/integration/shallow.rs`

**Interfaces:**
- Consumes: `shallow::format_shallow_bytes`, `View::shallow_oids`
- Produces:
  - `Action::WriteShallow { expected_before: Option<BString>, target: Option<BString> }` (plan tag `14`)
  - Staged-inode lock acquisition on `<common_dir>/shallow.lock` with idempotent resume and rollback

- [ ] **Step 1: Write failing tests for shallow restore, deepen/unshallow undo/redo, and failpoints**
Test cases:
- `undo_after_git_fetch_unshallow_restores_shallow_file_and_redo_removes_it`
- `shallow_linked_worktree_captures_and_restores_common_shallow_safely`
- `shallow_write_failpoint_crash_recover_and_rollback_matrix` (failpoint before/after `shallow.lock` rename -> `recover` completes idempotently; `recover --rollback` restores exact pre-op shallow bytes)
- `shallow_gc_preserves_graft_bounded_objects_and_passes_verify`
- `shallow_restore_passes_git_fsck_full_strict`

- [ ] **Step 2: Run tests to verify they fail**
Run: `cargo test -p git2-core --test integration shallow::`
Expected: FAIL.

- [ ] **Step 3: Implement `Action::WriteShallow` (tag 14), planner diffing in `restore.rs`, `oplog`/`view_inspect` shallow change summaries, and `ShallowRetention.tla`**
Model graft-bounded reachability + `Action::WriteShallow` crash safety in `spec/tla/ShallowRetention.tla` and register it in `scripts/verify-tla.sh`.

- [ ] **Step 4: Run Rust tests + TLC verification**
Run: `cargo test -p git2-core --test integration shallow:: && cargo test -p git2-core --test integration transaction::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/transaction/ crates/git2-core/src/transaction.rs crates/git2-core/src/restore.rs crates/git2-core/src/oplog.rs crates/git2-core/src/view_inspect.rs spec/tla/ShallowRetention.* scripts/verify-tla.sh crates/git2-core/tests/integration/shallow.rs
git commit -m "feat(m27): add transactional WriteShallow action, undo/redo, and TLA+ spec"
```

---

### Task 4: External Filter Trust Policy (`git2.runFilters`) & Clean/Smudge Driver Execution

**Files:**
- Create: `crates/git2-core/src/filter.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Modify: `crates/git2-core/src/stage.rs` (remove inline `RepoFilter`, re-export/use `crate::filter::RepoFilter`)
- Modify: `crates/git2-core/src/switch.rs`, `reset.rs`, `restore_path.rs`, `stash.rs`, `patch.rs`, `diff.rs`
- Test: `crates/git2-core/tests/integration/filters_lfs.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Produces:
  - `pub enum FilterPolicy { Auto, AllowAll, DenyAll }` (parsed from `git2.runFilters`, overridden by CLI `--run-filters` / `--no-filters`)
  - `pub struct FilterDriverSpec { name: BString, clean: Option<BString>, smudge: Option<BString>, process: Option<BString>, required: bool, defined_in_repo_config: bool }`
  - `pub(crate) struct RepoFilter<'repo>` with `new_clean_with_policy`, `new_smudge_with_policy`, `convert_to_git`, `convert_to_worktree`
  - Config source provenance check via `gix::config::File` value origin (`Source::Local` / `Source::Worktree` => repo-local; `Source::Git` / `Source::User` / `Source::System` => user-trusted in `Auto`)

- [ ] **Step 1: Write failing tests for filter trust policy and one-shot `clean`/`smudge` drivers**
Test cases:
- `auto_policy_refuses_repo_local_filter_driver_before_execution` (assert sentinel file is NOT created!)
- `auto_policy_allows_global_config_filter_driver` (simulates `git lfs install` in global config)
- `explicit_run_filters_allows_repo_local_clean_and_smudge_matching_git` (custom clean/smudge driver, compare staged blob OID and checked-out worktree bytes with `git add` / `git checkout`)
- `no_filters_refuses_required_driver_and_skips_optional_driver`
- `non_required_filter_failure_passes_through_bytes_like_git_while_required_fails_before_mutation`

- [ ] **Step 2: Run tests to verify they fail**
Run: `cargo test -p git2-core --test integration filters_lfs::`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/filter.rs` trust resolution + one-shot `clean`/`smudge` execution**
Inspect config value provenance (`gix::config::Source`) per `filter.<name>.{clean,smudge,process}`. Execute trusted one-shot clean/smudge commands with `%f` safely quoted/substituted matching Git's `sq_quote_buf`, enforcing `policy.max_file_bytes` on stdout and `git2.filterTimeoutSeconds` timeout, killing and reaping child processes on limit/timeout violation. Update all call sites (`stage.rs`, `switch.rs`, `reset.rs`, `restore_path.rs`, `stash.rs`, `patch.rs`, `diff.rs`).

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration filters_lfs:: && cargo test -p git2-core --test integration stage::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/filter.rs crates/git2-core/src/lib.rs crates/git2-core/src/stage.rs crates/git2-core/src/switch.rs crates/git2-core/src/reset.rs crates/git2-core/src/restore_path.rs crates/git2-core/src/stash.rs crates/git2-core/src/patch.rs crates/git2-core/src/diff.rs crates/git2-core/tests/integration/
git commit -m "feat(m27): add git2.runFilters trust policy and clean/smudge filter execution"
```

---

### Task 5: Long-Running `filter.<name>.process` Protocol (Git LFS Parity) & Raw-Byte Offline Recovery

**Files:**
- Modify: `crates/git2-core/src/filter.rs`
- Create: `fuzz/fuzz_targets/fuzz_shallow_and_filter_pktline.rs`
- Modify: `fuzz/Cargo.toml`, `crates/git2-core/src/fuzz_targets.rs`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Test: `crates/git2-core/tests/integration/filters_lfs.rs`

**Interfaces:**
- Consumes: `FilterDriverSpec`, `RepoFilter`
- Produces:
  - `ProcessFilterClient`: speaks Git's `git-filter-client` / `version=2` pkt-line handshake (`capability=clean`, `capability=smudge`), sends `command=clean|smudge`, `pathname=<path>`, flush, streaming payload packets, reads `status=success|error|abort` + bounded response stream, reuses one persistent child process across all paths in an operation, shuts down cleanly on `Drop`.
  - `fuzz_targets::fuzz_shallow_and_filter_pktline(data: &[u8])`

- [ ] **Step 1: Write failing tests with a mock LFS-compatible `process` filter driver (and real `git-lfs` if present)**
Test cases:
- `process_filter_v2_handshake_clean_and_smudge_roundtrip` (mock script speaking exact Git LFS pointer format `version https://git-lfs.github.com/spec/v1\noid sha256:...\nsize ...\n` over pkt-line v2)
- `lfs_style_add_commit_switch_and_offline_undo_without_filter_binary` (after `add` + `commit` + `switch`, delete/unset the filter binary AND run with `PATH=""`: `git2 undo` and `git2 restore --view` restore exact raw worktree bytes and exact LFS pointer bytes in index!)
- `process_filter_oversized_smudge_output_aborts_before_applying`
- `process_filter_malformed_pktline_or_abort_status_leaves_worktree_untouched`
- `process_filter_reuses_single_process_for_multiple_files` (verify invocation counter == 1 across 20 files)

- [ ] **Step 2: Run tests to verify they fail**
Run: `cargo test -p git2-core --test integration filters_lfs::`
Expected: FAIL.

- [ ] **Step 3: Implement `ProcessFilterClient` in `crates/git2-core/src/filter.rs` and add pkt-line/shallow fuzz target**
Parse pkt-line headers strictly (4-hex length `0000` flush, `0004..=fff0` data, max 65520 bytes per packet, reject invalid lengths/non-hex), enforce `max_file_bytes` incrementally while reading response packets, and drop-close stdin + reap child cleanly.

- [ ] **Step 4: Run tests and fuzz smoke**
Run: `cargo test -p git2-core --test integration filters_lfs:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/filter.rs crates/git2-core/src/fuzz_targets.rs fuzz/ crates/git2-core/tests/integration/
git commit -m "feat(m27): implement pkt-line v2 process filter protocol (Git LFS) and fuzz target"
```

---

### Task 6: CLI Flags, JSON Schema, Differential CLI Tests & Documentation Lockstep

**Files:**
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/json_out.rs`
- Test: `crates/git2-cli/tests/integration/shallow_filters_cli.rs`, `crates/git2-cli/tests/integration/main.rs`
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/recovery-format.md`, `docs/decisions.md` (add D047, D048), `docs/roadmap.md`, `docs/runbook.md`, `CHANGELOG.md`

**Interfaces:**
- Consumes: `FilterPolicy`, `View::shallow_oids`
- Produces:
  - CLI flags `--run-filters` / `--no-filters` on filter-invoking commands (`add`, `switch`, `checkout`, `reset`, `restore`, `stash`)
  - `show --view <id> --json` includes `"shallow_oids": [...]` (additive field in `schema_version: 1`)

- [ ] **Step 1: Write failing CLI integration tests**
Cover shallow clone adopt/commit/switch/reset/undo/redo, `--run-filters`/`--no-filters`, `PATH=""` offline undo of LFS-filtered files, `git push --mirror` privacy check (no shallow/filter recovery leak), and `--json` output with shallow OIDs.

- [ ] **Step 2: Run CLI tests to verify failure**
Run: `cargo test -p git2-cli --test integration shallow_filters_cli::`
Expected: FAIL.

- [ ] **Step 3: Wire CLI flags, JSON output, and update all docs (including ADRs D047 & D048)**

- [ ] **Step 4: Run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.` (fmt, clippy, workspace tests, rustdoc, release build, demo.sh).

- [ ] **Step 5: Commit**
```bash
git add crates/git2-cli/ docs/ README.md CHANGELOG.md
git commit -m "feat(m27): expose shallow/filter CLI options, docs, and ADRs D047-D048"
```
