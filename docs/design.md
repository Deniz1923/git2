# Architecture and invariants

## Purpose

git2 is a Git-compatible local version-control client whose differentiator is non-destructive operation-level recovery. It is not a new repository format, hosting service, or attempt to replace the Git ecosystem.

The design has two compatibility obligations:

- Git must continue to understand every ordinary object, ref, and index write made by git2.
- git2 recovery metadata must stay private to one clone and must never become a custom Git ref that an ordinary push can publish.

## System shape

```text
                         ordinary Git tools
                                │
                                ▼
worktree ───── index ───── refs/HEAD ───── Git object database
    │             │             │                    │
    └─────────────┴─────────────┴────────────────────┘
                                │ capture / compare
                                ▼
                       git2 local repository core
                         │       │        │
                         │       │        └── status model
                         │       └── Git object codecs/store
                         └── recovery engine
                                  │
                                  ▼
                             .git/git2/
                      CAS + views + operations
```

The ordinary Git repository remains authoritative for collaboration and interoperability. The sidecar records local views and transitions; it is not consulted by Git and is not necessary to clone or push the repository.

## Workspace boundaries

### `git2-kernel`

`crates/git2-kernel` (`#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, zero external dependencies, ADR D005 & D055) is the pure, syscall-free, `gix`-free verification kernel shared directly by `git2-core`:

- `path_guard`: repository-relative path splitting (`checked_split`, `is_unsafe_component`), checkpoint tag validation, conflict pseudo-file allowlist, pack filename validation, and sidecar archive path validation;
- `journal_fsm`: 4-phase pending-transaction transitions, crash-recovery/rollback decision tables, and native merge/rebase sequencer state transitions;
- `gc_graph`: GC horizon selection, transitive reachability graph, and Format 5 pack liveness classification;
- `codecs`: bounded binary framing (`add_sizes`, `checked_field`, `check_count`) and canonical binary encoders/decoders for `Policy`, `Operation`, `View` (v2–v6), `PendingRecord`, `PseudoState`, `DelegatedRecord`, `MutationPlan`, `ChunkRecipe`, and packed CAS headers/index bodies.

Deductive Verus specifications (`#[cfg_attr(verus_keep_ghost, verus_spec(...))]`) and Kani bounded model-checking harnesses (`#[cfg(kani)]`) run directly against these production functions via `scripts/verify-kernel.sh` and `.github/workflows/verify-kernel.yml`.

### `git2-core`

The core currently owns:

- SHA-1 and SHA-256 object identifiers and canonical Git object hashing;
- byte-safe raw objects, signatures, commits, trees, tree modes, and annotated tags;
- atomic loose-object writes and verified loose-object reads;
- packed-object reads delegated to `gix`;
- supported-repository discovery (including linked worktrees, `.git` files, shallow clones via `.git/shallow`, sparse checkouts with regular or cone sparse indexes, opaque gitlinks, and trusted external clean/smudge/process filters) and refusal checks;
- snapshot capture of HEAD, refs, `.git/logs/refs/stash`, index, and eligible worktree entries;
- SHA-256 content-addressed recovery storage (format 5) with streaming 64 KiB loose zlib CAS I/O, optional `FastCDC` + `zstd` packed CAS (`packs/` and `recipes/`), crash-recoverable `sidecar migrate`, and undo-safe native `repack`/`maintenance`;
- Git object-closure retention and explicit `checkpoint` capture;
- immutable views, operation records, `.git/git2/horizon`, explicit `storage` reporting, and reachability-verified `gc`;
- advisory locking, `.git/git2/statcache` (v2) incremental scans with fail-closed `fsmonitor` acceleration (`watch.sock` / Git `fsmonitor--daemon` / trusted non-local `core.fsmonitor`), opt-in non-blocking `git2 watch` (`watch.lock`), multi-phase concurrency checks, and external-change import;
- native reflog writes, GPG/SSH signing, opt-in client hooks, deterministic two-column status modeling (with optional `-M` rename detection), and Git-compatible ANSI color parsing/palettes;
- process-wide `context` for `-C`/`-c`/`--git-dir`/`--work-tree`/pager choices and `GIT_DIR`/`GIT_WORK_TREE` discovery;
- the shared gix-backed revision resolver (`refs`) and Git pathspec engine (`pathspec`);
- native repository initialization (`init`), journaled `rm`/`mv`, the strict `checkout` shim helpers, editor/message preparation (`editor`), rich history traversal and graph rendering (`log`, `log_graph`), and interactive hunk selection (`patch`);
- the generic conflict/delegation wrapper (`delegate`), native local plumbing (`plumbing` + `plumbing/*`, keeping only `ls-remote` delegated), native patch workflows (`patches`, `patch_codec`), native `range_diff`, worktree administration/archiving (`worktree`), submodule management (`submodule`), and bisect (`bisect`).

The core is private to this workspace before 1.0. Rust APIs may change freely; Git writes and documented recovery-format compatibility require explicit review.

### `git2-cli`

The CLI owns:

- command-line parsing and global option/alias dispatch;
- human and porcelain output, ANSI color resolution (`color.rs`), and automatic pager selection/wiring (`pager.rs`);
- error context;
- orchestration such as importing external changes before showing status or operation history, and forwarding delegated commands.

Business rules and on-disk encodings do not belong in the CLI.

### When to add another crate

The workspace holds three crates (`git2-kernel`, `git2-core`, and `git2-cli`, per ADR D005 & D055): `git2-kernel` isolates the zero-dependency, `#![no_std]` formal-verification boundary, `git2-core` holds repository/recovery/Git I/O and workflows, and `git2-cli` holds CLI parsing and presentation. File count alone is not a reason to split another crate.

## Dependency policy

git2 implements the semantics that teach and distinguish the project, while reusing narrow plumbing where a second implementation would add risk without product value.

| Area | Owner |
| --- | --- |
| Loose object canonicalization and writes | git2 |
| Commit/tree byte encoding | git2 |
| Recovery format and operation semantics | git2 |
| Product-level safety/refusal policy | git2 |
| Packed object lookup | `gix` |
| Index decoding and filter/attribute evaluation | `gix` |
| Ignore/path traversal and status plumbing | `gix` |
| Revision resolution | `gix` rev-parse with git2 ambiguity/abbreviation policy |
| Pathspec matching | `gix` pathspec with git2 magic/escape policy |
| SHA-1 and SHA-256 compression/digests | focused Rust crates |
| Clone, fetch, pull, push, remote transport, `ls-remote`, and multi-step history (`merge`, `rebase` including interactive, `cherry-pick`, `revert`) | installed `git` via strict argv (native history engine in M32) |
| `range-diff`, all 12 local plumbing commands, `config` writes, `apply`, `format-patch`, `am`, `worktree`, `bisect`, and local `submodule` plumbing | `git2` native offline (`PATH=""` verified; only `ls-remote` and remote-URL `submodule` transport delegate wire transport via strict argv) |

Subprocesses use explicit argument vectors with `-c protocol.ext.allow=never` and `--` argument barriers—never shell interpolation. Native local commands retain zero runtime dependency on an installed `git` binary (verified with `PATH=""`, except for opt-in hooks and signing programs).

## Data domains

### Git domain

Git object IDs support both SHA-1 (20 bytes / 40 hex) and SHA-256 (32 bytes / 64 hex) repositories. Object bytes follow Git’s canonical format:

```text
<kind> <decimal-length> NUL <payload>
```

Commit messages, identities, header values, and paths are bytes, not assumed UTF-8. Tree entries retain order when parsed and serialized. Gitlinks (`160000`) are captured and restored as opaque pinned pointers that retain no submodule objects; nested or uninitialized submodules under the worktree are refused at capture.

### Recovery domain

Recovery content, views, and operations use SHA-256 identifiers. This intentionally separates private recovery identity from Git object identity.

A view captures:

- raw `.git/HEAD` bytes;
- loose ref files below `.git/refs/` (plus `.git/logs/refs/stash` verbatim as a named view ref entry);
- raw `.git/packed-refs`, if present;
- raw index bytes, if an index exists;
- present tracked worktree entries;
- present non-ignored untracked worktree entries;
- regular/executable/symlink kind and content for each captured path.

Ignored files, Git config, hooks, generic reflogs (other than `.git/logs/refs/stash`), object packs, remotes, and platform metadata such as ownership are not part of a view.

An operation links a parent operation and before/after view IDs with a kind and Unix timestamp. Existing operation and view records are immutable.

## Implemented read/capture flows

### Initialization

```text
validate destination and branch/object format
  → create missing worktree directory chain
  → create the Git metadata layout (config, HEAD, description, info/exclude, empty hooks/, objects/, refs/)
  → write files with create-new/fsync/rename and sync directories
  → optionally adopt the new repository (same capture path as `adopt`)
```

Reinitialization discovers an existing repository first, refuses object-format or bare-layout mismatches, preserves existing files, and optionally adopts an as-yet-unadopted repository.

### Adoption

```text
discover repository
  → reject unsupported state
  → enumerate eligible state
  → reject oversized/special files
  → initialize .git/git2
  → acquire recovery lock
  → write deduplicated CAS content
  → write immutable baseline view
  → write immutable adopt operation
  → atomically select operation with git2 HEAD
```

The file-size and repository-feature checks occur before sidecar creation where practical. A failure during persistence may leave unreachable immutable CAS data, but HEAD is updated only after the selected view and operation exist.

### External-change import

```text
open existing recovery store
  → acquire exclusive advisory lock
  → read current operation/view
  → capture current Git/worktree state
  → persist deduplicated content and view
  → if view unchanged: append nothing
  → otherwise append external-git operation
  → atomically update git2 HEAD
```

External import is currently triggered by `git2 status` for adopted repositories and by `git2 oplog`; `git2 checkpoint` explicitly saves the current state as `git2:checkpoint`. None of these commands run a background watcher.

### Status

Status uses `gix` to compare HEAD → index and index → worktree. git2 merges both sides into a deterministic path-sorted model and emits two-column porcelain. `-z` emits raw path bytes with NUL record delimiters.

## Implemented mutation protocol

Implemented native Git mutations (`restore` view and path, `reset`, `undo`, `redo`, `add` including `-p`, `rm`, `mv`, `clean`, `stash`, `commit`, `commit --amend`, `branch`, `switch`, `tag`, interactive `restore -p`, and recovery via `recover`) run through a constrained 4-phase (`Prepared -> Applying -> Finalizing -> Committed`) state machine over a fixed vocabulary of primitive checked actions. `init` is a repository-creation flow rather than a mutation of an existing repository: it writes the Git layout and optional adoption with create-new/fsync/rename, not a pending plan. The strict `checkout` shim only forwards to `switch`/`restore`, so it inherits their journaling. Interactive patch sessions accumulate selected hunks first and then submit the complete index/worktree change as one plan, so a crash or `undo` never exposes a partially selected patch.

1. Validate all repository and command preconditions.
2. Acquire the git2 recovery lock.
3. Import any state change made by another Git client.
4. Persist and fsync the complete pre-operation view.
5. Write and fsync a pending transaction record (`Prepared`).
6. Advance through `Applying` using individually verifiable primitive actions (object rehydration, checked worktree writes/removals, empty-directory updates, index writes/removals, transactional ref/HEAD updates, and append-only reflog updates).
7. Capture and verify the post-operation view (`Finalizing`), append the immutable git2 operation, and atomically update git2 HEAD (`Committed`).
8. Remove the pending record and sync its directory.

On startup, `git2 recover` reconciles a pending record idempotently before another mutation: aborting cleanly if `Prepared`, resuming and finalizing if `Applying`/`Finalizing`, or cleaning pending state without duplicating history if recovery `HEAD` already selected the deterministic operation ID. (`--rollback` can also revert un-selected `Prepared`/`Applying`/`Finalizing` states.)

Delegated network/remote mutations (`fetch`, `pull`, `push`, `remote remove`, `remote rename`), delegated multi-step history commands (`merge`, `rebase` including `-i`, `cherry-pick`, `revert`), patch workflows (`apply`, `am`), `worktree add/remove/prune`, `submodule add`/`update`, and `bisect` capture and sync `before_view` first, then persist `.git/git2/pending/delegated` (`PendingPhase::Delegated = 5`) before invoking installed `git` via strict argv in the caller's directory where relative operands matter. `git2-core::delegate` owns the shared description/continue/skip/abort/edit-todo lifecycle for history, patch, submodule, and bisect; worktree uses the same transaction wrapper directly for sidecar archiving and adoption. Delegated record `v6` snapshots the exact bytes (or absence) of the bounded `ORIG_HEAD`/`FETCH_HEAD`/`BISECT_*` pseudo-state set and records created worktree/submodule paths (with the expected `HEAD` and the worktree admin ids that already existed) before Git runs, so rollback can remove only artifacts the command provably created, without parsing command text. Plan records `v3`/`v4` carry worktree mode hints for `mv`. If a command stops with unresolved conflicts, an interactive `edit`/`break`, or a process is killed mid-flight, `pending/delegated` remains active: `--abort` / `git2 recover --rollback` removes transient conflict state (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge/`, `rebase-apply/`, `sequencer/`, etc.), restores pseudo-state and `before_view`, and (for a crash rollback) first saves the live pre-rollback state as a restorable, tag-pinned view. Manually resolving conflicts in Git and running `--continue` / `git2 recover` strips optional `REUC` index extensions and finalizes one undoable operation. `git2:push` records are explicitly refused by `git2 undo`; read-only plumbing and `config` writes never open the journal at all.

## Undo semantics

Undo is a new operation, not history deletion:

```text
operation N: before=A, after=B, kind=git2:reset
operation N+1: before=B, after=A, kind=git2:undo
```

Restoring a view updates HEAD/refs/index/worktree as a checked transaction. It first snapshots the current state, avoids following unsafe paths or symlinks, removes eligible paths absent from the target view, restores exact captured bytes and supported modes, and appends its own operation. `git2 undo` ignores stat-cache-only index refreshes (such as plain `git status`) while still requiring exact staged paths, stages, modes, OIDs, and flags, and still restoring exact captured raw index bytes. Redo can then undo the undo operation.

## Safety invariants

The following invariants are enforced in the current implementation:

- Recovery IDs are recomputed and checked when records are read.
- Existing immutable records are never silently overwritten with different bytes.
- Writes use create-new temporary files, file and directory sync, no-replacement publication for immutable data, and rename for the mutable pointer.
- A selected operation and its referenced records must exist before git2 HEAD can point to it.
- Only one git2 writer can hold the advisory lock.
- Recovery metadata is below `.git/git2/`, never `refs/`.
- Paths are byte-safe on Unix and repository-relative.
- Empty, absolute, `.`, `..`, empty-component, and `.git` path components are rejected during worktree path construction.
- Known unsupported repository states are refused before writes.
- Oversized eligible regular files block adoption/import.
- A durable pending record (`pending/active` + `pending/plan`, or `pending/delegated`) exists before mutating Git or worktree state.
- Delegated records record created worktree/submodule paths before the child runs; rollback removes one only after validating that it is an absorbed worktree whose history survives, never a directory that holds unique local work.
- A delegated crash rollback persists the live pre-rollback state as a restorable view (pinned by a `rollback-<txid>` tag) before reversing actions, so the rollback itself never strands user files.
- Recovery from interruption (`git2 recover [--status | --rollback]`) is idempotent and failpoint-tested across every transaction phase.
- Restore never writes through a symlink or outside the worktree.
- Ref and index writes use staged-inode lock attribution and compare-and-swap semantics.
- The pre-operation view remains reachable even if post-operation capture fails.

Remaining hardening targets (`dm-flakey` power-loss fault injection, expanded long-running `cargo-fuzz` campaigns, and streaming Git-object retention during capture) are tracked in the [roadmap](roadmap.md).

## Concurrency model

The advisory lock under `.git/git2/lock` serializes cooperating `git2` writers. Ordinary `git` does not take this lock and uses `.git/*.lock` files instead, which `git2` detects and refuses untouched (via foreign-lock checks on capture and staged-inode attribution inside mutations). Captures use the owner-private, rebuildable `.git/git2/statcache` (v2) with whole-second racy-clean protection and fail-closed `fsmonitor` acceleration (`watch.sock`, Git `fsmonitor--daemon`, or trusted non-local `core.fsmonitor`, falling back to full scans on metadata edits or drift). Opt-in background watching (`git2 watch`) coordinates via non-blocking `try_lock_optional` and kernel `flock` `watch.lock` handshaking so interactive commands never experience spurious lock contention. Captures recheck `HEAD`, refs, the index, file metadata, absent tracked paths, and the eligible untracked path set, retrying up to three times on detected drift. Mutations re-capture the live view immediately before entering `Applying`.

## Error policy

The default is refusal, not best effort. Unknown formats, corrupt content, unsupported features, unsafe paths, excessive files, lock contention, and malformed objects return errors. Before 1.0, recovery-format migration is explicit (`git2 sidecar migrate` for format 4 -> 5), never automatic; an unsupported version is refused.

## Performance and storage

Snapshots are content-addressed in `cas/` as loose zlib records and optionally deduplicated into `FastCDC` + `zstd` packs/recipes in `packs/` and `recipes/` (format 5, via `git2 sidecar migrate --pack`, `git2 gc --pack`, or `git2 maintenance`), so unchanged file bytes and shifted large-file blocks deduplicate cleanly. Views and operations are small immutable records. Recovery data is never pruned automatically (ADR [D014](decisions.md#d014--no-silent-recovery-pruning)): `git2 storage` reports the footprint and reachability split, and `git2 gc [--dry-run] [--keep-last N | --keep-days D] [--pack]` prunes only unreachable records after verifying every record and durably publishing `.git/git2/horizon`. Native `git2 repack` and `git2 maintenance` pack `.git/objects/` through the recovery journal so `git2 undo` restores pre-pack state cleanly.

The CLI warns when an adoption captures at least 5 GiB. The default limit is 100 MiB per eligible regular file; `--max-file-mib` sets a persisted limit of up to 1024 MiB. Eligible regular-file capture, restore, and loose-object rehydration stream in 64 KiB chunks with bounded memory (< 128 MiB RSS verified on a 512 MiB file), while Git-object payload retention during capture still materializes individual objects up to 128 MiB.

Future storage and performance work covers streaming Git-object capture retention (M35) and post-v0.7 milestones tracked in the [roadmap](roadmap.md).
