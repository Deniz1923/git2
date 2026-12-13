# Roadmap

Last reconciled with `main`: 2026-12-05.

> [!WARNING]
> `git2` is currently at `0.1.0-alpha.1` (`publish = false`, **experimental and not safe for important repositories**). **v0.1 (Milestones 0–10)** and Milestones **11–26** (`v0.2`–`v0.6`, and M26 of `v0.7`) are complete. Milestones **27–37** (`v0.7`–`v1.1+`) remain Planned or Future. The experimental warning stays in place until every **v1.0** gate passes.

## How to read this roadmap

This roadmap is an engineering plan organized by release milestone toward a **full, safety-first daily-driver Git replacement** on Linux—with `alias git=git2` ergonomics, beyond-Git stacked/history workflows, a **zero-`git` local binary**, and **formal verification (TLA+ and Verus/Kani)** of its safety-critical core—followed by cross-platform support and public distribution. A milestone is complete only when its commands, recovery invariants, differential Git checks, process-crash/refusal coverage, and documentation all meet its listed exit criteria.

- **Status labels:** **Done** (implemented and verified on Linux CI), **Planned** (designed next), **Future** (later release track).
- **Guiding rules:**
  - Ordinary Git remains the repository format and compatibility oracle.
  - Every new local mutation executes inside the pending-transaction journal (or an explicitly documented conflict-safe delegated wrapper during the transition to native Rust) so interruptions never lose the pre-operation view.
  - Never silently degrade recovery scope, and never silently prune reachable recovery history.
  - Keep safety-by-default guardrails intact even under `alias git=git2` (opt-in hooks configurable globally, dry-run/non-ignored `clean`, unambiguous `checkout` shim onto `switch`/`restore`).
  - Do not scaffold unimplemented CLI subcommands as `todo!()` placeholders.

### Recovery format evolution policy

To avoid stranding daily-driver repositories with months of local history:
- Milestones **20–22** shipped under format `3\n`. The audit fix bumps the current marker to **format `4\n`** and refuses formats 1–3, because format-3 views captured in linked worktrees could contain another worktree's private refs. Milestones **23–25** kept `.git/git2/` strictly **additive within format `4\n`**, using versioned record headers and optional top-level metadata files (following the precedent set by M15 `horizon` and M18 SHA-256 v3 views). M25 added delegated record v5 (created paths), plan v3/v4 mode hints, and the additive `pseudo/` snapshot namespace without changing the marker; the M26 follow-up replaced it with v6 (rollback provenance) and added view record v4 (reftable).
- Whenever a later storage change (such as M28 packed/delta CAS) requires incrementing the sidecar marker to format `5\n`, that milestone **must** ship an explicit, verified, non-destructive `git2 sidecar migrate` command alongside refusal-by-default for unmigrated writes—never forcing users to discard or manually archive their history.

### Explicit non-goals (current track)

To keep scope focused on recovery, daily usability, and a zero-`git` local binary, the following are deliberately out of scope through `v1.0`:
- Built-in interactive terminal TUI (stay classic Git-style CLI with human, porcelain, `-z`, and `--json` output).
- Partial/promisor clones (`--filter=blob:none`) and bare repositories.
- Blind transparent passthrough of unknown mutating `git` subcommands (preserves ADR [D012](decisions.md#d012--refusal-beats-partial-safety) refusal-before-mutation guarantees).

---

## Completed — v0.1: Local Recovery Core & Delegated Remotes (Milestones 0–10)

All **v0.1** milestones are implemented and covered by the Linux workspace test suite (`cargo test --workspace --all-targets`), `git fsck --full --strict`, privacy checks, and `scripts/demo.sh`. Public release tagging and crate publishing remain disabled (`publish = false`) pending explicit maintainer authorization.

| Milestone | Status | Delivered |
| --- | --- | --- |
| **0. Repository foundation** | Done | Two-crate workspace (`git2-core`, `git2-cli`), Rust `1.98.0`, `unsafe_code = "forbid"`, zero placeholder commands, strict CI gates |
| **1. Git object interoperability** | Done | Byte-safe SHA-1 IDs, canonical framing/hashing, verified loose reads/writes, `gix` packed reads, commits/trees, `debug hash-object` / `cat-object` |
| **2. Private sidecar & checkpoints** | Done | Format `3\n` owner-private storage (`.git/git2/`), zlib SHA-256 CAS, immutable views/operations, advisory writer lock, external import, Git object-closure retention, `git2 adopt` / `checkpoint` / `oplog` |
| **3. Status parity** | Done | Merged `HEAD` → index → worktree model matching Git two-column porcelain and NUL-delimited `-z` output across modes, symlinks, non-UTF-8/tab/newline paths, unborn/detached `HEAD` |
| **4. Mutation transaction journal** | Done | 4-phase journal (`Prepared -> Applying -> Finalizing -> Committed`), 11 checked primitive actions, staged-inode Git lock attribution, idempotent `recover` / `rollback`, child `abort()` crash matrix |
| **5. Verified restore & recovery** | Done | Read-only `git2 restore --view <id> [--dry-run]`, `git2 recover [--status \| --rollback]`, dual ignore-profile checks, pruned-object rehydration, file/dir & ref D/F swaps |
| **6. Native reset & non-destructive undo** | Done | `git2 reset [--soft \| --mixed \| --hard] [<commit>]` (`HEAD`, branches, 40-hex OIDs, `~N`) and semantic-index `git2 undo [--dry-run]` / redo |
| **7. Git-style staging** | Done | `git2 add [--all] [--] [<path>...]` literal CWD-relative staging, built-in EOL conversion, external-filter & ignored-target refusal, transactional index lock |
| **8. Commit & bounded log** | Done | Native `git2 commit -m <msg>` (canonical tree builder, Git identity/date resolution, hook/GPG/encoding/empty/ITA refusals) and bounded first-parent `git2 log [-n <n>]` (superseded by M24's rich log) |
| **9. Experimental v0.1 hardening** | Done | `git push --mirror` privacy verification, `PATH=""` offline smoke test, `scripts/demo.sh`, `scripts/package-release.sh`, [runbook](runbook.md), verification baseline |
| **10. Delegated remotes & networking** | Done | `git2 remote`, `clone` (auto-adopt + `--no-adopt`), undoable `fetch`, `pull` (`--ff-only` default + conflict-recoverable `--merge`/`--rebase`), non-undoable `push`, `.git/git2/pending/delegated`, credential redaction, `REUC` stripping on resolved `recover` |

---

## v0.2 — Everyday Local Git Workflow

Make `git2` practical as a daily local Git CLI without falling back to ordinary `git` for routine inspection, branching, path restores, or stashing—every mutation captured cleanly and reversible via `git2 undo`.

### Milestone 11 — Branches, Switching & Tags

**Status: Done**

- **Commands:**
  - `git2 branch [-v] | <name> [<start-point>] | -d/-D <name> | -m [<old>] <new>`
  - `git2 switch [-c|-C <new-branch>] [-d|--detach] [<target>]`
  - `git2 tag [-l] | <name> [<target>] | -a -m <msg> <name> [<target>] | -d <name>`
- **Delivered:**
  - Canonical annotated `Tag` object codec (`parse`/`serialize`) in `git2-core::object`, plus shared ref/revision/peeling plumbing (`git2-core::refs`, also upgrading `reset::resolve_commit` to peel tags).
  - Local branch create, safe `-d` (multi-parent merge ancestry check), force `-D`, packed-refs handling, D/F rename (`-m`), and symbolic `HEAD` update inside the 4-phase pending journal.
  - Lightweight tags, unsigned annotated tag object creation & retention, and loose/packed tag deletion inside the pending journal.
  - 2-tree `git2 switch` with dirty-worktree overwrite protection (preserving untouched staged/unstaged/untracked changes while refusing staged/unstaged/untracked/ignored/D/F collisions before mutation), `ENOTDIR` D/F swap support, EOL filter handling, `git2 undo`/redo, child-process failpoint tests, and `PATH=""` zero-`git` offline verification.

### Milestone 12 — Diff, Show, Path Restore & Commit Amend

**Status: Done**

- **Commands:**
  - `git2 diff [--staged | --cached] [--stat] [<commit> [<commit>]] [--] [<path>...]`
  - `git2 show [<object>]`
  - `git2 restore [--staged] [--worktree] [-s <source>] [--] <path>...` (alongside existing `--view <id>` whole-snapshot restore)
  - `git2 commit --amend [-m <message>] [--no-edit]`
- **Deliverables:**
  - Read-only byte-safe unified diff and object inspection (`blob`, `tree`, `commit`, `tag`) without shelling out, with unique abbreviated Git object IDs accepted in revisions.
  - Path-scoped index/worktree restore transactions that still capture complete pre-operation recovery views before modifying files or `.git/index`.
  - Safe `commit --amend` updating `HEAD`/branch atomically while preserving pre-amend commit & tree objects in private retention for `git2 undo`.
- **Exit criteria:**
  - Path-scoped `restore` and `commit --amend` pass differential Git checks and `git2 undo` / redo round trips.
  - Binary files, executables, symlinks, and non-UTF-8 paths render safely in `diff` / `show` and restore byte-for-byte.

### Milestone 13 — Stashing & Worktree Hygiene

**Status: Done**

- **Commands:**
  - `git2 stash [push [-u|--include-untracked] [-m <msg>]] | list | show [-p] [<stash>] | apply [<stash>] | pop [<stash>] | drop [<stash>]`
  - `git2 clean [-n|--dry-run] [-f] [-d] [--] [<path>...]`
- **Deliverables:**
  - Default-dry-run / explicit-`-f` `git2 clean` that snapshots present non-ignored untracked files into `.git/git2/` *before* removing them, turning accidental cleans into one-command `git2 undo` recoveries (ignored files remain untouched; `-x`/`-X` are not supported). **Delivered.**
  - Compatible stash commits (`I`, optional `U`, `W`) and `refs/stash` management inside pending transactions, with the stash reflog captured verbatim as a view ref entry and every new stash OID retained as a root. `list`/`show`, three-way `apply`, `pop`, and Git-compatible `drop` rewrite. **Delivered.**
  - Submodule gitlinks, sparse-checkout skip-worktree entries, and linked worktrees share the common stash reflog. **Delivered.**
- **Exit criteria:**
  - Cleaned non-ignored untracked files are demonstrably recovered byte-for-byte via `git2 undo`; interrupted `clean` transactions reconcile cleanly with `git2 recover`. **Met.**
  - Dropped stashes are recovered byte-for-byte via `git2 undo`; interrupted `stash` transactions reconcile cleanly with `git2 recover`. **Met** (7 push and 4 drop failpoints, plus native Git interoperability in both directions).

---

## v0.3 — Recovery Ergonomics, Storage GC & Scale

Turn the raw v0.1 format-3 recovery log into a fast, low-overhead, ergonomically inspectable store with bounded memory usage and explicit disk management.

### Milestone 14 — Recovery UX & Power Workflows

**Status: Done**

- **Commands & flags:**
  - `git2 redo` (explicit ergonomic counterpart to double-`undo`)
  - Short unambiguous recovery ID prefixes (8–64 hex, collision refusal) accepted by `restore --view <id|prefix>`; `undo`/`redo` divergence errors print a 12-hex prefix plus the full ID
  - `git2 oplog [-n <n>] [--oneline] [--kind <kind>] [--since <ts>]` with per-entry change summaries
  - `git2 status` optional `-M` / `--find-renames[=<n>]` staged-rename detection (`R` codes; no copy detection) and full C-style path quoting in non-`-z` output
  - Strict, actionable policy for non-HEAD divergence: `undo`/`redo` refuse with scope names and an exact `git2 restore --view <prefix>` hint instead of merging or partially restoring
- **Deliverables:**
  - Resolved ID-prefix lookup (`git2-core::recovery`) refusing ambiguity cleanly.
  - Clear human/script views of `oplog` transitions (changed file/ref summaries between before/after views).
- **Exit criteria:**
  - Prefix resolution, `redo`, and `oplog` filters are covered by unit and CLI tests, including prefix-collision and unknown-ID error paths.

### Milestone 15 — Explicit Storage Management & Garbage Collection

**Status: Done**

- **Commands:**
  - `git2 storage` (read-only breakdown of `.git/git2/` footprint: `cas/`, `views/`, `operations/`, retained objects, reachable vs unreachable bytes)
  - `git2 gc [--dry-run] [--keep-last <N> | --keep-days <days>]`
- **Deliverables:**
  - Reachability-verified GC traversal starting from `.git/git2/HEAD` (retaining live history + both `before` and `after` views + every referenced CAS payload and retained Git object, plus any active `pending/` roots).
  - Strict dry-run preview and refusal if `.git/git2/pending/` is non-empty or a foreign/invalid state is detected (ADR D014: never prunes silently).
- **Exit criteria:**
  - Fault-injection and corruption tests prove GC never deletes any payload reachable from retained operations or active pending transactions.
  - `git2 storage` reports accurate before/after byte savings under the advisory lock.

### Milestone 16 — Streaming Scale & Concurrency Hardening

**Status: Done**

- **Deliverables:**
  - Streaming zlib compression/decompression and incremental SHA-256 hashing for `cas/` reads and writes so capture and restore do not buffer full multi-hundred-MiB blobs in RAM. **Delivered** (streamed writes use zlib level 1; the on-disk format and `ContentId` are unchanged).
  - Stat-cached incremental worktree scanning in `.git/git2/statcache`, with whole-second racy-clean protection, CAS digest verification, corrupt-cache rebuild, and a `git2.statCache` opt-out. **Delivered.**
  - Multi-phase consistency checks comparing captured `HEAD`, refs, index, and file metadata before and after capture/plan preparation, with bounded retry (3 attempts), foreign-lock refusals, and a full live-view recheck immediately before `Applying`. **Delivered.**
- **Exit criteria:**
  - Memory usage stays bounded when capturing/restoring files near the `policy` limit (e.g., 512 MiB+). **Met** (512 MiB test, < 128 MiB RSS; Git-object retention during capture still buffers objects up to 128 MiB).
  - Stress tests running concurrent ordinary `git` commands alongside `git2` never silently capture torn or partial state. **Met** (3 s concurrency stress, warm-cache and coarse-timestamp suites, foreign-lock and failpoint matrices; sustained writers may force a safe retry refusal).

---

## v0.4 — Advanced Git Workflows & Repository Formats

Expand `git2` beyond single-worktree SHA-1 repositories and introduce native/recovery-wrapped multi-step history workflows.

### Milestone 17 — Conflict-Safe Multi-Step History Operations

**Status: Done**

- **Commands:**
  - `git2 merge` (`--ff-only`, `--no-ff`, `--abort`, `--continue`)
  - `git2 rebase` (onto target, `--continue`, `--abort`)
  - `git2 cherry-pick` / `git2 revert` (`--continue`, `--abort`)
- **Deliverables:**
  - Extend the `pending/delegated` and conflict-rollback model so mid-conflict merges, rebases, cherry-picks, and reverts can always either finish cleanly via `git2 recover` / `--continue` (stripping `REUC` cleanly) or revert atomically back to pre-operation `HEAD`, refs, index, and worktree via `git2 recover --rollback`.
- **Exit criteria:**
  - Full conflict, resolution, abort/rollback, and mid-operation crash matrices pass against ordinary Git (`git fsck --full --strict`).

### Milestone 18 — Expanded Repository Support

**Status: Done**

- **Deliverables:**
  - **Linked worktrees and `.git` files:** common-dir discovery, per-worktree sidecars at `<git_dir>/git2/`, common-vs-per-worktree ref routing, and a refusal before writing when a branch is checked out elsewhere. `git worktree remove` deletes that worktree's sidecar. **Delivered.**
  - **SHA-256 object format (`extensions.objectFormat = sha256`):** format-carrying `GitOid` (20B SHA-1 / 32B SHA-256), commit/tree parsing, loose/packed stores, 64-hex output, and versioned v3 view / v2 pending, plan, and delegated records. Mixed-hash repositories (`extensions.compatObjectFormat`) remain refused. **Delivered.**
  - **Submodules & sparse checkouts:** gitlinks are opaque pinned pointers with no retained submodule objects; sparse checkouts with a regular index work in cone and non-cone modes with skip-worktree flags preserved. Sparse indexes and partial/promisor clones remain explicitly refused. **Delivered.**
- **Exit criteria:**
  - Each newly unlocked repository capability ships with its own restore round-trip, crash-recovery, and privacy proofs—never merely relaxing a discovery refusal. **Met** (14 linked-worktree, 12 submodule/sparse, and 11 SHA-256 core tests plus CLI, failpoint, and `git fsck --full --strict` coverage).

### Milestone 19 — Hooks, Signing & Reflog Integration

**Status: Done**

- **Deliverables:**
  - Explicit opt-in policy for Git client hooks (`pre-commit`, `prepare-commit-msg`, `commit-msg`, `post-commit`, `post-checkout`) via `git2.runHooks` / `--run-hooks` (and `--no-verify` to skip), with `git2:pre-hook` / `git2:hooks` snapshots so failing/mutating hooks remain safely recoverable.
  - GPG and SSH commit/tag signing (`commit.gpgSign`, `tag.gpgSign`, `tag.forceSignAnnotated`, `gpg.format`, `-S`/`--gpg-sign`, `tag -s`/`-u`), with signing before the journal starts.
  - Git reflog writes synchronized with native `commit`, `commit --amend`, `reset`, `branch`, `switch`, `tag`, `undo`, `redo`, and `restore --view` transactions via pending-plan tags 12/13.
- **Exit criteria:**
  - Opt-in hooks and signed commits/tags match ordinary Git output and `git verify-commit` / `git verify-tag` checks; reflog lines match Git byte-for-byte under pinned identity/date. **Met.**

---

## v0.5 — Recovery Power, Automation & Early Verification Foundation

Unlock the full value of `.git/git2/` views beyond whole-repo `undo`, add structured automation output, consolidate test harnesses to keep build sizes lean, and stand up TLA+ protocol specs and codec fuzzing early so every subsequent milestone builds on a verified foundation.

### Milestone 20 — Surgical View Recovery, Inspection & Test Harness Hygiene

**Status: Done**

- **Commands & flags:**
  - `git2 restore --view <id|prefix> [--dry-run] -- <path>...` (path-scoped recovery from any saved view, including uncommitted and non-ignored untracked files, without rewinding unrelated worktree/index/ref state or removing newer unrelated files)
  - `git2 diff --view <id|prefix> [<id|prefix>] [--stat] [--] [<path>...]` (compare two recovery views, or a view against live worktree/index/refs)
  - `git2 show --view <id|prefix> [<path>]` (inspect view metadata, refs, and captured file bytes directly from `.git/git2/`)
  - `git2 checkpoint [-m|--message <label>]` (optional human/script label recorded via additive format-3 `git2-operation\0\x02` metadata)
  - `git2 oplog --path <path>...` (filter operation history to transitions touching specific paths)
  - `git2 verify` (read-only full integrity audit of `.git/git2/` CAS, views, operations, horizon, and pending state without running `gc` or creating `lock`)
  - `git2 sidecar export <archive> | import <archive>` (verified, SHA-256-checksummed binary archive/restore of a worktree's `.git/git2/` sidecar, closing the manual-archive gap around `git worktree remove`)
- **Deliverables:**
  - Path-scoped view restore inside the 4-phase pending journal (`restore_view_path.rs`, rehydrating/verifying only target CAS payloads, respecting symlink/path-escape/ignore/D-F/gitlink/skip-worktree guards, and recording an undoable operation). **Delivered.**
  - Read-only view diff/show engines (`view_inspect.rs`) reusing `git2-core::diff` over verified CAS streams without materializing a temporary worktree. **Delivered.**
  - Additive operation-label support within format `3\n` (`git2-operation\0\x02` documented in [recovery-format.md](recovery-format.md)) and verified standalone sidecar archive/check commands (`verify.rs`, `sidecar.rs`). **Delivered.**
  - **Workspace test-binary hygiene:** consolidate per-file integration test crates (`crates/*/tests/*.rs`) into one integration harness binary per crate (`tests/integration/main.rs` with submodules) so `target/debug/` stays fast and compact instead of growing linearly with every milestone. **Delivered.**
- **Exit criteria:**
  - A deleted or overwritten untracked or uncommitted file from any pre-horizon view is inspectable with `diff --view` / `show --view` and recoverable byte-for-byte via `restore --view <id> -- <path>` without disturbing other modified files. **Met.**
  - `git2 verify` detects single-bit corruption, truncation, dangling view/CAS references, and invalid horizons across fixtures; interrupted surgical restores reconcile cleanly via `git2 recover`. **Met.**
  - Consolidated integration tests run the full existing suite with zero dropped coverage and substantially smaller `target/debug/` footprint. **Met.**

### Milestone 21 — Machine-Readable CLI & Automation Workflows

**Status: Done**

- **Commands & flags:**
  - `--json` (`schema_version: 1`, canonical single-line RFC 8259 JSON) across `status`, `oplog`, `storage`, `gc`, `recover [--status | --rollback]`, `verify`, `diff [--view] --stat`, `show --view`, `checkpoint`, `undo`, `redo`, `restore`, `merge`, `rebase`, `cherry-pick`, and `revert`.
  - Named checkpoint sessions / tags (`git2 checkpoint -m <label> --tag <name> [--force]`, `--list-tags`, `--delete-tag <name>`, plus `<tag>` resolution wherever `--view <id|prefix|tag>` is accepted) stored additively under `.git/git2/tags/`, pinned by `gc`, audited by `verify`, and preserved by `sidecar export|import`.
  - Structured exit codes (`0` success, `1` conflict/general error, `2` usage error, `3` pending transaction, `4` diverged state, `5` corrupt sidecar / `verify` failure, `6` horizon boundary) and machine-readable error/conflict/divergence payloads naming diverging scopes, raw+hex paths, and runnable `recovery_commands`.
- **Deliverables:**
  - Zero-dependency canonical JSON engine and bounded parser (`git2-core::json`) using lossless `{"utf8": string|null, "hex": "<hex>"}` fields for arbitrary Unix bytes. **Delivered.**
  - Typed core refusal variants (`Error::PendingTransaction`, `Error::Diverged`, `Error::HorizonReached`) and deterministic CLI JSON error envelopes. **Delivered.**
  - Quiet subprocess capture in `--json` mode on delegated history commands so child Git diagnostics never pollute stdout JSON. **Delivered.**
- **Exit criteria:**
  - JSON schemas and structured exit codes are verified across clean, conflicted, diverged, pending, horizon-bounded, corrupted, non-UTF-8-path, and `PATH=""` offline fixtures. **Met.**

### Milestone 22 — Formal Protocol Foundation (TLA+) & Continuous Codec Fuzzing

**Status: Done**

- **Deliverables:**
  - **TLA+ specifications** (`spec/tla/`, checked by pinned `v1.7.4` TLC in CI via `scripts/verify-tla.sh`):
    - `PendingTransaction.tla`: the 4-phase pending transaction journal (`Prepared -> Applying -> Finalizing -> Committed`) and crash/recovery/rollback idempotence at every step; **Delivered.**
    - `DelegatedHistory.tla`: `pending/delegated` conflict, continue, finalization, and rollback lifecycles; **Delivered.**
    - `GcHorizon.tla`: reachability-verified `gc` and `horizon` publication invariants (proving no record reachable from `HEAD`, named tags, or active `pending/` is deleted under crashes or restarts); **Delivered.**
    - `LockConcurrency.tla`: staged-inode lock attribution and concurrent ordinary-`git` interleavings. **Delivered.**
  - **Trace validation harness:** zero-overhead thread-scoped protocol trace emission (`git2-core::trace`) and integration tests (`protocol_traces.rs`) exporting `PendingTransactionTraceData.tla` validated by `PendingTransactionTrace.tla` under TLC. **Delivered.**
  - **Continuous codec fuzzing (`cargo-fuzz` + CI smoke):** standalone `fuzz/` crate (`9` `libfuzzer-sys` binaries with curated corpora under `fuzz/corpus/`) wrapping panic-free entrypoints in `git2-core::fuzz_targets` across `View`, `Operation`, `Policy`, `PendingRecord`, `DelegatedRecord`, `MutationPlan`, `sidecar` archive bytes, canonical Git objects/indexes, and `git2-core::json`, paired with deterministic mutation smoke tests (`codec_fuzz_smoke.rs`) in CI and a scheduled instrumented run of all targets in `.github/workflows/fuzz.yml`. **Delivered.**
- **Exit criteria:**
  - TLC verifies all four protocol safety models and the exported runtime failpoint/recover trace with zero counterexamples in CI, trace validation passes across protocol failpoint suites, and all nine codecs pass deterministic smoke checks and scheduled instrumented fuzz runs. **Met.**

---

## v0.6 — Daily-Driver UX, `alias git=git2` & Pathspec/Revision Completeness

Close the everyday Git ergonomics gap—including pathspecs, full revision syntax, interactive staging, and script-critical plumbing—so a developer can alias `git=git2` and stay in `git2` all day while preserving `git2`'s safety-by-default guardrails.

### Milestone 23 — Core Daily Plumbing, Pathspecs, Revisions & `alias git=git2`

**Status: Done**

- **Commands & flags:**
  - `git2 init [-q] [-b|--initial-branch <branch>] [--object-format=sha1|sha256] [--no-adopt] [<dir>]` (native repo initialization with automatic adoption). **Delivered.**
  - `git2 rm [-r] [-f] [--cached] [-n] [-q] [--ignore-unmatch] [--] <pathspec>...` and `git2 mv [-f] [-k] [-n] [-v] [--] <src>... <dst>` (native, 4-phase journaled, undoable). **Delivered.**
  - Global Git options before subcommands: `-C <path>`, `-c <name>=<value>`, `--git-dir=<path>`, `--work-tree=<path>`, `--no-pager`, and `-p`/`--paginate` (parsed; paging itself remains M24 work). **Delivered.**
  - Git `[alias]` expansion from `-c`, repository, and global config (recursive-cycle protected, built-ins win, shell and leading-option aliases refused). **Delivered.**
  - Strict, unambiguous `git2 checkout` compatibility shim for branch/switch forms, `-`/`--detach`, and `[<tree-ish>] -- <pathspec>...`; ambiguous branch-vs-path syntax is refused with exact `switch`/`restore` hints. **Delivered**; see ADR [D037](decisions.md#d037--strict-checkout-shim-over-switchrestore), amending [D019](decisions.md#d019--dedicated-switch-instead-of-an-overloaded-checkout-command).
  - Shell completions (`bash`, `zsh`, `fish`, `elvish`, `powershell`) and generated manpages. **Delivered** (`git2 completion`, `git2 manpage`; the release tarball ships both).
- **Core parsing upgrades (shared across commands):**
  - **Git pathspecs:** glob matching and magic (`:(exclude)` / `:!`, `:(top)` / `:/`, `:(literal)`, `:(glob)`, `:(icase)`) across `add`, `rm`, `restore`, `clean`, `diff`, `status`, `oplog --path`, and `checkout`. **Delivered** (`git2-core::pathspec`).
  - **Full revision expressions:** `A..B`, `A...B`, `rev:path`, `@{u}` / `@{upstream}` / `@{push}`, `HEAD@{N}` and date selectors, `^N`, `:/<text>` and `^{/text}`, plus branch/tag ambiguity refusal. **Delivered** (`git2-core::refs`, gix-backed). At M23 `git2 log` deliberately remained a bounded first-parent log; M24 replaced it with the rich history walk below.
- **Deliverables:**
  - Native `init`, `rm`, and `mv` with differential Git parity and failpoint-tested rollback. **Delivered.**
  - Global option parsing, config `[alias]` dispatch, pathspec matching, and shared revision resolver in `git2-core` + `git2-cli`. **Delivered** (`context.rs`, `pathspec.rs`, `refs.rs`).
  - Safety-by-default preserved: hooks remain opt-in (easily enabled globally via `git2.runHooks = true` in `~/.gitconfig`), and `clean` remains dry-run by default without `-x`/`-X`. **Delivered.**
- **Exit criteria:**
  - Differential tests verify `init`, `rm`, `mv`, global `-C`/`-c`/`--git-dir`/`--work-tree`, environment overrides, `[alias]`, unambiguous `checkout`, pathspec globs/exclusions, and full revision expressions against ordinary Git, with full `undo`/`redo` and crash-recovery coverage. **Met.**
  - Honest deviations: `init` refuses `--bare`/`--template`/`--separate-git-dir`/`--shared`; `checkout` refuses Git's DWIM remote-branch creation, interactive/merge/force modes, and other exotic flags; shell and leading-option aliases are refused; native revision arguments must be UTF-8. M23 accepted `-p`/`--paginate` without paging; M24 made both effective.

### Milestone 24 — Terminal Ergonomics & Rich Inspection

**Status: Done**

- **Commands & flags:**
  - `$EDITOR` / `GIT_EDITOR` / `core.editor` support for `commit`, `commit --amend`, and `tag -a` (while keeping `-m` / `--no-edit` non-interactive). Repeatable `-m`, `-F`, `-e`, `--cleanup`, editor resolution order, templates, and empty-message abort. **Delivered** in M23–M24.
  - Terminal color: `--color[=auto|always|never]` / `--no-color` on `diff`, `log`, `show`, `status`, `oplog`, and interactive patches, honoring `color.ui`, `color.diff.*`, `color.status.*`, `color.decorate.*`, `color.interactive.*`, `log.graphColors`, and `git2.oplog.color.*`. Colored output matches `git --color=always` byte-for-byte for the supported formats. **Delivered.**
  - Automatic pager: `GIT_PAGER`, `core.pager`, `pager.<command>`, `PAGER`, `-p`/`--paginate`, `--no-pager`, and TTY detection for `diff`, `log`, `show`, and `oplog` (and `status` only when `pager.status` enables it). **Delivered.**
  - Rich `git2 log`: `--oneline`, `--graph`, `--decorate`, `--stat`, `-p`, `--all`/`--branches`/`--tags`/`--remotes`, `<rev>..<rev>`, `<rev>...<rev>`, several tips, `--author`, `--committer`, `--grep`, `--all-match`, `-i`, `--since`/`--until`, `--first-parent`, `--merges`, `--no-merges`, `--reverse`, `--topo-order`, `--date-order`, `--full-history`, `--pretty`/`--format`, `--date`, `--abbrev`, `-M`, `--name-only`, `--name-status`, and `-- <pathspec>...`. History follows every parent, applies Git's default TREESAME simplification, and matches Git's output for the supported flags. **Delivered.**
  - Rich `git2 diff` & `git2 show` (rename/copy detection `-M`/`-C`, `--word-diff` including `color`, `--name-only`/`--name-status`, `--numstat`/`--raw`/`--summary`/`--shortstat`, merge commit combined/separate diffs, `*.bin -diff` attribute support, terminal-width diffstats, and revisions/pathspec disambiguation). **Delivered**; the native line-diff engine's documented deviations are below. `git2 range-diff` (comparing two commit ranges or before/after rewrite versions from `oplog`) remains delegated to installed Git.
  - Interactive hunk staging: `git2 add -p` / `git2 restore -p` with hunk splitting, manual editing, `a`/`d` file-wide decisions, patch paging, and one transactional index/worktree write inside the 4-phase journal. **Delivered.**
- **Deliverables:**
  - Safe editor temp-file handoff (respecting `COMMIT_EDITMSG` / hook edits and aborting cleanly on empty message or non-zero editor exit before starting the journal). **Delivered.**
  - Non-TTY, `-z`, and `--json` paths bypass color and pager; a pager quitting early and a closed stdout pipe exit quietly (`0` with a pager, `141` otherwise). **Delivered.**
  - Interactive patch application tested via scripted stdin harnesses with full `undo` and failpoint coverage. **Delivered.**
- **Exit criteria:**
  - Interactive `add -p`, `restore -p`, rich `log`/`diff`/`show`, color, pager, and `range-diff` preserve clean non-TTY output, pass differential Git checks for the supported flags, and recover via `git2 undo`/`git2 recover`. **Met.**
- **Honest deviations:**
  - Line diffs may choose different but equivalent hunks than Git on large rewrites; supported `--diff-algorithm` values are `myers`, `minimal`, and `histogram`, while `--patience` and `--diff-algorithm=patience` are refused.
  - `git2 log` supports the flags listed above, not Git's full history-filtering surface (for example `--cherry-pick`, `--ancestry-path`, `--boundary`, notes, and signature display).
  - `git2 branch` output is not colored, and git2 has no Git-style long `status` format. *(Resolved 2026-12-05.)*
  - Interactive patch prompts omit Git's `j`/`J`/`k`/`K`/`g`/`/` navigation; line-by-line `y`/`n`/`q`/`a`/`d`/`s`/`e`/`p`/`P`/`?` behavior is Git-compatible. *(Navigation added 2026-12-05.)*

### Milestone 25 — Curated Delegated Tail & Script Plumbing

**Status: Done**

- **Commands:**
  - Read-only & script-critical plumbing: `git2 config`, `git2 rev-parse`, `git2 reflog` (read/show), `git2 grep`, `git2 blame`, `git2 describe`, `git2 check-ignore`, `git2 merge-base`, `git2 ls-files`, `git2 ls-remote`, `git2 shortlog`, `git2 fsck`, `git2 archive`. **Delivered** as strict passthroughs with destructive/transport refusals; `config` writes are allowed and explicitly not undoable.
  - Patch & stateful workflows: `git2 apply`, `git2 format-patch`, `git2 am`, `git2 worktree` (`add`, `list`, `remove`, `move`, `prune`, `lock`, `unlock`, with verified sidecar archiving on `remove`/`prune`), and `git2 bisect` (`start`, `good`/`bad`/`old`/`new`/`skip`, `reset`, `log`/`terms`/`visualize`/`view`, `replay`, `run`). **Delivered.**
  - `git2 submodule` (`status`, `summary`, `init`, `sync`, `add`, `update`) with superproject-recoverable `add`/`update`, and interactive `git2 rebase -i` (`--autosquash`, `-x`/`--exec`, `--root`, `--update-refs`, `--rebase-merges`, `--onto`, `--continue`, `--abort`, `--skip`, `--edit-todo`). **Delivered.**
- **Deliverables:**
  - Strict-argv delegation for read-only/script plumbing and `pending/delegated` conflict/rollback wrapping for mutating commands (extending ADRs [D021](decisions.md#d021--delegate-multi-step-history-commands-over-pendingdelegated) and [D040](decisions.md#d040--generic-delegation-framework-delegated-record-v4-pseudo-state-and-read-only-plumbing-policy)). **Delivered** (`delegate.rs`, `plumbing.rs`, `patches.rs`, `worktree.rs`, `bisect.rs`, `submodule.rs`).
  - Delegated record `v5` records created paths before Git runs, so rollback can remove a worktree or submodule worktree the command created from nothing; plan records carry `v3`/`v4` mode hints; `.git/git2/pseudo/` stores bounded `ORIG_HEAD`/`FETCH_HEAD`/`BISECT_*` snapshots. Delegated mutations run the child in the caller's directory where relative paths matter, and abbreviated spellings of refused options are refused too. **Delivered.**
  - Comprehensive differential Git and crash-recovery test suites written against the public CLI contract—explicitly designed to serve as the exact verification harness when Milestones 30–32 replace these commands with native Rust. **Delivered.**
  - Safe `git2 worktree remove`/`prune` integration that auto-archives the worktree's `.git/worktrees/<id>/git2/` sidecar rather than silently losing its history. **Delivered**; `--discard-recovery` is the explicit opt-out.
  - Crash rollback persists the live pre-rollback state as a restorable view pinned by a `rollback-<16-hex-txid>` tag before reversing actions; explicit `--abort` keeps untracked files created while resolving conflicts. **Delivered.**
- **Exit criteria:**
  - Every delegated mutating command captures `before_view`, recovers cleanly from interruption or conflicts via `git2 recover [--rollback]`, and passes `git fsck --full --strict` and privacy checks. **Met**, including `submodule add`/`update` and interactive `rebase -i`.
  - Review-fix differential coverage verifies revision/pathspec/checkout/clean/restore behavior, `rm`/`mv`/`init`, ignore-rule changes, caller-directory delegation, option-abbreviation refusal, and the new recovery records. **Met.**
- **Honest deviations:**
  - `submodule add` records only the superproject; nested `.git/modules/...` and checked-out submodule files are outside recovery views. Undo/rollback removes the created worktree only when it is provably disposable and always keeps `.git/modules/`, so re-adding needs `--force` or manual removal. `submodule init`/`sync` write `.git/config` and are not undoable. `foreach`, `deinit`, and `absorbgitdirs` are refused because they run arbitrary commands or delete/move nested history.
  - Interactive rebase delegates todo execution to installed Git. `--quit` is refused because it would orphan the pending record; `--json` cannot be combined with `-i` or `--edit-todo`.
  - `range-diff` still delegates to installed Git, and `!` shell aliases remain refused.

---

## v0.7 — Modern Formats, Sidecar Scale & Live Performance

Eliminate common real-world repository refusals in [compatibility.md](compatibility.md) (upholding ADR [D032](decisions.md#d032--amendment-to-d007-expanded-repository-support)) and make `.git/git2/` and `.git/` fast, compact, and maintainable over months of daily use.

### Milestone 26 — Reftable Backend & Sparse Indexes

**Status: Delivered (2026-12-05)**

- **Deliverables:**
  - **Reftable reference storage (`extensions.refStorage = reftable`):** capture, verify, and transactionally restore reftable ref state alongside reflog integration and additive format-4 versioned view records, matching Git's ref visibility and locking semantics. **Delivered:** git2 reads and writes the stack natively, compacts it after its own writes, and supports linked worktrees with per-worktree stacks.
  - **Sparse indexes (`index.sparse = true`, `sdir` entries):** decode, semantically validate, retain reachable tree objects for collapsed sparse directory entries, and restore sparse indexes cleanly in `status`, `add`, `commit`, `switch`, `restore`, `stash`, and `undo`. **Delivered** in cone mode; non-cone sparse indexes stay refused.
  - Extend M22's TLA+ transaction specs and `cargo-fuzz` targets to cover reftable and sparse-index codecs. **Delivered:** `ReftableStack.tla`, `SparseTreeRetention.tla`, and the `fuzz_reftable` / `fuzz_sparse_index` targets.
- **Exit criteria:**
  - Full adoption, status, staging, commit, branch/switch, undo/redo, GC, fuzzing, and child-process crash-recovery suites pass on both reftable and sparse-index repositories (SHA-1 and SHA-256), verified with `git fsck --full --strict`. **Met**, with one exception inherited from Git: right after `git add`, Git 2.56's own sparse index can fail `fsck --strict` on cache-tree trees, so sparse-index tests run `fsck` after the next commit.

### Milestone 27 — Shallow Clones & Safe External Filters / Git LFS

**Status: Delivered (2026-12-06)**

- **Deliverables:**
  - **Shallow clones (`.git/shallow`):** capture shallow boundary metadata explicitly via additive view `v5` records (`git2-view\0\x05` when non-empty), bound Git object retention cleanly at shallow grafts instead of failing on missing parent history, and restore shallow state transactionally via `Action::WriteShallow` (`shallow.lock`) and `ShallowRetention.tla`. **Delivered.**
  - **External clean/smudge filters & Git LFS:** policy-controlled `filter=` clean/smudge and long-running `pkt-line` v2 `process` drivers (including `git-lfs`) under `git2.runFilters = auto|true|false` (`--run-filters` / `--no-filters`), while keeping recovery capture, `restore --view`, `undo`, and `redo` strictly raw-byte offline (`PATH=""`). **Delivered** (`filter.rs`, `fuzz_shallow_and_filter_pktline`).
- **Exit criteria:**
  - Shallow clones and Git LFS / custom-filter test repositories pass round-trip capture, `add`/`commit`/`switch`/`reset`, `undo`/`redo`, `gc`, and crash-recovery checks without leaking recovery metadata or breaking `git fsck`. **Met.**

### Milestone 28 — Packed Sidecar Storage, Format Migration & Undo-Safe `.git/` Maintenance

**Status: Delivered**

- **Commands & features:**
  - **Packed/delta sidecar storage:** FastCDC (`16 KiB`–`256 KiB`) + `zstd` packed chunk stores (`packs/*.g2p` + `.g2i` `git2-pidx\0\x01`, `recipes/<2>/<62>` `git2-recipe\0\x01`) for payloads `>= 64 KiB` alongside loose zlib CAS, with full SHA-256 verification and bounded streaming reads.
  - **Explicit, verified format migration (`git2 sidecar migrate`):** Format `5\n` with refusal-by-default for unmigrated Format `4\n` stores (and Formats `1`–`3` untouched), crash-safe `pending/migrate` (`git2-migrate\0\x01`) preserving loose copies until `format` flips atomically, plus `SidecarMigrate.tla`, `PackedCasGc.tla`, and `fuzz_cas_pack_and_recipe` / `fuzz_git_pack_writer`.
  - **Undo-safe `.git/` repository maintenance:** native offline (`PATH=""`) `git2 repack` (`.pack` v2 + `.idx` v2 with `OFS_DELTA` for SHA-1 & SHA-256, `packed-refs` untouched) and `git2 maintenance`, plus `git2 gc --pack`.
- **Exit criteria:**
  - Multi-version large-file benchmarks demonstrate substantial sidecar compression savings with unchanged SHA-256 verification, `git2 verify`/`gc` safety, and crash-tested `sidecar migrate`. **Met.**
  - Running `git2 maintenance` / `git2 repack` preserves `git2 undo` compatibility and passes `git fsck --full --strict`. **Met.**

### Milestone 29 — `fsmonitor` Integration & Opt-In Auto-Checkpoint Watcher

**Status: Delivered**

- **Commands & features:**
  - **`fsmonitor` / `inotify` fast worktree scans:** `statcache` v2 (`git2-statcache\0\x02`), fail-closed `fsmonitor` client (`watch.sock`, Git `fsmonitor--daemon/ipc`, and trusted non-local `core.fsmonitor` v2 hooks refusing repo-local overrides), `fsmonitor`-accelerated capture touching only changed files, and conservative `status` fast path with automatic full-scan fallback on ignore/attr/submodule metadata, directory/symlink changes, or monitor overflow.
  - **Opt-in background auto-checkpoint (`git2 watch`):** foreground Linux `inotify` watcher & `0600` `SO_PEERCRED`-verified `watch.sock` server (`--debounce-ms`, `--max-checkpoints-per-min`, `--no-checkpoint`, `--status`, `--stop`, `--json`), recording undoable `OperationKind::Watch` (tag `4`, `git2:watch`) via non-blocking `try_lock_optional` and `watch.lock` handshaking with zero spurious lock contention.
- **Exit criteria:**
  - `fsmonitor`-accelerated scans match full-scan views byte-for-byte under rapid file churn, `.gitignore` fallbacks, and queue overflow resets; concurrent `git2 watch` + 50 interactive commands complete with zero lock contention and pass `git2 verify` and `git fsck --full --strict`. **Met.**

---

## v0.8 — Zero-`git` Local Binary & Beyond-Git Workflows

Eliminate the runtime dependency on an installed `git` executable for **every local command**, replacing M17 and M25's delegated wrappers with native Rust implementations behind the exact same CLI and differential test suite—and then build beyond-Git stacked/history workflows directly on the native engine with zero rewrite waste. Only network wire transport (`clone`, `fetch`, `pull`, `push`, `ls-remote`) remains delegated until evaluated in M35.

### Milestone 30 — Native Local Read-Only Plumbing & Inspection

**Status: Delivered (2026-12-07)**

- **Deliverables:**
  - Replaced all 12 local read-only plumbing commands from M25 and `range-diff` with native Rust in `git2-core` (`plumbing/{config_read,rev_parse,reflog_read,merge_base,describe,check_ignore,ls_files,grep,shortlog,blame,fsck,archive}.rs` and `range_diff.rs`) with pager integration (`grep`, `blame`, `shortlog`, `reflog`, `range-diff`) and existing M25 safety refusals preserved. **Delivered.**
  - Expanded the `PATH=""` offline smoke and differential integration suites (`plumbing_native.rs`, `plumbing_cli.rs`, `range_diff_cli.rs`, `release_readiness.rs`). **Delivered.**
- **Exit criteria:**
  - All M25 local read-only plumbing and `range-diff` differential/refusal tests pass with `PATH=""` on Linux; only `ls-remote` remains network-delegated. **Met.**

### Milestone 31 — Native Local Mutating Plumbing, Patching & Worktree/Bisect

**Status: Delivered (2026-12-09)**

- **Deliverables:**
  - **Part 1 (Delivered):** Added `Action::WritePseudoFile` (plan tag `15`) and `ChangeScope::PseudoFile` (`PendingTransaction.tla`), native lockfile-safe `config` writes (`plumbing/config_write.rs`), native patch/mbox codec (`patch_codec.rs`, `fuzz_patch_apply_and_mbox`), native offline `format-patch`, native `apply` (4-phase clean mutations + `--3way` conflict staging), native `am` (`--continue`/`--skip`/`--abort`/`--show-current-patch`), and native conflict/status readers in `delegate.rs` and `transaction/delegated.rs`. **Delivered.**
  - **Part 2 (Delivered):** Replaced delegated `worktree` (`add`/`list`/`remove`/`move`/`prune`/`lock`/`unlock` with sidecar archiving and reftable stacks), journaled `bisect` (`start`/marks/`skip`/`reset`/`replay`/`run`, spawning only the user's test command in `bisect run`), and local `submodule` plumbing (`status`/`summary`/`init`/`sync`/local-path `add`/`update` + native cleanliness checks; only remote transport URLs in `add`/`update` still delegate to `network`) with native Rust inside the pending journal. **Delivered.**
- **Exit criteria:**
  - `native_mutating_plumbing`, `patches`, `patches_cli`, `worktree_cli`, `linked_worktrees_cli`, `rollback_safety_cli`, `reftable_worktrees`, `bisect`, `bisect_cli`, `submodule`, `submodule_cli`, `submodules_sparse_cli`, `codec_fuzz_smoke`, and `release_readiness` pass with `PATH=""` parity across all M31 local commands (`config` writes, `apply`, `format-patch`, `am`, `worktree`, `bisect`, and local `submodule`). **Met.**

### Milestone 32 — Native Local History, Merge Engine & `rerere`

**Status: Complete** (ADR [D053](decisions.md#d053--native-ort-mergerebasecherry-pickrevert-sequencer-git2-view0x06-conflict-views-and-native-rerere-amending-d021-m32), amending D021)

- **Deliverables:**
  - Native Rust ORT three-way merge engine (`merge_engine.rs` over `gix::Repository::with_object_memory()`: `merge`/`diff3`/`zdiff3`, rename/modify/delete/rename-rename, D/F disambiguation, binary/symlink/mode conflicts, recursive criss-cross virtual merge bases, SHA-1 & SHA-256). **Delivered.**
  - Additive `git2-view\0\x06` multi-stage conflict views (`recovery/codec.rs`, `retention.rs`, `verify.rs`, `gc.rs`, `restore.rs`, `undo.rs`, `oplog.rs`) retaining stage 1/2/3 blobs, `MERGE_HEAD`/`CHERRY_PICK_HEAD`/`REVERT_HEAD` commits, and allowlisted conflict pseudo-files. **Delivered.**
  - Native `git2 merge`, `git2 cherry-pick`, `git2 revert`, `git2 rebase` (standard & interactive `-i`, `--onto`, `--root`, `--autosquash`, `-x`/`--exec`, `--update-refs`, `--rebase-merges`, `--edit-todo`, `--continue`, `--skip`, `--abort`), and native conflict-resolution `git2 add`/`rm`/`commit` (`sequencer.rs`, `rebase.rs`) with zero local `git` subprocess calls. **Delivered.**
  - Native `git2 rerere` (`rerere.rs` operating on standard `.git/rr-cache/` & `MERGE_RR` with Git-compatible SHA-1/SHA-256 conflict-ID hashing; `clear`, `forget`, `diff`, `remaining`, `status`, `gc`; never rewound by `undo`/`--abort`). **Delivered.**
  - Formal spec `spec/tla/NativeMergeSequencer.tla` + `.cfg` wired in `scripts/verify-tla.sh`, plus `fuzz_view_v6_conflict` and `fuzz_rebase_todo_and_merge` fuzz targets (17 total codec targets). **Delivered.**
- **Exit criteria:**
  - `merge_engine`, `history`, `history_cli`, `conflict_*`, `rebase_interactive_cli`, `rerere`, `rerere_cli`, `codec_fuzz_smoke`, and `release_readiness` pass with `PATH=""` (100% zero-`git` local binary) and `git fsck --full --strict`. **Met.**

### Milestone 33 — Beyond-Git Ergonomics: Stacked & History Workflows

**Status: Complete** (ADR [D054](decisions.md#d054--native-zero-custom-ref-absorb-restack-split-and-squash-workflows-over-the-m32-sequencer-m33))

- **Commands:**
  - `git2 absorb` (`absorb.rs`: unique hunk routing to unpushed stack commits as `fixup!` commits or atomic `--and-rebase`, `--all`, `--base`, `--force`, `--dry-run`, `--json`; never guesses on ambiguous hunks or crosses pushed boundaries without opt-in). **Delivered.**
  - `git2 restack` (`restack.rs`: replays stacked local descendant branches in topological order with immediate-parent tightening using private oplog + standard Git reflog provenance and zero custom ref namespaces; linked-worktree guard, `--continue`, `--abort`, `--dry-run`, `--json`). **Delivered.**
  - `git2 split` & `git2 squash` (`split.rs`, `squash.rs`: single-command pathspec commit splitting and commit/range/`--into <rev>` squashing with `--update-refs`, `--dry-run`, `--json`, and degenerate/dirty refusals before mutation). **Delivered.**
- **Exit criteria:**
  - `beyond_git`, `beyond_git_cli`, and `release_readiness` pass `PATH=""` execution, `git push --mirror` privacy, `git fsck --full --strict`, conflict rollback/continue tests, and single-step `git2 undo`. **Met.**

---

## v0.9 — Verified Rust Safety Kernels (`Verus` & `Kani`)

After the full native local engine settles, lock in deductive code-level proofs directly on the pure Rust safety kernels alongside end-to-end TLA+ trace validation—without trying to verify external dependencies (`gix`, zlib) or OS syscalls, and without pinning back the main Rust workspace toolchain.

### Milestone 34 — Verified `git2-kernel` (`Verus` & `Kani`) & Full TLA+ Trace Validation

**Status: Delivered**

- **Delivered:**
  - Extracted the pure, syscall-free, `gix`-free, `#![no_std]` (+ `alloc`), `#![forbid(unsafe_code)]`, zero-dependency `crates/git2-kernel` crate (honoring ADR [D005](decisions.md#d005--two-crates-until-a-real-boundary-appears) and recorded in ADR [D055](decisions.md#d055--isolated-verified-git2-kernel-subcrate-verus--kani-and-full-6-protocol-tla-trace-validation-honoring-d005-m34)), called directly by `git2-core` with zero duplicated logic:
    - `journal_fsm`: 4-phase pending-transaction state machine, crash-recovery/rollback reconciliation (`transition_phase`, `decide_recovery`, `decide_rollback`, `reconcile_journal_snapshot`), and native merge/rebase sequencer transitions (`initial_sequencer_snapshot`, `sequencer_step`);
    - `gc_graph`: GC horizon selection (`select_horizon_index`), transitive reachability, and Format 5 pack liveness classification (`compute_gc_plan`);
    - `path_guard`: repository-relative path, checkpoint tag, conflict pseudo-file, pack filename, and sidecar archive path validators (`is_unsafe_component`, `checked_split`, `validate_tag_bytes`, `validate_conflict_pseudo_path`, `is_pack_filename_bytes`, `validate_archive_entry_path_bytes`);
    - `codecs`: bounded binary framing (`add_sizes`, `checked_field`, `check_count`) and canonical binary codecs for `Policy`, `Operation` (v1/v2), `View` (v2–v6), `PendingRecord` (v1/v2), `PseudoState`, `DelegatedRecord` (v6), `MutationPlan` (tags 1–15), `ChunkRecipe`, and packed CAS headers/index bodies.
  - Deductive **Verus** proofs (`78 verified, 0 errors`, pinned Verus `0.2026.12.06.d8ac11a`) and **Kani** bounded model-checking harnesses (pinned Kani `0.68.0`) verifying the exact production functions compiled into `git2-core`, automated via `scripts/verify-kernel.sh` and dedicated `.github/workflows/verify-kernel.yml` CI jobs without pinning back main workspace Rust (`1.98.0`).
  - Full end-to-end **TLA+ runtime trace validation** across all 6 protocols (`PendingTransactionTrace`, `GcHorizonTrace`, `SidecarMigrateTrace`, `PackedCasGcTrace`, `ReftableStackTrace`, `NativeMergeSequencerTrace`) exported from real failpoint/recovery runs in `protocol_traces.rs` and checked by TLC via `scripts/verify-tla.sh`.
- **Exit criteria met:**
  - Every `git2-kernel` Verus proof, Kani harness, TLC model check (10 specs), and runtime trace validator (6 trace specs) passes cleanly, and `git2-core` delegates all covered safety checks and codecs directly to `git2-kernel` with zero duplicated logic.

---

## v1.0 — Linux Durability, Stability & Hardening Gate

Harden the complete, formally verified, zero-`git` Linux daily driver to production durability and freeze its format and CLI before expanding to other platforms.

### Milestone 35 — Durability, Fuzzing, Streaming Retention & `v1.0` Gate

**Status: Future**

- **Deliverables:**
  - **Power-loss durability testing:** automated filesystem fault-injection / crash-loop suite (e.g., `dm-flakey` / block-layer write-order testing on Linux) verifying durability across `cas/`, `views/`, `operations/`, `pending/`, and `.git/`.
  - **Long-running fuzzing & property testing:** expand M22's `cargo-fuzz` corpus and property-test suite across all codecs (including packed CAS, reftable, sparse indexes, multi-stage conflicts, and `--json` serializers) and randomized command-sequence recovery invariants.
  - **Close remaining alpha risks:** stream Git object payloads during capture retention (removing the 128 MiB in-memory object buffer caveat in [compatibility.md](compatibility.md)) and replace string-matched packed object-not-found checks with typed errors.
  - **Format & CLI stability guarantee:** freeze recovery-store schema stability rules, backward-compatibility/migration commitments, and CLI / `--json` stability guarantees.
  - **Native wire transport evaluation:** evaluate replacing or complementing delegated `git` remote transport (`clone`/`fetch`/`pull`/`push`/`ls-remote`) with native Rust protocol support (`gix-transport` / smart HTTP & SSH) for a 100% standalone binary.
  - **Graduate from experimental status on Linux:** remove the experimental/"not safe for important repositories" warning only after every `v1.0` verification gate passes with zero known open data-loss bugs.
- **Exit criteria:**
  - Power-loss fault-injection loops, long-running fuzz campaigns, 512 MiB+ streaming capture/retention memory bounds, formal verification suites (M22 & M34), and the full Linux differential + `PATH=""` suites pass with zero known data-loss bugs.

---

## v1.1+ — Cross-Platform & Public Distribution (Lower Priority)

Once the Linux daily driver is feature-complete, zero-`git` locally, formally verified, and durability-hardened, extend the settled design to additional operating systems and distribution channels.

### Milestone 36 — Native macOS & Windows Recovery

**Status: Future**

- **Deliverables:**
  - **macOS (APFS / HFS+):** case-insensitive path collision detection during capture/restore, Unicode normalization (NFD vs NFC) alignment with Git's `core.precomposeUnicode`, directory `fsync`/`F_FULLFSYNC` durability review, and native macOS GitHub Actions CI.
  - **Windows (NTFS):** platform storage/locking/path layer (replacing Unix-only file descriptors/permissions with handle-based safe opens, ACL/owner checks, case-folding collision guards, symlink privilege/fallback handling, executable bit via index mode, and native Windows GitHub Actions CI).
- **Exit criteria:**
  - Full test and crash-recovery suites pass natively on Linux, macOS, and Windows runners with documented platform-specific semantics.

### Milestone 37 — Release Engineering & Public Distribution

**Status: Future**

- **Deliverables:**
  - Automated tag-triggered release workflow producing reproducible binaries/archives (`tar.gz` / `zip`) + SHA-256 checksums across Linux, macOS, and Windows (building on [scripts/package-release.sh](../scripts/package-release.sh)).
  - Package manager distribution readiness (Homebrew tap/formula, `cargo-binstall` metadata, and crates.io publication readiness for `git2-cli` once explicitly authorized).
  - Clean user migration/upgrade guide between recovery format versions (building on M28's `git2 sidecar migrate`).
- **Exit criteria:**
  - Dry-run release tagging verifies checksums, provenance, and clean installation on every supported OS.

---

## Cross-cutting standards for every milestone

### Verification checklist

- Unit tests for binary encodings, bounds, and state transitions.
- Differential checks using ordinary Git (`git status --porcelain=v1 -z`, `git ls-files --stage -z`, `git diff --cached --raw -z`, `git cat-file`, `git rev-parse`, `git fsck --full --strict`).
- Refusal-before-mutation and corruption/truncation/trailing-byte fixtures.
- Byte-safe Unix path fixtures (non-UTF-8 bytes, spaces, tabs, newlines, leading `-`, symlinks, executables) and case-collision fixtures on macOS/Windows.
- Deterministic failpoints and child-process `abort()` crash-recovery tests for every new mutating path.
- Privacy verification proving recovery metadata never leaves `.git/git2/` or leaks over `git push --mirror`.
- `PATH=""` offline checks for every native local command (zero runtime dependency on installed `git`).
- `--json` schema snapshot tests for every command supporting structured output (M21+).
- TLA+ model/trace updates, `cargo-fuzz` targets, and `git2-kernel` Verus/Kani checks whenever protocol state machines, safety validators, or binary codecs change (M22+ / M34+).
- Integration-test harness hygiene: add new suites as modules under each crate's consolidated integration harness rather than adding standalone test binaries that bloat `target/debug/` (M20+).

### Review questions

- Can this command lose state after process interruption or power loss?
- Does it capture everything it may overwrite before touching Git or worktree state?
- Can an ordinary `git` process race it silently?
- Can any path escape the repository or follow an unsafe symlink?
- Does it preserve ignored and out-of-scope state untouched?
- Does recovery metadata remain strictly local and private?
- Is failure behavior explicit and honest when a supported limit is exceeded?

### Definition of done

1. Supported behavior, limitations, and error cases are explicit in CLI output and docs.
2. Core logic lives in `git2-core` (and `git2-kernel` for formally verified pure logic once introduced in M34) cleanly separated from `git2-cli` presentation.
3. Differential, refusal, corruption, crash-recovery, and (where applicable) `PATH=""`, `--json`, TLA+, fuzz, and Verus/Kani tests exist and pass with no ignored (`#[ignore]`) placeholders.
4. `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --all-targets`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` pass cleanly.
5. `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/recovery-format.md`, `docs/decisions.md`, `docs/development.md`, `docs/runbook.md`, and `CHANGELOG.md` match the implementation with zero broken links.
