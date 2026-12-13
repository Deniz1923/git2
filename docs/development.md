# Development guide

## Prerequisites

- Rust 1.98.0 through `rustup`;
- Git on `PATH`;
- Linux for full repository/recovery development;
- enough free disk space for `gix` and debug artifacts.

The pinned toolchain includes `rustfmt` and `clippy`:

```sh
rustup show
cargo --version
git --version
```

## Workspace

```text
.
├── Cargo.toml
├── .github/workflows/ci.yml
├── crates/
│   ├── git2-core/
│   │   ├── src/
│   │   │   ├── lib.rs
│   │   │   ├── amend.rs
│   │   │   ├── bisect.rs
│   │   │   ├── branch.rs
│   │   │   ├── checkout.rs
│   │   │   ├── clean.rs
│   │   │   ├── color.rs
│   │   │   ├── commit.rs
│   │   │   ├── consistency.rs
│   │   │   ├── context.rs
│   │   │   ├── delegate.rs
│   │   │   ├── diff.rs
│   │   │   ├── editor.rs
│   │   │   ├── fuzz_targets.rs
│   │   │   ├── gc.rs
│   │   │   ├── history.rs
│   │   │   ├── hooks.rs
│   │   │   ├── init.rs
│   │   │   ├── json.rs
│   │   │   ├── log.rs
│   │   │   ├── log_graph.rs
│   │   │   ├── mv.rs
│   │   │   ├── network.rs
│   │   │   ├── object.rs
│   │   │   ├── oplog.rs
│   │   │   ├── patch_codec.rs
│   │   │   ├── patches.rs
│   │   │   ├── patch.rs
│   │   │   ├── paths.rs
│   │   │   ├── pathspec.rs
│   │   │   ├── plumbing.rs
│   │   │   ├── plumbing/
│   │   │   │   ├── archive.rs
│   │   │   │   ├── blame.rs
│   │   │   │   ├── check_ignore.rs
│   │   │   │   ├── config_read.rs
│   │   │   │   ├── config_write.rs
│   │   │   │   ├── describe.rs
│   │   │   │   ├── fsck.rs
│   │   │   │   ├── grep.rs
│   │   │   │   ├── ls_files.rs
│   │   │   │   ├── merge_base.rs
│   │   │   │   ├── reflog_read.rs
│   │   │   │   ├── rev_parse.rs
│   │   │   │   └── shortlog.rs
│   │   │   ├── range_diff.rs
│   │   │   ├── reflog.rs
│   │   │   ├── recovery.rs
│   │   │   ├── recovery/
│   │   │   │   ├── cas.rs
│   │   │   │   ├── codec.rs
│   │   │   │   └── disk.rs
│   │   │   ├── redo.rs
│   │   │   ├── refs.rs
│   │   │   ├── remote.rs
│   │   │   ├── repository.rs
│   │   │   ├── reset.rs
│   │   │   ├── restore.rs
│   │   │   ├── restore_path.rs
│   │   │   ├── restore_view_path.rs
│   │   │   ├── retention.rs
│   │   │   ├── rm.rs
│   │   │   ├── show.rs
│   │   │   ├── sidecar.rs
│   │   │   ├── signing.rs
│   │   │   ├── stage.rs
│   │   │   ├── stash.rs
│   │   │   ├── statcache.rs
│   │   │   ├── status.rs
│   │   │   ├── store.rs
│   │   │   ├── store/packed.rs
│   │   │   ├── submodule.rs
│   │   │   ├── switch.rs
│   │   │   ├── tag.rs
│   │   │   ├── trace.rs
│   │   │   ├── transaction.rs
│   │   │   ├── transaction/
│   │   │   │   ├── codec.rs
│   │   │   │   └── delegated.rs
│   │   │   ├── undo.rs
│   │   │   ├── verify.rs
│   │   │   ├── view_inspect.rs
│   │   │   └── worktree.rs
│   │   └── tests/
│   │       ├── fixtures/
│   │       └── integration/
│   │           ├── main.rs
│   │           └── ... (52 test modules in one harness binary)
│   └── git2-cli/
│       ├── src/
│       │   ├── main.rs
│       │   ├── cli.rs
│       │   ├── color.rs
│       │   ├── failpoints.rs
│       │   ├── json_out.rs
│       │   ├── pager.rs
│       │   └── commands/
│       │       ├── mod.rs
│       │       ├── debug.rs
│       │       ├── delegated.rs
│       │       ├── docs.rs
│       │       ├── init.rs
│       │       ├── local.rs
│       │       ├── plumbing.rs
│       │       └── recovery.rs
│       └── tests/
│           └── integration/
│               ├── main.rs
│               └── ... (57 test modules in one harness binary)
├── docs/
├── fuzz/
│   ├── Cargo.toml
│   ├── corpus/
│   └── fuzz_targets/
├── scripts/
│   ├── benchmark.sh
│   ├── check.sh
│   ├── compare-git.sh
│   ├── demo.sh
│   ├── package-release.sh
│   ├── verify-kernel.sh
│   └── verify-tla.sh
└── spec/
    └── tla/
```

Module responsibilities:

- `amend`: `commit --amend` planning, author/parent/header preservation, and journaled ref update;
- `bisect`: native interruption-safe `bisect start`/marks/`skip`/`reset`/`replay`/`run` over the 4-phase pending journal (`Action::WritePseudoFile` tag 15 + `switch::plan_checkout_only`), bitset reachability midpoint selection, and native `log`/`terms`/`visualize`/`view`;
- `branch`: native `branch` listing, creation, merge-guarded/force deletion, and D/F-safe renaming over the pending journal;
- `checkout`: ref-side helpers for the strict CLI `checkout` shim (local-branch detection, remote-tracking DWIM refusal, previous-branch reflog lookup);
- `clean`: dry-run/force planning, refusals, Git-format lines, and journaled removal of non-ignored untracked files;
- `color`: Git-compatible color value parsing (attributes, ANSI/256/RGB), `ColorWhen` resolution, and palette defaults/overrides for diff, status, decorations, graph, interactive prompts, and `oplog`;
- `commit`: native `commit -m` tree/commit/ref construction over the 4-phase journal, with signing, editor/message cleanup, and hook options;
- `consistency`: foreign-lock refusal, cheap pre/post fingerprints, bounded-retry helpers, and pre-`Applying` worktree re-verification;
- `context`: process-wide global options (`-C`/`-c`/`--git-dir`/`--work-tree`/pager) shared by discovery, local commands, and delegated children;
- `delegate`: generic strict-argv delegated mutation wrapper with revision pre-checks, caller-directory support, continue/skip/abort/edit-todo lifecycles, and undo capture;
- `diff`: read-only tree/index/worktree diff engine with unified/stat/name-status/numstat/raw/word/combined formats, plus Git-style revision/path disambiguation;
- `editor`: Git-order editor resolution and message-file launch for `commit`, amend, and annotated tags;
- `fuzz_targets`: panic-free decoding entrypoints for the 15 binary, patch, pack, and JSON codecs used by `fuzz/` and `codec_fuzz_smoke`;
- `gc`: storage reporting, reachability scan, horizon selection, verified deletion planning, and crash-safe collection;
- `history`: delegated `merge` / `rebase` / `cherry-pick` / `revert`, conflict reporting, and continue/abort;
- `hooks`: opt-in hook resolution, strict-argv execution with Git's hook environment, and pre/post-hook snapshots;
- `init`: native non-bare repository creation/reinitialization and optional adoption, with create-new/fsync/rename writes;
- `json`: zero-dependency RFC 8259 canonical JSON encoder and bounded parser (`schema_version = 1`, byte-safe `{utf8, hex}` fields);
- `log`: rich history traversal (all parents, revision sets, TREESAME simplification, filters, ordering) and Git-compatible plain/pretty/decorated/patch/stat output;
- `log_graph`: ASCII commit-graph layout used by `log --graph`;
- `mv`: native journaled file/directory moves with Git-compatible messages, safety refusals, and undo;
- `network`: `clone`, `fetch`, `pull`, and `push` via strict `git` argv delegation, credential redaction, and `pending/delegated` transactions;
- `object`: byte-safe Git object model and codecs (blob, tree, commit, annotated tag) with format-aware OIDs/hashing for SHA-1 and SHA-256;
- `oplog`: read-only history queries, filters, `--since` parsing, and before/after change summaries;
- `patch_codec`: native unified/binary patch & mbox parser and emitter powering `apply`, `format-patch`, and `am`;
- `patches`: native offline (`PATH=""`) `apply` (4-phase clean writes + `--3way` conflict staging), `format-patch`, and conflict-recoverable `am` (`--continue`/`--skip`/`--abort`/`--show-current-patch`) with `--quit`/`-i` refusals;
- `patch`: shared interactive hunk selection for `add -p` and `restore -p` (splitting, manual editing, colored prompts) committed as one journaled operation;
- `paths`: descriptor-relative, no-follow worktree & metadata path operations, streaming capture primitives, and scope-aware resolution to the worktree git dir or common dir;
- `pathspec`: shared Git pathspec parsing/matching (globs, magic, `GIT_LITERAL_PATHSPECS`, per-pattern unmatched tracking, escape/`.git` refusal);
- `plumbing`: native implementations of all 12 local read-only plumbing commands + lossless atomic `.lock` `config` writes (`plumbing/`), keeping only `ls-remote` network-delegated;
- `range_diff`: native offline `range-diff` plus `--op` before/after view resolution and byte-safe ref checks;
- `reflog`: `core.logAllRefUpdates` policy, Git-compatible line/identity construction, and pending-plan action execution;
- `recovery` (`codec`, `cas`, `disk`): owner-private SHA-256 zlib CAS store, pure binary record codecs and bounds, streaming CAS I/O, ID-prefix resolution, and the horizon pointer;
- `redo`: explicit redo planner/applier over the latest undone view;
- `refs`: shared reference validation, D/F conflict checks, packed-ref deletion, tag peeling, and the gix-backed single/range revision resolver with branch/tag ambiguity refusal;
- `remote`: `remote` management (`list`, `add`, `remove`, `rename`, `get-url`, `set-url`) over strict argv delegation;
- `repository`: discovery (`.git` files, `commondir`, separate Git dirs), SHA-256/compatibility validation, refusal policy, stat-cached streaming capture, and external import;
- `restore`: verified `restore --view` planning and execution (streaming CAS verification);
- `restore_path`: path-scoped index/worktree restore planning and application;
- `restore_view_path`: surgical worktree-only path restore from any saved view over the pending journal;
- `retention`: reachable Git object closure verification and retention;
- `rm`: native journaled tracked-file removal with Git safety categories, `--cached`/dry-run support, empty-directory cleanup, and undo;
- `show`: read-only commit/tag/tree/blob inspection, rich headers, combined/separate merge diffs, and first-parent patches;
- `sidecar`: verified SHA-256-checksummed binary sidecar archiving and atomic restoration (`sidecar export` / `import`);
- `signing`: `gpg.format` signer resolution, strict-argv `gpg`/`ssh-keygen` invocation, and signature embedding;
- `stage`: native `add` literal/pathspec staging with built-in EOL conversion;
- `stash`: `stash push`/`list`/`show`/`apply`/`pop`/`drop`, Git-compatible stash commits, three-way apply, stash reflog parsing/rewrite, and journaled execution;
- `submodule`: native `submodule status`/`summary`/`init`/`sync`, cleanliness checks, and local-path `add`/`update` (with remote-URL `add`/`update` delegating transport to `network`), superproject-only recovery, created-path rollback guards, and `ext::` refusals;
- `statcache`: versioned, bounded, digest-checked rebuildable stat-cache codec and lookup/refresh logic for incremental scans;
- `status`: merged HEAD/index/worktree status model with optional rename detection, C-style quoting, format-aware submodule status, and pathspec filtering;
- `store` / `store::packed`: loose object I/O, bounded packed-object reads, and incremental loose-object rehydration;
- `switch`: native 2-tree `switch` (`-c` / `-C` / `--detach`) with dirty-worktree overwrite protection and `post-checkout`;
- `tag`: native lightweight and annotated `tag` listing, creation (optionally signed), editor messages, and deletion;
- `trace`: zero-overhead, thread-scoped runtime trace capture for exporting TLA+ protocol sequences from failpoint/recovery suites;
- `transaction` (`codec`, `delegated`): pure pending/plan/delegated binary codecs, 4-phase pending journal, crash recovery, 15 checked primitive actions including reflog appends, `WriteShallow` (tag `14`), and `WritePseudoFile` (tag `15`), delegated/conflict rollback lifecycle, v6 created paths with rollback provenance, and bounded pseudo-state snapshots;
- `undo`: semantic-index `undo` / redo over completed operations with actionable divergence refusals;
- `verify`: strictly read-only integrity audit of `.git/git2/` records, chains, horizons, pending state, and retained Git object closures;
- `view_inspect`: read-only `show --view` and `diff --view` inspection directly over `.git/git2/` CAS payloads;
- `worktree`: native `worktree add`/`list`/`lock`/`unlock`/`move`/`remove`/`prune` with auto-adoption, reftable stacks, and verified sidecar archiving;
- CLI `main`/`commands/docs`: parsing, global context/alias dispatch, output orchestration, color resolution, pager selection, completions, and manpage generation.

## Common commands

The dev/test profile selects `opt-level = 3` for the hashing/compression dependencies only (`sha2`, `sha1`, `miniz_oxide`, `adler2`, `crc32fast`). This keeps the 512 MiB streaming test practical in debug builds without optimizing the workspace crates themselves.

Fast iteration:

```sh
cargo check --workspace --all-targets
cargo test -p git2-core
cargo test -p git2-cli
```

Full gate, isolated from your own Git configuration like CI (`full` adds docs, the release build, and the demo):

```sh
scripts/check.sh full
```

Compare read-only output and speed with real Git on any repository's history:

```sh
printf '%s\n' 'log --stat -20' 'diff HEAD~5 HEAD -- docs' | scripts/compare-git.sh
```

Run the CLI:

```sh
cargo run -p git2-cli -- --help
cargo run -p git2-cli -- status -z
```

Demo, TLA+ formal checks, Verus & Kani kernel verification, deterministic codec fuzz smoke tests, and local release packaging:

```sh
bash scripts/demo.sh
TLA2TOOLS_JAR=/tmp/tla2tools.jar bash scripts/verify-tla.sh
bash scripts/verify-kernel.sh
cargo test -p git2-core --test integration codec_fuzz_smoke -- --nocapture
bash scripts/package-release.sh
```

To run continuous `libFuzzer` campaigns on nightly Rust against the standalone `fuzz/` crate (for example `fuzz_view_decode`, `fuzz_operation_decode`, `fuzz_policy_parse`, `fuzz_pending_record`, `fuzz_delegated_record`, `fuzz_mutation_plan`, `fuzz_sidecar_archive`, `fuzz_git_objects_and_index`, or `fuzz_json_codec`):

```sh
cargo +nightly fuzz run fuzz_view_decode -- -max_total_time=60
```

Generated build output can be large. `cargo clean` removes `target/`; it does not touch source or repository fixtures.

## Development workflow

1. Choose one vertical slice from the roadmap.
2. Write its supported/refused behavior and exit criteria first.
3. Add a minimal unit or differential fixture that expresses the behavior.
4. Implement core behavior without CLI presentation coupling.
5. Add the CLI only after the core result is testable.
6. Add corruption/refusal cases.
7. For mutations, add failpoints and restart tests in the same slice.
8. Run the full gate.
9. Update README, CLI reference, compatibility, roadmap, decisions, recovery format, and changelog as applicable.

Do not scaffold later commands with `todo!`. An absent command is more honest than a command that parses and panics.

## Rust conventions

- Unsafe Rust is forbidden by workspace lint.
- Clippy `all` and `pedantic` warnings are denied in the gate.
- Public core items require rustdoc, including `# Errors` for fallible APIs.
- Prefer typed IDs and enums over bare strings/integers.
- Preserve error sources where practical; add human context at the CLI boundary.
- Keep on-disk parsing bounded and reject trailing/unknown data.
- Do not expose private core APIs as stable before 1.0.

## Byte and path rules

Git names, commit data, and Unix paths are not inherently UTF-8.

- Use `BString`/`BStr` or byte slices for repository-relative paths and Git payloads.
- Use `Path`/`OsStr` only at the filesystem boundary.
- Never call `to_string_lossy` to make a correctness decision.
- Human diagnostics may use lossy/debug rendering, but machine output must preserve bytes.
- Use NUL-delimited interfaces for differential tests involving arbitrary paths.
- Validate every path before using captured data to access a worktree.

## Filesystem mutation rules

New writes must follow the project’s durability pattern:

- use explicit validated targets;
- create parent directories narrowly;
- write a create-new temporary file in the target directory;
- write all bytes and sync the file;
- rename atomically;
- sync the parent directory according to the documented platform policy;
- clean up temporary files after recoverable errors;
- verify immutable destinations if another writer created them first.

Never overwrite Git refs, index, or worktree state from a local mutating `git2` command outside the 4-phase pending-transaction runner (`transaction.rs`), and run delegated Git network mutations through `pending/delegated`.

## Git compatibility rules

- Treat Git as the oracle for supported semantics.
- After object/ref/index changes, verify with ordinary Git and `git fsck`.
- Respect lockfile and compare-and-swap behavior; do not write refs or index with plain truncating file writes.
- Do not create `refs/git2/*` or another public recovery ref namespace.
- Do not shell-interpolate Git subprocess arguments; use strict argument vectors (`-c protocol.ext.allow=never` and `--`).
- Keep local `git2` commands completely independent of an installed `git` binary at runtime.

## Recovery-format changes

The recovery format is product state, even before the Rust API is stable.

Before changing it:

1. Read `docs/recovery-format.md` in full.
2. Decide whether the change is compatible.
3. Update magic/version if incompatible.
4. Keep readers bounded.
5. Add old/new binary fixtures and corruption tests.
6. Update reachability and pending-transaction reasoning.
7. Add a changelog and decision entry.

Do not silently reinterpret existing bytes.

## Dependencies

Add a dependency only when it owns plumbing outside git2’s learning/product boundary or materially reduces safety risk.

For each dependency change:

- explain why the standard library/current dependency set is insufficient;
- disable unnecessary default features where practical;
- inspect the resulting feature graph and lockfile;
- consider license and minimum Rust version;
- keep network/protocol dependencies out of local-only milestones.

## Documentation rules

Every claim must be labeled by reality:

- implemented now;
- required/design target;
- planned/deferred.

Avoid future tense that sounds like a guarantee. Unimplemented commands belong in the [roadmap](roadmap.md). Recovery docs must make clear what is verified by tests today versus what remains planned.

Use relative links inside repository Markdown. Run a link/file check when adding or renaming docs.

## Test suite and CI

Tests exist to prove Git interoperability and recovery safety using ordinary `git` as the compatibility oracle, byte-level format checks, and child-process `std::process::abort()` crash matrices. Tests create isolated temporary repositories and require `git` on `PATH` (with `GIT_TERMINAL_PROMPT=0` for network tests; no network access or global author configuration required).

### Active integration test suites

Each crate compiles its integration tests into a single harness binary (`tests/integration/main.rs`) to avoid per-file link bloat in `target/debug/`:

- **Core (`crates/git2-core/tests/integration/`):**
  - `object_interop.rs`: differential canonical blob/loose/packed reads after `git gc --prune=now`.
  - `recovery_format.rs`: format 5 binary codecs (plus format 4 migration and legacy format 1–3 refusal), bounds, truncation, trailing bytes.
  - `adoption.rs` & `retention.rs`: sidecar creation, policy bounds, ignore/refusal rules, external-change import, reachable Git object closure retention.
  - `status_interop.rs`: differential `status` / `-z` parity across modes, symlinks, non-UTF-8/tab/newline paths, unborn/detached `HEAD`, nested/global ignores.
  - `transaction.rs`: 4-phase pending journal, staged-inode lock attribution, foreign-lock refusal, failpoints, real child `abort()`, double crashes, and rollback.
  - `restore.rs`: `--dry-run`, dual ignore profiles, pruned-object rehydration, file/dir & ref D/F swaps.
  - `reset_undo.rs`: differential `--soft` / `--mixed` / `--hard`, semantic-index `undo` / redo, divergence checks.
  - `stage.rs` & `commit_log.rs`: differential literal staging, built-in EOL conversion, canonical tree/commit construction, log parity, hook/GPG/encoding refusals.
  - `branch_switch_tag.rs`: `branch`, `switch` (2-tree checkout, dirty-worktree preservation/refusal, D/F swaps, `.gitignore`/EOL transitions), `tag` (lightweight & annotated `Tag` codec), and `git prune` + `git2 undo` recovery.
  - `network.rs`: `remote`, `clone` auto-adoption, undoable `fetch`, `pull` (`--ff-only` / `--merge` / `--rebase` + conflict rollback & `REUC` stripping), non-undoable `push`, and credential redaction.
  - `diff_show.rs`: byte-identical unified diff/`--stat`/`show` output, abbreviated OIDs (loose and packed), literal pathspecs, and read-only behavior.
  - `restore.rs` (path-restore cases): staged/worktree/source modes, CRLF/modes/non-UTF-8 paths, unmatched paths, failpoints, and `undo` of dirty bytes.
  - `commit_amend.rs`: byte-identical amend with `-m`/`--no-edit`, parent/author preservation, old-signature dropping, failpoints, and gc/undo round trips.
  - `recovery_ux.rs`: ID-prefix validation, `redo`, `oplog` filters/summaries, and actionable divergence refusals.
  - `status_renames.rs`: differential staged-rename detection across thresholds, byte-unsafe paths, and no-`-M` regression guards.
  - `storage_gc.rs`: reachability/horizon accounting, dry-run parity, pending/corruption refusals, failpoint retries, and undo refusal past the horizon.
  - `history.rs`: delegated merge/rebase/cherry-pick/revert conflicts, `--continue`/`--abort`, and byte-exact rollback.
  - `clean.rs`: Git-format dry runs, forced removal parity, nested/oversized refusals, failpoints, and undo.
  - `init.rs`, `rm.rs`, `mv.rs`: native `init` metadata/reinit/refusals, journaled `rm`/`mv` parity (safety categories, `--cached`, dry-run, byte-unsafe paths), failpoints, and undo.
  - `pathspec.rs`, `revparse.rs`: differential pathspec magic/globs/exclusions across add/restore/clean/diff/status, and the full single/range revision grammar for SHA-1 and SHA-256.
  - `editor.rs`, `diff_rich.rs`: editor resolution/templates/cleanup and byte-identical rich rename/copy/word/raw/numstat/combined merge diff/show output.
  - `log_rich.rs`: differential rich `log` output across linear/branching/criss-cross history, pathspec simplification, pretty formats, dates, filters, decorations, graph, and malformed arguments.
  - `patch_mode.rs`: scripted `add -p`/`restore -p` selection, split/edit, CRLF conversion, byte-unsafe paths, refusal-before-write, failpoint recovery, and undo.
  - `delegation.rs`, `patches.rs`, `bisect.rs`: generic `pending/delegated` lifecycles and pseudo-state rollback, native `apply`/`format-patch`/`am` patch series/conflict/quit refusals and `PATH=""` parity, and bisect session/run/replay/reset parity with failpoints.
  - `streaming.rs`: bounded CAS round trips, dedup across compression levels, torn/corrupt capture refusals, and pruned-object rehydration.
  - `reflog.rs`, `signing.rs`, `hooks.rs`: differential reflog lines/policy, SSH/OpenPGP signature parity, and opt-in hook snapshots/failures.
  - `stash.rs`: Git-byte-identical stash commits/reflogs, three-way apply, drop/pop rewrites, malformed-log and conflict refusals, undo, submodule/sparse/linked-worktree behavior, and failpoints.
  - `scan_concurrency.rs`: warm-cache reads, racy-clean/coarse-timestamp re-hashing, corrupt-cache rebuild, config opt-out, byte-unsafe paths, foreign-lock refusals, touched-path rechecks, and concurrent ordinary-Git stress.
  - `linked_worktrees.rs`: `.git`-file/common-dir discovery, per-worktree sidecars, shared-ref routing, checked-out-elsewhere refusals, separate Git dirs, and crash matrices.
  - `reftable_worktrees.rs`, `reftable_review.rs`, `sparse_index_review.rs`, `patch_stash_review.rs`: reftable linked worktrees, reftable codec review regressions, sparse-index review regressions, and patch-mode navigation / `stash --index` regressions.
  - `reftable.rs`, `sparse_index.rs`: reftable codec parity with Git (multi-block, SHA-256, compaction, corruption) and sparse-index expansion/collapse/retention.
  - `submodules_sparse.rs`: gitlink adoption/status/add/commit/diff/switch/reset/clean/undo, sparse cone/non-cone policy, retention survival, and failpoints.
  - `submodule.rs`: native local `submodule` operations and `add`/`update` refusal-before-mutation (dirty targets, `ext::` URLs), superproject recovery/undo, and kept nested module history.
  - `sha256.rs`: 32-byte OIDs, twin-repo differential parity, golden v3 view fixtures and corruption refusals, compat-format refusal, and retained-object rehydration.
  - `surgical_view.rs`: Operation v2 labels and `checkpoint -m`, `oplog --path`, `show --view`, `diff --view`, surgical `restore --view -- <path>` (including D/F, ignore-profile, failpoint recovery/rollback, and undo/redo), lock-free `verify`, and `sidecar export`/`import` (SHA-1, SHA-256, linked worktrees, and tamper refusals).
  - `machine_cli.rs`: `--json` payloads (`schema_version: 1`, `{utf8, hex}` bytes), `.git/git2/tags/<name>` persistence/GC pinning/verify/sidecar archiving, and `diff --view --stat` reports.
  - `protocol_traces.rs`: runtime protocol trace export and invariant verification across `PendingTransaction`, `DelegatedHistory`, `GcHorizon`, and `LockConcurrency`.
  - `shallow.rs`, `filters_lfs.rs`: shallow boundary retention/`Action::WriteShallow`/worktree routing and external clean/smudge/`process` v2 filter policy, timeouts, and raw-byte offline undo.
  - `packed_cas.rs`, `repack_maintenance.rs`: Format 5 `FastCDC`+`zstd` packs/recipes, crash-recoverable `sidecar migrate`, packed `gc`, bounded RSS streaming, and undo-safe native `repack`/`maintenance`.
  - `fsmonitor_watch.rs`: `statcache` v2, fail-closed `fsmonitor` (`watch.sock`, `fsmonitor--daemon`, trusted `core.fsmonitor`), full-scan fallback, and opt-in Linux `inotify` watcher + `watch.lock` handshaking.
  - `plumbing_native.rs` & `native_mutating_plumbing.rs`: differential & offline `PATH=""` checks for the 12 native local read-only plumbing commands, lockfile-safe `config` writes, `Action::WritePseudoFile` recovery, and native `worktree`/`bisect` interop.
  - `codec_fuzz_smoke.rs`: deterministic corpus, golden-record, and mutation fuzz smoke tests across all 15 codecs (including `fuzz_patch_apply_and_mbox`).
- **CLI (`crates/git2-cli/tests/integration/`):**
  - `cli.rs`, `crash_recovery.rs`, `reset_undo_cli.rs`, `stage_cli.rs`, `commit_log_cli.rs`, `branch_switch_tag_cli.rs`, `network_cli.rs`: end-to-end CLI behavior plus `GIT2_TEST_FAILPOINT` child process-kill and rollback matrices.
  - `diff_show_cli.rs`, `restore_cli.rs`, `commit_amend_cli.rs`, `clean_cli.rs`, `recovery_ux_cli.rs`, `status_renames_cli.rs`, `storage_gc_cli.rs`, `history_cli.rs`, `streaming_cli.rs`, `reflog_cli.rs`, `signing_cli.rs`, `hooks_cli.rs`: end-to-end coverage for the new commands and flags, including the 512 MiB bounded-memory test.
  - `init_cli.rs`, `rm_cli.rs`, `mv_cli.rs`, `checkout_cli.rs`, `global_options_cli.rs`, `editor_cli.rs`, `range_diff_cli.rs`, `plumbing_cli.rs`, `patches_cli.rs`, `worktree_cli.rs`, `bisect_cli.rs`, `completion_cli.rs`: native init/rm/mv, strict checkout shims/refusals, global/environment context and alias policy, editor commit/amend/tag, range-diff `--op`, plumbing refusals, patch/worktree/bisect lifecycles, and completion/manpage output.
  - `status_formats_cli.rs`, `status_review_cli.rs`, `show_branch_submodule_cli.rs`, `log_reflog_cli.rs`, `log_review_cli.rs`, `rollback_safety_cli.rs`, `reftable_review_cli.rs`: long/short/porcelain v2 status, `show` pathspecs, colored `branch`, submodule diffs, `log -g`, rollback provenance and abort safety, and reftable review regressions, all checked against Git.
  - `reftable_cli.rs`, `sparse_index_cli.rs`, `conflict_review_cli.rs`, `conflict_lifecycle_cli.rs`: reftable workflows (status, commit, branch/tag/switch, reset/stash/gc/undo, delegated merge/rebase, crash recovery, compaction) and sparse-index workflows checked against Git, plus regression tests from the conflict-support review rounds.
  - `color_pager_cli.rs`, `conflict_cli.rs`, `log_rich_cli.rs`, `patch_mode_cli.rs`, `rebase_interactive_cli.rs`, `submodule_cli.rs`: byte-identical color/pager behavior and quiet pipe exits, rich `log` CLI parity, scripted `add -p`/`restore -p`, interactive rebase editor/stops/recovery, and submodule status/add/update/undo flows.
  - `stash_cli.rs`, `scan_concurrency_cli.rs`, `linked_worktrees_cli.rs`, `submodules_sparse_cli.rs`, `sha256_cli.rs`, `surgical_view_cli.rs`, `json_cli.rs`: end-to-end stash outputs/revisions/child aborts, stable checkpoint output with cache opt-out and lock refusals, linked-worktree and separate-Git-dir workflows, gitlink/sparse refusals, SHA-256 64-hex output with failpoint recovery, Milestone 20 surgical recovery/`verify`/`sidecar` workflows, and Milestone 21 `--json`/tags/structured exit codes (`0`–`6`).
  - `shallow_filters_cli.rs`, `packed_cas_cli.rs`, `watch_cli.rs`: end-to-end shallow clone/unshallow + external filter/Git LFS CLI workflows, Format 5 `sidecar migrate`/`gc --pack`/`repack`/`maintenance` CLI flows, and `git2 watch` daemon + `fsmonitor` CLI behavior.
  - `release_readiness.rs`: `git push --mirror` privacy verification and `PATH=""` zero-runtime-`git` smoke test across all local commands (including `init`, `rm`, `mv`, `checkout`, pathspecs, `add -p`/`restore -p`, rich `log`, `diff --view`, `show --view`, `checkpoint -m`, `oplog --path`, surgical `restore --view -- <path>`, `verify`, `sidecar export`/`import`, `clean`, `stash`, `storage`, `gc`, `redo`, `oplog` filters, `status -M`, and amend).

### Testing rules

- **Git as oracle:** compare durable state (`git hash-object`, `git cat-file`, `git status --porcelain=v1 -z`, `git diff --cached --raw -z`, `git ls-files --stage -z`, `git rev-parse`, `git fsck --full --strict`).
- **Assert reopened state:** reopen repositories after mutations and verify Git integrity, index validity, worktree bytes/modes, and `git2` `HEAD`/parent/view links.
- **Keep paths byte-safe:** cover invalid UTF-8, spaces, tabs, newlines, leading `-`, symlinks, and executables via NUL-delimited interfaces (`-z`).
- **Test refusal before mutation:** verify unsupported states return errors with zero disk/sidecar writes.
- **Compare on real history too:** small fixtures missed a `log --stat` crash and a `diff -- <path>` filter bug that `scripts/compare-git.sh` found at once.
- **Write executable test scripts through `write_executable_script`:** a script written directly by the test process can fail to start with "Text file busy" when another test thread forks.
- **No ignored placeholders:** do not check in `#[ignore]`, `todo!()`, or `unimplemented!()` tests.

Environment-dependent tests:

- `signing.rs::openpgp_signs_with_agent_when_available` needs a `gpg-agent` that can start (it talks over a Unix socket). Where key generation fails, such as in a seccomp sandbox, it prints `skipping: gpg-agent unavailable` and returns, so a green run there has not exercised real OpenPGP signing. When the `CI` environment variable is set (GitHub Actions sets it), skipping is a test failure instead, so CI always proves real OpenPGP signing. SSH signing tests always run.
- `scan_concurrency.rs::concurrent_ordinary_git_never_yields_a_torn_view` races real `git add`/`git commit` against `checkpoint` for about 3 s. It is timing-dependent by design; a failure under heavy load is a real race to investigate, not noise to retry away.
- The 512 MiB streaming test in `streaming_cli.rs` writes under `CARGO_TARGET_TMPDIR` (on disk, not `/tmp`) and needs about 1.5 GiB of free space.

### CI workflow

`.github/workflows/ci.yml` runs on every push to `main` and pull request on `ubuntu-latest`:

1. Logs `rustc --version`, `cargo --version`, and `git --version`;
2. `cargo fmt --all -- --check`;
3. `cargo clippy --workspace --all-targets -- -D warnings`;
4. `cargo test --workspace --all-targets`;
5. `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`;
6. `cargo build --release --workspace`;
7. `GIT2_BIN="$PWD/target/release/git2" bash scripts/demo.sh`.

A parallel `tla` job downloads pinned `tla2tools.jar` `v1.7.4` (verified against its SHA-256 checksum inside `scripts/verify-tla.sh`) and runs TLC across all 10 protocol specifications (`PendingTransaction`, `DelegatedHistory`, `GcHorizon`, `LockConcurrency`, `ReftableStack`, `SparseTreeRetention`, `ShallowRetention`, `SidecarMigrate`, `PackedCasGc`, `NativeMergeSequencer`) plus all 6 end-to-end runtime trace validators (`PendingTransactionTrace`, `GcHorizonTrace`, `SidecarMigrateTrace`, `PackedCasGcTrace`, `ReftableStackTrace`, `NativeMergeSequencerTrace`). A dedicated [Verify Kernel workflow](../.github/workflows/verify-kernel.yml) runs pinned Verus (`0.2026.12.06.d8ac11a`, Rust `1.100.1`) and pinned Kani (`0.68.0`) directly against `crates/git2-kernel` via `scripts/verify-kernel.sh` without pinning back the main workspace Rust toolchain. A parallel `fuzz-smoke` job runs `codec_fuzz_smoke`, and `audit` runs `rustsec/audit-check@v2` against `Cargo.lock` to flag RustSec security advisories automatically.

The [Codec fuzzing workflow](../.github/workflows/fuzz.yml) runs daily and on manual dispatch. It uses nightly Rust and a pinned `cargo-fuzz` version to build and run each target for 30 seconds, with a five-second timeout per input.

<a id="verification-baseline"></a>

## Verification baseline (`0.1.0-alpha.1`)

- **License audit (`cargo metadata --format-version 1`):** `163` resolved packages total; both workspace crates are `MIT` with `unsafe_code = "forbid"`; all transitive dependencies carry permissive or dual-permissive licenses (`MIT`, `Apache-2.0`, `BSD-3-Clause`, `0BSD`, `Unlicense`, `CC0-1.0`, `Zlib`, `Unicode-3.0`, plus one `MIT OR Apache-2.0 OR LGPL-2.1-or-later` crate usable under `MIT OR Apache-2.0`), with zero copyleft-only or unknown licenses.
- **Reproducible benchmark (`bash scripts/benchmark.sh`, `--release`, Linux, 1,000 tracked × 4 KiB files, median of 5 warm runs):**
  - `git2 adopt` (cold): ~778 ms;
  - `git status --porcelain=v1` (clean, reference): ~4 ms;
  - `git2 status` (clean, warm statcache): ~257 ms;
  - `git2 status` (1 dirty file, warm statcache): ~258 ms;
  - `git2 checkpoint` (no-op, warm statcache): ~257 ms;
  - `git2 checkpoint` (1 edited file, warm statcache): ~287 ms;
  - `.git/git2/` disk footprint after 7 views / 2,019 CAS records: **1,125,584 bytes** (~1.07 MiB). Override `BENCH_FILES`, `BENCH_BYTES`, and `BENCH_ITERS` to scale runs when measuring M28/M29 storage and `fsmonitor` work.
- **Earlier 200-file workflow baseline (`--release`, Linux, 200 tracked ~1 KiB files across 10 dirs):**
  - `git2 adopt`: ~117.2 ms;
  - `git2 status -z`: ~33.4 ms;
  - `git2 add` (1 modified file): ~160.4 ms;
  - `git2 commit -m "edit one"`: ~134.8 ms;
  - `git2 log -n 10`: ~2.6 ms;
  - `git2 reset --hard HEAD~1`: ~154.4 ms;
  - `git2 undo`: ~201.7 ms;
  - `.git/git2/` disk footprint after that full sequence: **161,611 bytes** (`16,075` bytes in `.git/objects/`). Those timings predate streaming CAS: eligible regular-file capture/restore now streams with the dev profile's optimized `sha2`/`sha1`/`miniz_oxide`/`adler2`/`crc32fast`, verified by a 512 MiB bounded-memory CLI test; Git-object retention during capture still buffers individual objects up to 128 MiB ([roadmap](roadmap.md#milestone-16--streaming-scale--concurrency-hardening)).

## Review checklist

### Correctness

- Are Git’s byte formats and modes represented exactly?
- Is behavior compared with Git?
- Are packed and loose objects both considered?
- Are errors classified without fragile string matching where an API exists?

### Safety

- Is every overwritten state captured first?
- Is the capture reachable durably before mutation?
- What happens after interruption at each boundary?
- Can paths escape or traverse symlinks?
- Can ordinary Git race the operation?
- Are unsupported states refused before writes?

### Product honesty

- Does the CLI expose only working behavior?
- Does documentation name limitations?
- Is the compatibility matrix updated?
- Is a safety claim backed by an automated test?

## Local release packaging

`scripts/package-release.sh` produces a versioned Linux archive (`target/release-dist/git2-<version>-linux-<arch>.tar.gz` and `.sha256`, bundling `README.md`, `LICENSE-MIT`, `SECURITY.md`, `docs/runbook.md`, generated `completions/git2.<shell>` for bash/zsh/fish/elvish/powershell, and `man/` pages). Both workspace crates currently keep `publish = false`, and public release tagging or binary distribution remains gated on separate maintainer authorization and `v1.1+` release engineering ([roadmap](roadmap.md)).
