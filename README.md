# git2

`git2` is an experimental Git-compatible command-line tool built around one idea: local version-control operations should be recoverable without replacing Git or publishing recovery metadata.

The project uses ordinary Git repositories as its interchange format. It adds a private, clone-local operation history under `.git/git2/` and is being developed as a learning-first, portfolio-grade implementation of Git’s local mechanics.

> [!WARNING]
> git2 is experimental (`0.1.0-alpha.1`, `publish = false`) and **not safe for important repositories**. It completes `v0.1` and Milestones 11–22 (`v0.2`–`v0.5`); Milestones 23–37 (`v0.6`–`v1.1+`) remain Planned or Future. Always evaluate in disposable clones and keep external backups.

## Current status

| Area | Status | Notes |
| --- | --- | --- |
| Git object interoperability | Implemented | Byte-safe SHA-1 and SHA-256 IDs (40/64 hex), loose reads/writes, packed reads, commits, trees, and annotated tags |
| Repository adoption | Implemented | Captures HEAD, refs, index, tracked files, and non-ignored untracked files |
| Object retention and checkpoints | Implemented | Adoption, automatic imports, and `checkpoint` retain the current Git object closure privately |
| Recovery storage | Implemented | Immutable SHA-256 zlib-compressed CAS (format 4), views, operations, integrity checks, and advisory lock |
| External Git import | Implemented | `status` and `oplog` record changed state as `external-git` operations |
| Status | Implemented | Two-column porcelain output matching Git (`git2 status -z` is byte-safe) |
| Transaction journal & restore | Implemented | 4-phase pending journal, `restore --view [--dry-run]`, and `recover [--status \| --rollback]` |
| Reset and undo | Implemented | `reset [--soft \| --mixed \| --hard]`, semantic-index `undo [--dry-run]` / redo + crash tests |
| Staging | Implemented | `add [--all] [--] [<path>...]` with built-in EOL conversion, ignore rules, and atomic index lock |
| Commits and log | Implemented | `commit -m <message>` via transactional tree/commit/ref writes (`undo`-capable) and bounded `log [-n <n>]` |
| Branches, switching, and tags | Implemented | `branch [-v \| -d \| -D \| -m]`, `switch [-c \| -C \| --detach]` with dirty-worktree overwrite protection, and `tag [-l \| -a -m \| -d]` (`undo`-capable) |
| Release readiness & CI | Implemented | Mirror-push privacy test, `PATH=""` smoke test, `scripts/demo.sh`, `scripts/package-release.sh`, [runbook](docs/runbook.md), and [verification baseline](docs/development.md#verification-baseline) |
| Networking & remotes | Implemented | `clone`, `fetch`, `pull` (`--ff-only` default + conflict-recoverable `--merge`/`--rebase`), `push`, and `remote` via strict `git` argv delegation (local commands keep zero `git` runtime dependency) |
| Inspection: diff, show & path restore | Implemented | Read-only `diff`/`show` with abbreviated object IDs; path-scoped `restore [--staged] [--worktree] [-s <rev>] [--dry-run] -- <paths>`; `commit --amend [-m \| --no-edit]` |
| Worktree hygiene | Implemented | `clean [-n] [-f] [-d] [--] [<path>...]`; `stash [push [-u] [-m <msg>]] \| list \| show [-p] \| apply \| pop \| drop [<stash>]` with an undoable stash reflog |
| Recovery ergonomics | Implemented | `redo [--dry-run]`, 8–64 hex recovery ID prefixes for `restore --view`, `oplog [-n] [--oneline] [--kind] [--since]` with change summaries, actionable divergence refusals, `status -M`, and full C-style path quoting |
| Storage management | Implemented | `storage [--porcelain]`, `gc [--dry-run] [--keep-last N \| --keep-days D] [--porcelain]`, and the additive `.git/git2/horizon` record with horizon-aware `oplog`/`undo`/`redo` |
| Streaming capture & concurrency | Implemented | Bounded-memory CAS capture/restore (512 MiB test passes), `.git/git2/statcache` incremental scans, and multi-phase consistency checks with bounded retry and foreign-lock refusals |
| Expanded repository support | Implemented | Linked worktrees and `.git` files (per-worktree sidecars), sparse checkouts with a regular index, opaque submodule gitlinks, and SHA-256 object format |
| Delegated history commands | Implemented | `merge`, `rebase`, `cherry-pick`, `revert` with `--continue`/`--abort` over `pending/delegated`; conflict stops exit 1 |
| Reflogs, signing & hooks | Implemented | Git reflog writes under `core.logAllRefUpdates`; GPG/SSH signing (`-S`, `tag -s/-u`, `gpg.format`); opt-in hooks (`git2.runHooks`, `--run-hooks`, `--no-verify`) with pre-hook snapshots |
| Surgical view recovery & archiving | Implemented | `restore --view <id|prefix|tag> -- <path>...`, `diff --view`, `show --view`, `checkpoint -m`, `oplog --path`, read-only `verify`, and SHA-256-verified `sidecar export|import` |
| Machine-readable CLI & tags | Implemented | Versioned `--json` output (`schema_version: 1`, lossless `{utf8, hex}` bytes), named `.git/git2/tags/<name>` checkpoint tags, and structured exit codes (`0`–`6`) |
| Formal verification & fuzzing | Implemented | 4 TLC-checked TLA+ protocol specs, runtime trace validation (`scripts/verify-tla.sh`), 9 `cargo-fuzz` codec targets (`fuzz/`), deterministic CI smoke tests, and a scheduled instrumented fuzz run |

See the [full roadmap](docs/roadmap.md) (`v0.1` through `v1.1+`) for completed work, upcoming milestones, and exit criteria.

## Why this project exists

Git already has reflogs and recoverable objects, but recovery is fragmented across refs, the index, worktree files, untracked files, and command-specific knowledge. git2’s intended product contract is simpler:

1. Before a supported mutation, capture the complete supported local state.
2. Apply the mutation using Git-compatible objects, refs, and index data.
3. Record the before/after transition in an immutable local operation log.
4. Let the user restore an earlier view without rewriting or deleting that history.

The current build implements all of `v0.1` plus Milestones 11–22: private format-4 storage, external-change import, the 4-phase pending-transaction journal, verified whole-view and surgical path `restore --view`, `recover`, `reset`, `undo`/`redo`, `add`, `commit`/`commit --amend`, bounded `log`, `branch`, `switch`, `tag`, `diff` (and `diff --view`), `show` (and `show --view`), path-scoped `restore`, `clean`, `stash`, `storage`, `gc`, `verify`, `sidecar export`/`import`, `checkpoint -m --tag`, `oplog` filters (including `--path`), machine-readable `--json` schemas with structured exit codes, TLA+ protocol specifications with runtime failpoint trace validation and continuous codec fuzz targets, delegated `merge`/`rebase`/`cherry-pick`/`revert`, plus delegated `remote`, `clone`, `fetch`, `pull`, and `push`. Git reflog writes, GPG/SSH signing, and opt-in client hooks are integrated with native mutations. M16 adds the stat cache and concurrent-Git consistency checks; M18 adds linked worktrees, submodule gitlinks/sparse checkouts, and SHA-256 repositories. Milestones 23–37 remain Planned or Future.

## Supported environment

Linux is the tested target. git2 supports non-bare SHA-1 and SHA-256 repositories, linked worktrees and `git init --separate-git-dir` layouts, sparse checkouts with a regular (non-sparse) index, and submodule gitlinks treated as opaque pinned pointers. It still refuses bare repositories, symlinked or unrecognized `.git` entries, sparse indexes, partial clones, mixed-hash repositories (`extensions.compatObjectFormat`), nested/uninitialized submodules, unresolved conflicts, and in-progress merge/rebase-like operations left by ordinary Git. Delegated `merge`/`rebase`/`cherry-pick`/`revert` manage their own `pending/delegated` conflict state instead. A mutation refuses before writing if it would move a branch checked out in another worktree.

Each worktree keeps its own sidecar at `<git_dir>/git2/` — `.git/git2/` for the main worktree and `.git/worktrees/<id>/git2/` for a linked one — while refs and objects resolve through the common dir. **`git worktree remove` deletes that worktree's sidecar**, so archive it first if its local history is still needed.

Ignored files and repository-local Git configuration are outside the recovery guarantee, though ignored directories are never removed by restore, undo, reset, switch, or clean. Native reflogs are written by ref mutations and are not captured in recovery views, except that `.git/logs/refs/stash` is captured verbatim as a named view ref entry for stash recovery. The default eligible regular-file limit is 100 MiB; `adopt --max-file-mib` accepts up to 1024 MiB and persists the choice for future imports. New sidecars use format 4 with owner-private permissions and zlib-compressed CAS records. Formats 1–3 are refused and left unchanged; see [recovery format](docs/recovery-format.md) before starting a new store.

Eligible regular-file capture and restore are streamed through incremental SHA-256/zlib with bounded memory; retention of Git object payloads during capture still materializes individual objects up to 128 MiB. Recovery data is never pruned automatically: `git2 storage` reports the footprint and `git2 gc` prunes only with an explicit policy, recording an oldest-kept-operation horizon that `oplog` and `undo` honor.

Object retention has its own bounds (128 MiB per Git object payload, 1,000,000 distinct retained objects, pack delta depth 64, and the whole-view limit) and refuses indexes with resolve-undo (REUC) entries; index and tree gitlinks are captured as opaque pointers and retain no submodule objects. Read the [compatibility matrix](docs/compatibility.md) before experimenting.

## Build

Requirements:

- Rust 1.98.0, installed automatically by `rustup` from `rust-toolchain.toml`;
- Git on `PATH` for differential tests;
- Linux for the currently supported repository and recovery commands.

```sh
cargo build --workspace
cargo test --workspace --all-targets
```

The binary is produced at `target/debug/git2`. To install it locally from this checkout:

```sh
cargo install --path crates/git2-cli
```

## Safe experiment

Use a disposable repository:

```sh
mkdir /tmp/git2-demo
cd /tmp/git2-demo
git init
printf 'hello\n' > hello.txt
git add hello.txt
git -c user.name=Demo -c user.email=demo@example.invalid commit -m initial

/path/to/git2 adopt
printf 'changed\n' > hello.txt
/path/to/git2 status
/path/to/git2 oplog
```

`status` or `oplog` notices the change made outside git2 and appends one `external-git` operation. Repeating the command without another state change does not append duplicate history.

`checkpoint` explicitly saves the current state of an adopted repository and prints the full 64-hex recovery view ID. A changed state appends one `git2:checkpoint` operation; an unchanged state returns the same view and appends nothing. git2 does not monitor ordinary Git in the background, so a checkpoint captures the state at the moment you run it. Captures retain the Git objects currently reachable from the saved refs, HEAD, and index, and saved views can be previewed with `git2 restore --view <id> --dry-run` and applied with `git2 restore --view <id>`.

```sh
printf 'checked point\n' > hello.txt
/path/to/git2 checkpoint
/path/to/git2 oplog
/path/to/git2 restore --view <64-hex-view-id> --dry-run
```

Or run the reproducible disposable-repository walkthrough script directly:

```sh
bash scripts/demo.sh
```

## Implemented commands

```text
git2 adopt [--max-file-mib <MiB>]
git2 checkpoint [-m|--message <label>] [--tag <name> [--force]] [--list-tags] [--delete-tag <name>] [--json]
git2 add [--all] [--] [<pathspec>...]
git2 clean [-n|--dry-run] [-f] [-d] [--] [<pathspec>...]
git2 stash [push [-u|--include-untracked] [-m <msg>]] | list | show [-p] [<stash>] | apply [<stash>] | pop [<stash>] | drop [<stash>]
git2 commit [-m <message> | --amend [-m <message> | --no-edit]] [-S[<keyid>]] [--no-gpg-sign] [--run-hooks] [--no-verify]
git2 log [-n|--max-count <n>]
git2 branch [-v] | <name> [<start-point>] | -d|-D <name> | -m [<old>] <new>
git2 switch [--run-hooks] [-c|-C <new-branch>] [-d|--detach] [<target>]
git2 tag [-l] | <name> [<target>] | -a -m <message> [-s|-u <keyid>] <name> [<target>] | -d <name>
git2 reset [--soft | --mixed | --hard] [<commit>]
git2 undo [--dry-run] [--json]
git2 redo [--dry-run] [--json]
git2 restore --view <id|prefix|tag> [--dry-run] [--json] [-- <path>...]
git2 restore [--staged] [--worktree] [-s|--source <rev>] [--dry-run] [--json] [--] <pathspec>...
git2 recover [--status | --rollback] [--json]
git2 status [-z|--nul] [-M|--find-renames[=<n>]] [--json] [--] [<pathspec>...]
git2 oplog [-n|--max-count <n>] [--oneline] [--kind <kind>] [--since <time>] [--path <pathspec>...] [--json]
git2 storage [--porcelain | --json]
git2 gc [--dry-run] [--keep-last <N> | --keep-days <days>] [--porcelain | --json]
git2 verify [--json]
git2 sidecar export <archive> | import <archive>
git2 diff [--staged|--cached] [--stat] [--json] [<commit> [<commit>]] [--] [<pathspec>...]
git2 diff --view <id|prefix|tag> [<id|prefix|tag>] [--stat] [--json] [--] [<pathspec>...]
git2 show [<object>]
git2 show --view <id|prefix|tag> [<path>] [--json]
git2 merge [--ff-only | --no-ff] [-m <msg>] [--json] <commit> | --continue | --abort
git2 rebase [--onto <newbase>] [--json] <upstream> | --continue | --abort
git2 cherry-pick [--json] <commit>... | --continue | --abort
git2 revert [--json] <commit>... | --continue | --abort
git2 remote [-v] | add | remove | rename | get-url | set-url
git2 clone [--branch <name>] [--origin <name>] [--no-adopt] [--max-file-mib <MiB>] [--] <url> [<dir>]
git2 fetch [--all] [-p|--prune] [-t|--tags] [--] [<remote>] [<refspec>...]
git2 pull [--ff-only | --merge | --rebase] [-p|--prune] [--] [<remote>] [<refspec>...]
git2 push [-u|--set-upstream] [--tags] [-d|--delete] [--force-with-lease | -f|--force] [-n|--dry-run] [--] [<remote>] [<refspec>...]
git2 debug hash-object [--stdin | <path>]
git2 debug cat-object [-t|--type-only] <full-oid>
```

The debug commands expose the object layer for interoperability work; they are read-only and are not the intended long-term user interface. See the [CLI reference](docs/cli.md) for exact behavior.

## Architecture

The workspace deliberately contains two crates:

| Crate | Responsibility |
| --- | --- |
| `git2-core` | Git object model, repository validation, recovery store, snapshots, object retention, operation history, and status |
| `git2-cli` | Argument parsing, output, and command orchestration |

`git2` owns its local semantics (with zero runtime `git` binary dependency for local operations, except for opt-in signing programs and hooks). `gix` supplies difficult plumbing such as packed-object reads, index parsing, ignores/path traversal, status machinery, and rename detection. Network/remote commands (`clone`, `fetch`, `pull`, `push`, `remote`) and multi-step history commands (`merge`, `rebase`, `cherry-pick`, `revert`) delegate transport and/or conflict-prone work to the installed `git` executable via strict argument vectors (`-c protocol.ext.allow=never`, non-interactive editors) while `git2` owns recovery snapshots, `pending/delegated` conflict rollback, `oplog`, and privacy guarantees.

Read the [architecture](docs/design.md) and [recovery format](docs/recovery-format.md) for details.

## Documentation

- [Architecture and invariants](docs/design.md)
- [Compatibility and limitations](docs/compatibility.md)
- [CLI reference](docs/cli.md)
- [Recovery format](docs/recovery-format.md)
- [Operations & recovery runbook](docs/runbook.md)
- [Roadmap (`v0.1`–`v1.1+`)](docs/roadmap.md)
- [Development, testing & verification](docs/development.md)
- [Architecture decisions](docs/decisions.md)
- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [Changelog](CHANGELOG.md)

## Quality gates

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

Differential tests create temporary repositories and compare git2’s results with the installed `git` executable. Mutating features are not considered complete merely because unit tests pass; each roadmap milestone has explicit safety and interoperability exit criteria.

## License

MIT. See [LICENSE-MIT](LICENSE-MIT).
