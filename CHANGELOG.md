# Changelog

All notable project changes are recorded here. The project has not made a supported release; entries are grouped under Unreleased.

## Unreleased

### Added

- Milestone 27 (`v0.7`): shallow clone support (`View` v5 `git2-view\0\x05`, graft-bounded retention, shared `shallow`/`shallow.lock`, `Action::WriteShallow` tag 14, `ShallowRetention.tla`) and `git2.runFilters` trust-policy external `clean`/`smudge`/`process` filter execution including Git LFS `pkt-line` v2 (`--run-filters` / `--no-filters`, `fuzz_shallow_and_filter_pktline`), while keeping `restore --view`/`undo`/`redo` raw-byte offline.
- Two-crate `git2-core` and `git2-cli` workspace.
- Byte-safe SHA-1 object identifiers and canonical object hashing.
- Loose-object verified reads and atomic writes.
- Packed-object reads through `gix`.
- Byte-safe commit and tree parsing/serialization.
- Private SHA-256 recovery CAS, views, operations, and advisory lock.
- Supported-repository validation and adoption baseline capture.
- External Git change import and immutable operation log.
- Two-column status with NUL-delimited byte-safe mode.
- Differential object/status tests and recovery refusal tests.
- Descriptor-relative capture of worktree bytes and executable mode, without running configured content filters during adoption.
- Format 3 recovery storage with zlib-compressed CAS payloads, persisted capture limits, owner-private access, and bounded record encoding and reads.
- `git2 checkpoint`, and private retention of Git objects needed by new captured views.
- Internal 4-phase pending-transaction journal (`Prepared`, `Applying`, `Finalizing`, `Committed`), 11 checked primitive worktree/metadata actions, staged-inode Git lock attribution, idempotent startup reconciliation/rollback, and real child process-kill crash tests.
- `git2 restore --view <id> [--dry-run]`, `git2 recover [--status | --rollback]`, pending-aware full-64-hex `git2 oplog`, dual current/target ignore-profile planning, pruned Git object rehydration, file/directory and ref D/F swap support, and core/CLI restore crash-recovery test suites.
- Native `git2 reset [--soft | --mixed | --hard]` (resolving `HEAD`, local branches, full 40-hex commit IDs, and bounded `~N` up to 10,000 steps) and `git2 undo [--dry-run]` / redo with semantic index comparison across stat-cache refreshes, plus full core and CLI crash-recovery tests.
- Native `git2 add [--all] [--] [<path>...]` literal CWD-relative staging (new/modified/deleted files, recursive directories, binary/executable/symlink fidelity, built-in `gix` text/EOL conversion, active external-filter and ignored-path refusal, transactional index lockfile updates, and differential + CLI crash tests).
- Native `git2 commit -m <message>` (canonical bottom-up tree builder with Git directory-`/` sorting, Git identity/date resolution, active hook/`commit.gpgSign`/encoding/empty/ITA/lock refusals, root & single-parent transactional commits reversible via `git2 undo`, empty-tree physical object persistence, and process-kill crash suites) and bounded `git2 log [-n|--max-count <n>]`.
- Expanded Milestone 3 status parity coverage (executable bits, symlink & type transitions, non-UTF-8/tab/newline `-z` paths, nested/global excludes, unborn and detached `HEAD`, tracked-before-untracked porcelain ordering), `git push --mirror` privacy test, and `PATH=""` zero-runtime-`git` smoke test.
- Reproducible `scripts/demo.sh`, `scripts/package-release.sh` (tarball + `.sha256`), [operations & recovery runbook](docs/runbook.md), verified v0.1 license/benchmark baseline in [development guide](docs/development.md), and expanded CI workflow (`.github/workflows/ci.yml`).
- Delegated network and remote commands (`clone` with auto-adoption, `remote`, undoable `fetch`, `--ff-only` default + conflict-recoverable `--merge`/`--rebase` `pull`, and non-undoable `push`) built on `.git/git2/pending/delegated`, conflict-safe `git2 recover --rollback`, `REUC` index stripping on manual conflict recovery, `-c protocol.ext.allow=never` / `refs/git2/*` / `-`-flag guards, URL credential redaction, and core + CLI integration/crash tests.
- Milestone 11 (`branch`, `switch`, `tag`): annotated `Tag` object codec (`parse`/`serialize`) in `git2-core::object`, shared ref/peeling/ancestry plumbing (`refs.rs`, upgrading `reset` to peel tags), transactional `git2 branch [-v | <name> | -d/-D | -m]`, `git2 switch [-c|-C|--detach]` (2-tree checkout with dirty-worktree overwrite protection, D/F swaps, `.gitignore`/EOL support), `git2 tag [-l | <name> | -a -m | -d]`, full `git2 undo`/redo + crash recovery + offline `PATH=""` tests.
- Consolidated architecture, CLI, compatibility, recovery-format, multi-release (`v0.1`–`v1.0`) roadmap, development/testing, contribution, and security documentation.
- Milestone 12: read-only `git2 diff [--staged|--cached] [--stat] [<commit> [<commit>]] [--] [<path>...]` and `git2 show [<object>]`, unique abbreviated Git object IDs (≥4 hex, loose and packed) in the shared revision resolver, path-scoped `git2 restore [--staged] [--worktree] [-s <rev>] [--dry-run] -- <paths>`, and `git2 commit --amend [-m <message> | --no-edit]`.
- Milestone 13: `git2 clean [-n|--dry-run] [-f] [-d] [--] [<path>...]` with preview-by-default, captured removals, and `git2 undo` recovery.
- Milestone 14: `git2 redo [--dry-run]`, 8–64 hex recovery ID prefixes for `restore --view`, `git2 oplog [-n] [--oneline] [--kind] [--since]` with before/after change summaries, actionable undo/redo divergence refusals with explicit `git2 restore --view` hints, `git2 status -M/--find-renames[=<n>]` staged-rename detection, and full Git C-style path quoting in non-`-z` status.
- Milestone 15: `git2 storage [--porcelain]` and `git2 gc [--dry-run] [--keep-last N | --keep-days D] [--porcelain]`, plus the additive `.git/git2/horizon` record with horizon-aware `oplog`, `undo`, and `redo`.
- Milestone 16: streaming CAS capture/restore/rehydration with bounded memory (512 MiB test stays under 128 MiB RSS); dev profile optimizes `sha2`, `sha1`, `miniz_oxide`, `adler2`, and `crc32fast`.
- Milestone 17: delegated `git2 merge`, `rebase`, `cherry-pick`, and `revert` with `--continue`/`--abort` over `pending/delegated`; conflict stops exit 1 with raw conflict paths and next steps.
- Milestone 19: Git reflog writes under `core.logAllRefUpdates` (pending-plan tags 12 `AppendReflog` and 13 `RemoveReflog`), GPG/SSH signing (`commit -S/--gpg-sign/--no-gpg-sign`, `tag -s/-u`, `gpg.format`), and opt-in client hooks (`git2.runHooks`, `--run-hooks`, `--no-verify`) with `git2:pre-hook`/`git2:hooks` snapshots.
- Milestone 13 completion: `git2 stash [push [-u] [-m <msg>]] | list | show [-p] | apply | pop | drop [<stash>]` with Git-byte-identical stash commits, three-way apply, Git-compatible drop rewrites, and a verbatim `.git/logs/refs/stash` view ref entry whose new OIDs are retention roots; submodules, sparse checkouts, and linked worktrees are covered. All stash mutations are undoable.
- Milestone 16 completion: owner-private `.git/git2/statcache` incremental scanning with whole-second racy-clean protection, CAS-digest verification, corrupt-cache rebuild, and `git2.statCache` opt-out; multi-phase HEAD/ref/index/file fingerprints, three bounded retries, foreign-lock refusals, and live-view re-verification before `Applying`.
- Milestone 18: linked worktrees and `.git` files with per-worktree sidecars at `<git_dir>/git2/`, common-vs-per-worktree ref routing, and a checked-out-elsewhere refusal; submodule gitlinks and sparse checkouts with a regular index (opaque pinned pointers, skip-worktree flags preserved; sparse index and partial clones still refused); SHA-256 object-format repositories with 64-hex IDs, v3 views and v2 pending/plan/delegated records carrying 32-byte object IDs, and an explicit mixed-hash refusal.
- Reproducible `scripts/benchmark.sh` baseline benchmark (`adopt`, warm `status`/`checkpoint`, sidecar footprint) and parallel RustSec `audit` job (`rustsec/audit-check@v2`) in `.github/workflows/ci.yml`.
- Expanded multi-release roadmap (`docs/roadmap.md`, Milestones 20–37, `v0.5`–`v1.1+`) covering surgical view recovery, `--json` automation, early TLA+/fuzzing, daily-driver `alias git=git2` ergonomics, modern repo formats, zero-`git` local replacement, stacked workflows, and `Verus`/`Kani` verified safety kernels.
- Milestone 20 (surgical view recovery, inspection, verification, and sidecar archiving):
  - `git2 restore --view <id|prefix> [--dry-run] -- <path>...` (`restore_view_path.rs`) for non-destructive worktree recovery of captured tracked, uncommitted, and non-ignored untracked files from any pre-horizon view without disturbing unrelated edits, newer directory siblings, `.git/index`, `HEAD`, or refs, with full `undo`/`redo` and failpoint crash recovery.
  - Read-only `git2 show --view <id|prefix> [<path>]` and `git2 diff --view <id|prefix> [<id|prefix>] [--stat] [--] [<path>...]` (`view_inspect.rs`) streaming verified CAS payloads without materializing temporary worktrees or acquiring `.git/git2/lock`.
  - Additive `git2-operation\0\x02` operation labels (`git2 checkpoint [-m|--message <label>]`), `git2 oplog --path <path>...` worktree/index filtering, and label rendering in default and `--oneline` `oplog` output.
  - Lock-free `git2 verify` integrity auditor (`verify.rs`) checking top-level control files, all `operations/`/`views/`/`cas/` records, `HEAD` and `horizon` reachability with cycle detection, `pending/` records, retained object closures, and dangling references.
  - Verified binary sidecar archiving via `git2 sidecar export <archive> | import <archive>` (`sidecar.rs`, `git2-sidecar-archive\0\x01`) with path allowlisting, streaming SHA-256 verification, pre-publication `verify_store`, and atomic `NOREPLACE` publishing for SHA-1, SHA-256, and linked worktrees.
- Milestone 21 (machine-readable CLI `--json`, checkpoint tags, and structured exit codes):
  - Zero-dependency canonical RFC 8259 JSON engine (`git2-core::json`) emitting `schema_version: 1` and lossless byte-safe `{"utf8": string|null, "hex": "<lowercase hex>"}` path/content objects across `status --json`, `oplog --json`, `storage --json`, `gc --json`, `recover [--status | --rollback] --json`, `verify --json`, `diff [--view] --stat --json`, `show --view ... --json`, `checkpoint --json`, `undo --json`, `redo --json`, `restore --json`, and `merge`/`rebase`/`cherry-pick`/`revert --json`.
  - Named checkpoint tags under `.git/git2/tags/<name>` (`checkpoint --tag <name> [--force]`, `--list-tags`, `--delete-tag <name>`), resolved wherever `--view <id|prefix|tag>` is accepted (`restore --view`, `show --view`, `diff --view`), pinned as GC reachability roots (`gc.rs`), verified by `verify`, and included in `sidecar export|import`.
  - Typed core refusal errors (`PendingTransaction`, `Diverged`, `HorizonReached`) mapped to structured CLI exit codes (`0` ok, `1` conflict/general error, `2` usage, `3` pending transaction, `4` diverged state, `5` corrupt store / `verify` failure, `6` GC horizon boundary) and JSON error envelopes with explicit `recovery_commands`.
- Milestone 22 (formal protocol verification, trace validation, and continuous codec fuzzing):
  - Added four TLA+ protocol specifications under `spec/tla/` (`PendingTransaction.tla`, `DelegatedHistory.tla`, `GcHorizon.tla`, `LockConcurrency.tla`) plus `PendingTransactionTrace.tla`, verified via pinned `v1.7.4` TLC (`scripts/verify-tla.sh`) and a parallel CI `tla` job.
  - Added zero-overhead, thread-scoped runtime trace capture (`git2-core::trace`) and `protocol_traces.rs` exporting live failpoint/recovery traces verified directly against `PendingTransaction!Next`.
  - Added standalone `fuzz/` crate (`9` `libfuzzer-sys` binaries with curated corpora under `fuzz/corpus/`) over `git2-core::fuzz_targets` covering `View`, `Operation`, `Policy`, `PendingRecord`, `DelegatedRecord`, `MutationPlan`, `sidecar` archive bytes, Git objects/indexes, and `git2-core::json`, paired with deterministic mutation smoke tests (`codec_fuzz_smoke.rs`) and a parallel CI `fuzz-smoke` job.
- Milestone 23 (core daily plumbing, pathspecs, revisions, and `alias git=git2`):
  - Global `-C`, `-c`, `--git-dir`, `--work-tree`, `--no-pager`, and `-p`/`--paginate` with a process-wide `git2_core::context`; command-line paths win over `GIT_DIR`/`GIT_WORK_TREE`, and context reaches local reads, delegated children, and hooks. Paging remains unimplemented.
  - Safe `[alias]` expansion from `-c`, repository, and global config using Git `split_cmdline` rules; built-ins win, loops are capped at 100, and shell aliases and leading-global-option expansions are refused.
  - Shared gix-backed revision resolver (`refs.rs`) with `@`/`HEAD`, refs, abbreviated OIDs (SHA-1/SHA-256), `^`/`~`, peel/message suffixes, `rev:path`, index/reflog/date/upstream/push selectors, and `A..B`/`A...B`/`^A`/`A^@`/`A^!` sets; branch/tag ambiguity is refused.
  - Shared `pathspec.rs` for globs and `:(top)`/`:(exclude)`/`:(literal)`/`:(glob)`/`:(icase)` across `add`, `rm`, `restore`, `clean`, `status`, `diff`, `oplog --path`, and `checkout`.
  - Native `init` (non-bare, auto-adopt, SHA-1/SHA-256, reinit preservation, Git-style output), journaled `rm` and `mv` with Git-parity safety categories, and a strict `checkout` shim that forwards unambiguous forms to `switch`/`restore` and refuses ambiguous or exotic forms.
  - `completion bash|zsh|fish|elvish|powershell` and `manpage <dir>`; the release tarball now ships completions and manpages.
- Milestone 24 (terminal ergonomics and rich inspection):
  - Editor support for `commit`, `commit --amend`, and annotated `tag`: repeatable `-m`, `-F <file>`/`-F -`, `-e`/`--edit`, `--cleanup strip|whitespace|verbatim|scissors`, Git-order editor resolution, templates, empty-message abort, and amend `--no-edit`.
  - Rich `diff`/`show`: rename/copy detection (`-M`/`-C`, `--find-copies-harder`, `--no-renames`), name-only/name-status, numstat, raw, summary/shortstat, unified context, word diff (plain/porcelain/color), minimal/histogram algorithms, binary attributes, terminal-width `--stat`, color/no-color, and dense/separate/first-parent merge diffs (`--cc`, `-m`, `--first-parent`).
  - Rich native `log`: revision sets and ranges, `--all`/`--branches`/`--tags`/`--remotes`, all-parent traversal with Git TREESAME simplification, `--first-parent`, `--graph`, decorations (`log.decorate`), `--stat`/`-p`/`--name-only`/`--name-status`, rename detection, author/committer/grep filters with `--all-match`/`-i`, date bounds, ordering/reverse, pretty formats and dates, abbreviation, color, and pathspecs.
  - Git-compatible ANSI color (`--color[=auto|always|never]`, `--no-color`, `color.*`, `log.graphColors`, `git2.oplog.color.*`) and an automatic pager (`pager.<command>`, `GIT_PAGER`, `core.pager`, `PAGER`, `less`, `-p`/`--paginate`, `--no-pager`) for `diff`, `log`, `show`, `oplog`, and opt-in `status`. Non-TTY/`-z`/`--json` output stays clean; a quit pager or closed pipe exits quietly (`0` with a pager, `141` otherwise).
  - Interactive `add -p`/`restore -p`: hunk selection (`y`/`n`/`q`/`a`/`d`), splitting, manual editor edits, patch paging, CRLF/byte-unsafe-path handling, and one journaled operation per session with undo/failpoint recovery.
  - Read-only delegated `range-diff`, including `--op <operation-id|prefix> [<ref>]` before/after view resolution.
- Milestone 25 (curated delegated tail and script plumbing):
  - Generic `delegate.rs` framework with one `DelegateCommand` description and shared start/continue/skip/abort/edit-todo lifecycle; delegated record `git2-delegated\0\x05` carries bounded pseudo-state (`ORIG_HEAD`, `FETCH_HEAD`, `BISECT_*`) and up to 16 created worktree/submodule paths recorded before Git runs.
  - Thirteen read-only/script plumbing passthroughs (`config`, `rev-parse`, `reflog`, `grep`, `blame`, `describe`, `check-ignore`, `merge-base`, `ls-files`, `ls-remote`, `shortlog`, `fsck`, `archive`) with destructive-form refusals; `config` writes are allowed and explicitly outside recovery/undo.
  - Delegated `apply` (read-only inspect forms and journaled mutating forms), read-only `format-patch`, and conflict-recoverable `am` (`--continue`/`--skip`/`--abort`/`--show-current-patch`, with `--quit`/`-i` refused).
  - `worktree add/list/remove/move/prune/lock/unlock`: new worktrees auto-adopt; `remove`/`prune` export the target sidecar to `<common>/git2-archives/` before Git deletes it, with `--discard-recovery` as the opt-out; recorded created paths let crash rollback remove a worktree only when its history is provably kept elsewhere.
  - Interruption-safe delegated `bisect start`/marks/`skip`/`reset`/`replay`/`run` plus read-only `log`/`terms`/`visualize`/`view`, with `BISECT_*` pseudo-state and `refs/bisect/*` restoration.
  - Delegated `submodule status/summary/init/sync/add/update`: `add`/`update` journal the superproject, record created submodule paths, refuse `ext::` URLs and dirty targeted updates, and keep `.git/modules/` on undo/rollback (`foreach`/`deinit`/`absorbgitdirs` refused).
  - Interactive `rebase -i` with inherited sequence/editor programs, `--autosquash`, `--exec`, `--root`, `--update-refs`, `--rebase-merges`, `--onto`, `--continue`, `--abort`, `--skip`, and `--edit-todo`; conflict stops exit 1, `edit`/`break` stops exit 0, `--quit` is refused, and undo keeps the original pre-rebase view.
  - Plan records `git2-plan\0\x03`/`\0\x04` carry worktree mode hints; `.git/git2/pseudo/` stores bounded pseudo-state snapshots; crash rollback saves the live pre-rollback state as a tag-pinned `rollback-<txid>` view; explicit `--abort` preserves untracked conflict-resolution files.
- Conflict-state usability: read-only `status`, `diff`, `log`, `show`, `branch`/`tag` listing, and `oplog` work while a merge, rebase, cherry-pick, revert, or `am` is stopped, including Git's seven unmerged porcelain codes and combined `diff --cc`/`* Unmerged path` output. `git2 add`, `git2 rm`, and `git2 commit` resolve inside a git2-started `pending/delegated` record without adding an oplog operation; a commit that finishes a merge/cherry-pick/revert finalizes it exactly like `--continue`, and `rm` refuses to delete unique resolution edits. Foreign Git-started operations allow `add` and refuse `rm`/`commit` with the tool-specific next step.

### Fixed

- Gap fixes after Milestone 26 (each reviewed against Git):
  - `status`: Git's long format by default, `--porcelain=v2`, `-b`, `--ignored[=traditional|matching]`, `-u<mode>`, Git's `normal` untracked default, `status.short`/`branch`/`renames`/`showUntrackedFiles`/`relativePaths`, cwd-relative paths, and submodule content state in every format.
  - `show [<rev>] [--] <pathspec>...`; colored `branch` with `-a`/`-r`/`-v`/`-vv`/`--list` and the `+` marker for other worktrees; submodule changes in `diff`/`show` (`--submodule=short|log`, `-dirty`, `(commits not present)`).
  - Native `log -g` / `--walk-reflogs` with reflog selectors and `%g` placeholders; `log --raw`/`--numstat`/`-C`; `log --name-status` about 8x faster via subtree skipping and bounded object caches that refresh the pack list on a miss.
  - `add -p`/`restore -p` navigation (`j`/`J`/`k`/`K`/`g`/`/`) and `stash apply`/`pop --index`.
  - Linked worktrees of reftable repositories.
  - Safety: `--abort` no longer loses edits to files that were untracked before the operation; crash rollback removes only provably created worktrees/submodules (delegated record v6); `rm --cached`/`mv` below symlinked directories; deterministic concurrency, stash, and sparse-index tests.
- Milestone 26 (reftable and sparse indexes):
  - Reftable reference storage (SHA-1 and SHA-256): a bounded native reader/writer (`reftable.rs`), files-shaped capture, journal ref and reflog writes as appended tables under `tables.list.lock`, geometric auto-compaction after git2 writes, and view record v4 carrying the ref backend; restoring across `git refs migrate` and linked worktrees of reftable repositories are refused.
  - Cone-mode sparse indexes: raw capture, `sdir` validation, one shared expansion helper for every index consumer, collapse on write when `index.sparse = true`, and retention of collapsed trees so `undo` survives `git gc --prune=now`.
  - `ReftableStack.tla` and `SparseTreeRetention.tla` TLC models; `fuzz_reftable` and `fuzz_sparse_index` targets.
- Conflict-support review fixes: `diff`/`status` during a conflict match Git for submodule/directory, binary, colored, quoted, and mixed-order output, `diff --cc` is accepted, and `core.quotePath=false` is honored; a failed `--abort` or `git2 commit` no longer leaves the stopped operation half-changed; `undo` of a merge, rebase, cherry-pick, revert, or pull keeps untracked files created while resolving; `git2 branch` shows Git's rebasing/bisect labels; `git2 add` refuses private `.git/git2` paths during a stop.
- Milestone 25 review fixes: revision/pathspec/checkout/clean/restore behavior now matches Git across the covered cases; `rm`/`mv`/`init` refusal and ignore-rule transitions were corrected; delegated children run in the caller's directory so relative operands resolve correctly; abbreviated spellings of refused options (such as `--upl` for `--upload-pack`) are refused too; explicit `--abort` keeps untracked files created during conflict resolution; crash rollback saves a tag-pinned restorable view before reversing actions; parsed `git` output is read in the C locale, and racy index entries stay detectable.
- Delegated abort preserves branches checked out in other worktrees, and conflict recovery preserves the index checksum format, including repairing the older SHA-1 footer on a completed SHA-256 merge.
- Linked checkpoints capture only their own private refs. Capture preserves eligible siblings of submodules and retries when absent tracked files or the eligible untracked path set change during a scan.
- Undo, redo, path restore, and stash refuse a live view that drifted after selecting or building the restore target. Sparse switch preserves conflicting staged edits.
- Diff and show accept valid shared Git trees. Diff compares opaque submodule pins and sparse paths using the index where appropriate. Diff and add honor `core.filemode`.
- Literal diff filters paths before loading blob payloads. Bounded oplog queries stop after reading the requested number of matches.
- A daily GitHub Actions workflow builds and runs all nine instrumented codec fuzz targets. JSON parsing normalizes negative zero so it round-trips through the canonical encoder.

- Delegated rollback now normalizes an `REUC`-carrying, unmerged, split/sparse, or undecodable index back to the durable raw `before` index *before* removing Git state, so `merge`/`rebase`/`cherry-pick`/`revert --abort` after `git add` cannot get stuck; `REBASE_HEAD`, `MERGE_AUTOSTASH`, `SQUASH_MSG`, `MERGE_RR`, and rebase directories are cleaned, `rr-cache/` is preserved, and pre-command `ORIG_HEAD`/`FETCH_HEAD` bytes are restored (new pseudo-ref section in `pending/delegated` v2/v3).
- Ignored directories are never removed by restore, undo, reset, switch, or clean, including empty, populated, explicitly named, nested, and non-UTF-8-named ignored directories; `clean -fd` now matches Git and untracked parents containing ignored entries keep their ignored contents.
- Opt-in `post-commit` and `post-checkout` hooks that change the worktree or index are snapshotted as durable `git2:hooks` operations (including on non-zero hook exit), so `undo` no longer refuses with an `external-git` divergence; silent hooks append no history.
- Reflog appends are replay-aware: a fresh reset records its own line even when the previous line is byte-identical, reconciliation does not duplicate a completed line, and short torn tails are completed or truncated without the old 81-byte prefix heuristic. Stat-cache racy-clean checks now compare whole seconds so coarse timestamps cannot record stale content.
- `stash push` builds its worktree commit the way Git does: a staged add deleted from the worktree (`AD`) keeps its staged blob, a HEAD-tracked file left on disk after `git rm --cached` is stashed, and clean files are no longer rewritten under `core.autocrlf`.
- In linked worktrees, the checked-out-elsewhere guard also covers branches that live only in `packed-refs`, and `restore`, `clean`, and `add` read `info/exclude` from the common Git directory.
- `reset` and the restore planner (restore, undo, redo, stash) refuse gitlink↔file transitions before any pending record is written; `recover` aborts cleanly when the first journal action cannot be applied, and `rollback` reverses only completed actions.
- Path-scoped `restore` refuses skip-worktree paths and preserves existing index flags; `switch` and `reset` mark newly added paths outside the sparse cone as skip-worktree instead of materializing them.
- Capture retries instead of failing when a file or lock disappears mid-scan because ordinary Git renamed it.
- Isolated `signing::openpgp_signs_with_agent_when_available`'s temporary `GNUPGHOME` outside the test worktree so `gpg-agent` Unix sockets never trigger `Untrackable` worktree refusals, and gave `scan_concurrency::concurrent_ordinary_git_never_yields_a_torn_view` breathing room under full parallel test load.

### Changed

- Documentation reconciled with `main` after Milestones 24–25: CLI reference (color/pager, rich `log`, `add -p`/`restore -p`, `submodule`, `rebase -i`), architecture decisions D042–D045 plus amendments to D038–D041, roadmap M24–M25 status, design/development module and test-suite inventories, compatibility matrix, recovery-format delegated v5/pseudo/rescue records, runbook, README, and this changelog.
- Recovery store format bumped to 4; formats 1–3 are refused without migration, and linked-worktree views capture only their own private refs.
- Consolidated 53 separate integration test binaries (`crates/*/tests/*.rs`) into one integration harness binary per crate (`tests/integration/main.rs`), cutting `target/` footprint from ~18 GiB to ~2.2 GiB across full debug, release, and doc builds.
- Modularized `git2-core::recovery` (`codec.rs`, `cas.rs`, `disk.rs`), `git2-core::transaction` (`codec.rs`, `delegated.rs`), and `git2-cli` (`cli.rs`, `failpoints.rs`, `commands/{recovery,local,delegated,debug}.rs`) to separate pure codecs/types from I/O and keep CLI handlers maintainable; synced `docs/design.md` and `docs/development.md` with Milestones 15–19 and the new layout.

- Hardened worktree/Git metadata ownership checks (`core.worktree` mismatch refusal), `ObjectStore::read`/`write` symlink and verification checks, bounded object/filter reads, and D/F capture edge cases.
- Avoided redundant CAS decompressions and `fsync`s during unchanged `status`/`oplog`/`checkpoint` checks, swapped `fs2` for stdlib `File::try_lock`/`unlock`, removed unused helpers, and aligned status type-change reporting (`T`), clean `git2 add` no-ops, `git2 reset` symbolic branch refs and `--hard` EOL checkout, CLI pending guards on `status`/`checkpoint`, and repository documentation.
- Pinned the workspace to Rust 1.98.0.
- Reduced the original speculative multi-crate scaffold to one core and one CLI crate.
- Replaced placeholder commands and ignored tests with implemented vertical slices.
- Declared the tested target as Linux; supported repositories now include SHA-1 and SHA-256, linked worktrees, separate Git dirs, regular-index sparse checkouts, and opaque gitlinks.
- Refuse bare repositories, shallow, split-index, sparse-index, partial/promisor, mixed-hash, alternate-object, reftable, symlinked-`.git`, and other unsupported layouts before recording recovery data.
- Formats 1–3 sidecars are refused and left untouched; there is no automatic migration. SHA-256 stores use versioned record headers in the same format-4 sidecar.
- Native ref mutations now append Git-compatible reflog entries instead of leaving reflogs unchanged; reflogs remain append-only and outside recovery views, except that the stash reflog is captured verbatim for undo.
- Commit/amend signing and annotated-tag signing are supported instead of refused; amending drops stale signatures and adds a new one only when requested.
- Active commit hooks are opt-in (`git2.runHooks` / `--run-hooks`) instead of always refused; `--no-verify` skips them.
- `git2 status` non-`-z` output now uses full Git C-style quoting for every path field; without `-M`, rename detection is explicitly disabled even if config enables it.
- Streamed CAS writes use zlib level 1 while legacy in-memory writes use level 6; the format, `ContentId`, and dedup semantics are unchanged.

### Removed

- Private development transcripts and obsolete planning artifacts.
- Placeholder clone, pull, push, init, commit, log, and status modules.
- Speculative backend and workflow crates.
- Write mode from `git2 debug hash-object`; it now only computes the ID.

### Known limitations

- Color, pager, rich `log`, and interactive `add -p`/`restore -p` are implemented with the deviations listed in [compatibility](docs/compatibility.md): line diffs may choose equivalent-but-different hunks on large rewrites, `git2 branch` is uncolored, there is no long `status` format, and patch prompts omit `j`/`J`/`k`/`K`/`g`/`/` navigation.
- `submodule add`/`update` recover only the superproject (nested `.git/modules/...` contents are outside views); `rebase -i` delegates todo execution to installed Git, refuses `--quit`, and cannot combine `--json` with interactive editing.
- `stash` apply/pop have no `--index`, stash specs are limited to `stash@{N}`/`N`, and complex rename/tree-level stash merges are refused; sparse indexes, partial clones, and mixed-hash repositories remain unsupported; `git2 gc` prunes only explicitly with a horizon.
- `checkout` is a strict shim (no DWIM remote branch creation, force/merge/patch/orphan forms); `init` refuses bare/template/separate-git-dir/shared layouts; routing plumbing requires installed `git`, and `config` writes are outside undo. `--patience` and `--diff-algorithm=patience` remain unsupported.
- See the full deviation list in [compatibility](docs/compatibility.md).
- Still experimental and not recommended for important repositories (`publish = false`, awaiting separate authorization before any public tag/release).
