# Milestone 29 — `fsmonitor` Integration & Opt-In Auto-Checkpoint Watcher Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver near-instant worktree scans on large repositories via Git `fsmonitor` / Linux `inotify` hints layered safely over `.git/git2/statcache`, plus a strictly opt-in, lock-respecting `git2 watch` daemon that captures debounced IDE edits as `git2:watch` checkpoints without interfering with interactive mutations.

**Architecture:** `fsmonitor` is strictly a **read-acceleration hint**, never a source of truth: `crates/git2-core/src/fsmonitor.rs` queries either Git's built-in `fsmonitor--daemon` IPC socket (`core.fsmonitor = true`), an explicitly trusted `core.fsmonitor` v2 hook, or `git2 watch`'s local Linux `inotify` event socket (`.git/git2/watch.sock`). Given a valid monotonic token and list of dirty paths, `capture` / `status` re-stats and hashes only the dirty paths plus racy-clean entries while reusing verified `statcache` entries for untouched paths; on ANY event overflow (`IN_Q_OVERFLOW`), token mismatch, socket error, ignore-file change (`.gitignore` / `.git/info/exclude`), or symlink/dir rename ambiguity, it falls back transparently to a full verified scan. `git2 watch` runs only when explicitly invoked by the user (or explicitly enabled per-repo via `git2.autoWatch = true`), uses Linux `inotify` via `rustix`, debounces bursts (default 500 ms), takes `.git/git2/lock` **non-blockingly** (backing off immediately whenever an interactive command holds the lock or a `pending/` transaction exists), and appends `OperationKind::Watch` (`git2:watch`) operations.

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), `rustix` (`fs`, `event`, `net`, `process` — Linux `inotify_init1`/`inotify_add_watch` + Unix domain socket IPC), `gix 0.84.0`, `statcache.rs`, `consistency.rs`.

**Spec:** [docs/roadmap.md](../../roadmap.md#L364-L372), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D050).

## Global Constraints

- Strictly opt-in: `git2` NEVER auto-spawns background daemons behind the user's back on ordinary commands unless `git2 watch` is run explicitly.
- Byte-for-byte view equivalence: an `fsmonitor`-accelerated capture MUST produce the exact same `View` `ContentId` as a full scan under every condition (file edits, deletes, renames, chmods, `.gitignore` edits, symlink replacements, queue overflows).
- Non-interference: `git2 watch` MUST NEVER deadlock or fail an interactive `git2` command; it uses non-blocking advisory lock acquisition (`try_lock`) and skips capture while `.git/git2/pending/` is non-empty or foreign `.git/*.lock` exists.
- Owner-private IPC socket: `.git/git2/watch.sock` lives inside the owner-private `0700` sidecar directory with mode `0600` and peer-UID verification (`SO_PEERCRED`).
- Zero `unsafe` code (`unsafe_code = "forbid"`), using `rustix::fs::inotify` and `rustix::net` safe wrappers exclusively.

## Review Focus

1. **`.gitignore` or `.git/info/exclude` modification:** Changing an ignore rule can suddenly make previously-ignored untracked files eligible (or vice versa) without touching those files' mtimes. Any dirty path matching `.gitignore` or `info/exclude` MUST force a full untracked-walk fallback. Pinned in Task 2.
2. **Linux `inotify` queue overflow (`IN_Q_OVERFLOW`) or watch limit exhaustion (`ENOSPC`):** Rapid churn of thousands of files can overflow the kernel inotify buffer; the watcher must bump its token epoch and mark the token as `FullScanRequired` so the next capture never misses an edit. Pinned in Task 3.
3. **Directory rename or newly created nested directory race:** Moving or creating a directory with files inside before `inotify_add_watch` attaches can miss child events; recursive watch registration must scan existing children and emit them as dirty paths. Pinned in Task 3.
4. **Concurrent interactive `git2 commit` / `reset` / `rebase` while `git2 watch` is active:** Watcher must yield cleanly when `.git/git2/lock` is contended or `pending/` is active, never leaving partial operations or racing mid-rebase conflicts. Pinned in Task 4.
5. **Stale `.git/git2/watch.sock` after SIGKILL:** Starting a new `git2 watch` must probe the socket (connect test), unlink only a dead socket owned by the current UID, and bind cleanly. Pinned in Task 4.

---

## File Structure

- Create: `crates/git2-core/src/fsmonitor.rs` — `FsMonitorClient` (Git `fsmonitor--daemon` IPC v2 client, hook v2 adapter with trust guard, `git2 watch` socket client), dirty-path response model (`FsMonitorDelta::Paths(Vec<BString>) | FsMonitorDelta::FullScan`), and token persistence in `statcache` v2.
- Create: `crates/git2-core/src/watch.rs` — Linux `inotify` recursive directory watcher (ignoring `.git/` except `.git/info/exclude` and `.git/index` metadata triggers), debounce timer loop, Unix socket server (`.git/git2/watch.sock`) answering fsmonitor queries + status/stop control messages, and non-blocking auto-checkpoint writer (`git2:watch`).
- Modify: `Cargo.toml`, `crates/git2-core/Cargo.toml` — enable `rustix` features `net`, `event` (plus `fs` already present) as needed for safe `inotify` + `SO_PEERCRED`.
- Modify: `crates/git2-core/src/statcache.rs` — upgrade `STAT_CACHE_MAGIC` to `git2-statcache\0\x02` storing optional `(fsmonitor_source_id, last_token)` alongside existing stat entries (v1 caches cleanly ignored and rebuilt).
- Modify: `crates/git2-core/src/recovery/codec.rs` — add `OperationKind::Watch` (`"git2:watch"`).
- Modify: `crates/git2-core/src/repository.rs` & `crates/git2-core/src/status.rs` — integrate `FsMonitorDelta` into worktree capture and `status`, preserving multi-phase consistency verification and full-scan fallback.
- Modify: `crates/git2-core/src/recovery.rs` — add `RecoveryStore::try_lock()` (non-blocking `flock`), ensure `gc` / `verify` / `sidecar export` ignore transient `watch.sock` and `watch.pid`.
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/recovery.rs`, `crates/git2-cli/src/json_out.rs` — add `git2 watch [--debounce-ms <ms>] [--max-checkpoints-per-min <n>] [--no-checkpoint] [--status | --stop] [--json]`.
- Test: `crates/git2-core/tests/integration/fsmonitor_watch.rs`, `crates/git2-cli/tests/integration/watch_cli.rs` (wired into `main.rs`).

---

### Task 1: `statcache` v2 Token Storage & `FsMonitorClient` Protocol Layer

**Files:**
- Create: `crates/git2-core/src/fsmonitor.rs`
- Modify: `crates/git2-core/src/statcache.rs`
- Modify: `crates/git2-core/src/lib.rs`
- Test: `crates/git2-core/tests/integration/fsmonitor_watch.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Produces:
  - `pub enum FsMonitorDelta { Paths { token: BString, dirty: Vec<BString> }, FullScan { token: Option<BString> } }`
  - `pub fn query_fsmonitor(repo: &LocalRepository, prev_token: Option<&[u8]>) -> Result<FsMonitorDelta>`
  - `StatCache::fsmonitor_token(&self) -> Option<&[u8]>`, `StatCache::set_fsmonitor_token(&mut self, token: Option<BString>)`

- [ ] **Step 1: Write failing unit tests for `statcache` v2 round-trip, v1 rebuild, and fsmonitor response parsing**
Test cases:
- `statcache_v2_preserves_fsmonitor_token_and_rebuilds_from_v1`
- `fsmonitor_trivial_slash_response_returns_full_scan` (Git protocol: `"/"` entry means full scan required)
- `fsmonitor_v2_hook_nul_delimited_token_and_paths_parsed_byte_safely` (including non-UTF-8 paths and spaces)
- `fsmonitor_hook_in_repo_config_respects_trust_policy` (refused/ignored unless trusted, falling back to full scan rather than running untrusted code)

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/fsmonitor.rs` and `statcache.rs` v2**
Support three backends in priority order:
1. Active `.git/git2/watch.sock` (peer-UID verified Unix stream socket speaking length-prefixed query/delta),
2. Git `core.fsmonitor = true` (`<git_dir>/fsmonitor--daemon/ipc` pkt-line v2 client),
3. Trusted `core.fsmonitor = <hook>` (protocol v2: `hook 2 <token>`, reading `<new_token>\0<path>\0...`).
On any error or timeout (2 s), return `Ok(FsMonitorDelta::FullScan { token: None })` — never break a command because an accelerator is unavailable.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/fsmonitor.rs crates/git2-core/src/statcache.rs crates/git2-core/src/lib.rs crates/git2-core/tests/integration/
git commit -m "feat(m29): add statcache v2 tokens and fsmonitor client protocol layer"
```

---

### Task 2: `fsmonitor`-Accelerated Capture & `status` with Full-Scan Equivalence

**Files:**
- Modify: `crates/git2-core/src/repository.rs`
- Modify: `crates/git2-core/src/status.rs`
- Test: `crates/git2-core/tests/integration/fsmonitor_watch.rs`

**Interfaces:**
- Consumes: `fsmonitor::query_fsmonitor`, `StatCache`
- Produces:
  - Accelerated capture path inside `LocalRepository::capture_view_inner` when `FsMonitorDelta::Paths` is returned and no `.gitignore` / `.git/info/exclude` / directory-tree-invalidation path appears in `dirty`
  - Config opt-out `git2.fsmonitor = false`

- [ ] **Step 1: Write failing differential tests proving byte-for-byte view equivalence between accelerated and full scans**
Test cases:
- `fsmonitor_accelerated_capture_matches_full_scan_view_id_after_edits_deletes_chmod_symlinks`
- `fsmonitor_dirty_gitignore_forces_full_scan_and_detects_newly_unignored_files`
- `fsmonitor_skipped_reads_verified_via_capture_read_count` (1,000 untouched files + 1 edited file -> `capture_read_count()` == 1!)
- `fsmonitor_accelerated_status_matches_git_status_porcelain_z`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::`
Expected: FAIL.

- [ ] **Step 3: Wire `FsMonitorDelta` into `repository.rs` capture and `status.rs`**
Rules for safe reuse:
- Always re-verify index/HEAD/refs/shallow fingerprints (`consistency.rs`).
- If any dirty path ends with `.gitignore`, `.git/info/exclude`, `.gitattributes`, or resolves to a symlinked/deleted directory, drop to full scan.
- For untouched paths in `StatCache`, reuse `(FileStat, ContentId)` only when `stat_entry.mtime_sec < cache.written_at_sec` and `store.has_content(id)?`; re-stat and re-hash all dirty + racy-clean paths.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration fsmonitor_watch:: && cargo test -p git2-core --test integration scan_concurrency::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/repository.rs crates/git2-core/src/status.rs crates/git2-core/tests/integration/fsmonitor_watch.rs
git commit -m "feat(m29): accelerate worktree capture and status with verified fsmonitor hints"
```

---

### Task 3: Linux `inotify` Recursive Watcher Engine (`watch.rs`) & Overflow Recovery

**Files:**
- Modify: `Cargo.toml`, `crates/git2-core/Cargo.toml`
- Create: `crates/git2-core/src/watch.rs`
- Modify: `crates/git2-core/src/lib.rs`, `crates/git2-core/src/recovery.rs`, `crates/git2-core/src/recovery/codec.rs`
- Test: `crates/git2-core/tests/integration/fsmonitor_watch.rs`

**Interfaces:**
- Produces:
  - `OperationKind::Watch` (serialized as `b"git2:watch"`)
  - `RecoveryStore::try_lock(&self) -> Result<Option<RecoveryLock>>`
  - `watch::InotifyTree` tracking `wd -> rel_path`, watching `MODIFY | ATTRIB | CLOSE_WRITE | MOVED_FROM | MOVED_TO | CREATE | DELETE | DELETE_SELF | MOVE_SELF`, skipping `.git/` internals, handling newly created subdirectories recursively, and marking `overflow_epoch` on `IN_Q_OVERFLOW` or `ENOSPC`

- [ ] **Step 1: Write failing tests for `InotifyTree` event capture, subdir creation, rename, and overflow handling**
Test cases:
- `inotify_detects_create_modify_rename_delete_chmod_and_nested_subdir`
- `inotify_overflow_or_rapid_1000_file_churn_triggers_full_scan_token_and_exact_view_match`
- `inotify_ignores_git_sidecar_writes_to_prevent_self_trigger_loops`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::inotify`
Expected: FAIL.

- [ ] **Step 3: Implement `InotifyTree` and `try_lock` + `OperationKind::Watch`**
Use `rustix::fs::inotify::{init, add_watch, rm_watch, Reader}` with `InitFlags::NONBLOCK | InitFlags::CLOEXEC`. Maintain a bounded ring of `(seq: u64, path: BString)` (cap 64,000 events); if a queried token is older than the ring tail or `overflow_epoch` advanced, reply `FullScan`.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::inotify`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add Cargo.toml Cargo.lock crates/git2-core/Cargo.toml crates/git2-core/src/watch.rs crates/git2-core/src/lib.rs crates/git2-core/src/recovery.rs crates/git2-core/src/recovery/codec.rs crates/git2-core/tests/integration/fsmonitor_watch.rs
git commit -m "feat(m29): implement safe Linux inotify tree tracker and OperationKind::Watch"
```

---

### Task 4: Debounced Auto-Checkpoint Loop, Socket Server & Concurrency Stress Proof

**Files:**
- Modify: `crates/git2-core/src/watch.rs`, `crates/git2-core/src/gc.rs`, `crates/git2-core/src/verify.rs`, `crates/git2-core/src/sidecar.rs`
- Test: `crates/git2-core/tests/integration/fsmonitor_watch.rs`

**Interfaces:**
- Consumes: `InotifyTree`, `RecoveryStore::try_lock`, `LocalRepository::checkpoint_with_kind`
- Produces:
  - `pub struct WatchOptions { pub debounce_ms: u64, pub max_checkpoints_per_min: u32, pub auto_checkpoint: bool }`
  - `pub fn run_watch(repo: &LocalRepository, options: &WatchOptions, stop_signal: Arc<AtomicBool>) -> Result<WatchSummary>`
  - `pub fn watch_status(git_dir: &Path) -> Result<WatchStatus>`
  - `pub fn watch_stop(git_dir: &Path) -> Result<bool>`

- [ ] **Step 1: Write failing concurrency and lifecycle tests for `git2 watch`**
Test cases:
- `watch_debounces_burst_edits_into_single_git2_watch_operation`
- `watch_skips_when_pending_transaction_or_lock_held_and_never_deadlocks` (run 50 concurrent interactive `git2 add` + `git2 commit` + `git2 undo` calls in parallel with a running watcher; assert 0 lock errors, 0 corruptions, `git2 verify` + `git fsck --full --strict` pass!)
- `watch_recovers_stale_socket_from_killed_watcher`
- `watch_socket_ignored_by_verify_gc_and_sidecar_export`
- `watch_rate_limit_caps_checkpoints_per_minute`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::watch_`
Expected: FAIL.

- [ ] **Step 3: Implement `run_watch`, `.git/git2/watch.sock` server (`SO_PEERCRED` check), and sidecar exclusions**
Use `rustix::event::poll` multiplexing the inotify fd, Unix listener fd, and debounce deadline in one single-threaded event loop (zero thread complexity, deterministic shutdown). When the debounce window expires and `auto_checkpoint` is enabled, call `try_lock()`; if `None` or `pending/` non-empty or foreign Git lock present, re-arm debounce backoff (250 ms) without logging an error.

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration fsmonitor_watch::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/watch.rs crates/git2-core/src/gc.rs crates/git2-core/src/verify.rs crates/git2-core/src/sidecar.rs crates/git2-core/tests/integration/fsmonitor_watch.rs
git commit -m "feat(m29): add debounced lock-respecting watch daemon and fsmonitor socket server"
```

---

### Task 5: CLI `git2 watch`, `--json` Schema & Documentation Lockstep

**Files:**
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/recovery.rs`, `crates/git2-cli/src/json_out.rs`
- Test: `crates/git2-cli/tests/integration/watch_cli.rs`, `crates/git2-cli/tests/integration/main.rs`
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/recovery-format.md`, `docs/decisions.md` (add D050), `docs/roadmap.md`, `docs/runbook.md`, `CHANGELOG.md`

- [ ] **Step 1: Write failing CLI tests for `git2 watch`, `--status`, `--stop`, `--json`, `oplog --kind watch`, and `PATH=""`**

- [ ] **Step 2: Run CLI tests to verify failure**
Run: `cargo test -p git2-cli --test integration watch_cli::`
Expected: FAIL.

- [ ] **Step 3: Implement `git2 watch` CLI command, SIGINT/SIGTERM graceful shutdown, JSON output, and docs + ADR D050**

- [ ] **Step 4: Run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.`

- [ ] **Step 5: Commit**
```bash
git add crates/git2-cli/ docs/ README.md CHANGELOG.md
git commit -m "feat(m29): add git2 watch CLI, docs, and ADR D050"
```
