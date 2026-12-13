# git2

`git2` is an experimental Git-compatible command-line tool built around one idea: local version-control operations should be recoverable without replacing Git or publishing recovery metadata.

The project uses ordinary Git repositories as its interchange format. It adds a private, clone-local operation history under `.git/git2/` and is being developed as a learning-first, portfolio-grade implementation of Git’s local mechanics.

> [!WARNING]
> git2 is experimental (`0.1.0-alpha.1`, `publish = false`) and **not safe for important repositories**. It completes `v0.1` through `v0.8` (Milestones 11–33, 100% zero-`git` local binary); Milestones 34–37 (`v0.9`–`v1.1+`) remain Planned or Future. Always evaluate in disposable clones and keep external backups.

## Current status

| Area | Status | Notes |
| --- | --- | --- |
| Git object interoperability | Implemented | Byte-safe SHA-1 and SHA-256 IDs (40/64 hex), loose reads/writes, packed reads, commits, trees, and annotated tags |
| Repository adoption | Implemented | Captures HEAD, refs, index, tracked files, and non-ignored untracked files |
| Object retention and checkpoints | Implemented | Adoption, automatic imports, and `checkpoint` retain the current Git object closure privately |
| Recovery storage | Implemented | Immutable SHA-256 loose zlib + `FastCDC`/`zstd` packed CAS (format 5), views, operations, integrity checks, and advisory lock |
| External Git import | Implemented | `status` and `oplog` record changed state as `external-git` operations |
| Status | Implemented | Two-column porcelain output matching Git (`git2 status -z` is byte-safe) |
| Transaction journal & restore | Implemented | 4-phase pending journal, `restore --view [--dry-run]`, and `recover [--status \| --rollback]` |
| Reset and undo | Implemented | `reset [--soft \| --mixed \| --hard]`, semantic-index `undo [--dry-run]` / redo + crash tests |
| Staging | Implemented | `add [--all] [--] [<path>...]` with built-in EOL conversion, ignore rules, and atomic index lock |
| Commits and log | Implemented | `commit -m <message>` via transactional tree/commit/ref writes (`undo`-capable) and rich `log` (ranges, graph, decorations, `--stat`/`-p`, formats, filters, pathspecs) |
| Branches, switching, and tags | Implemented | `branch [-v \| -d \| -D \| -m]`, `switch [-c \| -C \| --detach]` with dirty-worktree overwrite protection, and `tag [-l \| -a -m \| -d]` (`undo`-capable) |
| Release readiness & CI | Implemented | Mirror-push privacy test, `PATH=""` smoke test, `scripts/demo.sh`, `scripts/package-release.sh`, [runbook](docs/runbook.md), and [verification baseline](docs/development.md#verification-baseline) |
| Networking & remotes | Implemented | `clone`, `fetch`, `pull` (`--ff-only` default + conflict-recoverable `--merge`/`--rebase`), `push`, and `remote` via strict `git` argv delegation (local commands keep zero `git` runtime dependency) |
| Inspection: diff, show & path restore | Implemented | Read-only `diff`/`show` with abbreviated object IDs; path-scoped `restore [--staged] [--worktree] [-s <rev>] [--dry-run] [--] <paths>`; interactive `restore -p`; `commit --amend [-m \| --no-edit]` |
| Worktree hygiene | Implemented | `clean [-n] [-f] [-d] [--] [<path>...]`; `stash [push [-u] [-m <msg>]] \| list \| show [-p] \| apply \| pop \| drop [<stash>]` with an undoable stash reflog |
| Recovery ergonomics | Implemented | `redo [--dry-run]`, 8–64 hex recovery ID prefixes for `restore --view`, `oplog [-n] [--oneline] [--kind] [--since]` with change summaries, actionable divergence refusals, `status -M`, and full C-style path quoting |
| Storage management | Implemented | `storage [--porcelain]`, `gc [--dry-run] [--keep-last N \| --keep-days D] [--porcelain]`, and the additive `.git/git2/horizon` record with horizon-aware `oplog`/`undo`/`redo` |
| Streaming capture & concurrency | Implemented | Bounded-memory CAS capture/restore (512 MiB test passes), `.git/git2/statcache` incremental scans, and multi-phase consistency checks with bounded retry and foreign-lock refusals |
| Expanded repository support | Implemented | Linked worktrees and `.git` files (per-worktree sidecars), sparse checkouts with a regular index, opaque submodule gitlinks, and SHA-256 object format |
| Native history & `rerere` | Implemented | Native offline (`PATH=""`) ORT three-way merge engine, `git2-view\0\x06` multi-stage conflict views, `merge`, `rebase` (including `-i`, `--autosquash`, `--exec`, `--root`, `--update-refs`, `--rebase-merges`, `--skip`, `--edit-todo`), `cherry-pick`, `revert`, conflict-resolution `add`/`rm`/`commit`, and Git-compatible `rerere` (`.git/rr-cache/`) |
| Beyond-Git stacked workflows | Implemented | Native offline (`PATH=""`) `absorb` (`--and-rebase`, `--all`, `--base`), `restack` (zero custom refs via oplog/reflog provenance, `--continue`/`--abort`, linked-worktree guard), `split`, and `squash` (`--into`, `--update-refs`), all with `--dry-run`, `--json`, and single-step `git2 undo` |
| Reflogs, signing & hooks | Implemented | Git reflog writes under `core.logAllRefUpdates`; GPG/SSH signing (`-S`, `tag -s/-u`, `gpg.format`); opt-in hooks (`git2.runHooks`, `--run-hooks`, `--no-verify`) with pre-hook snapshots |
| Surgical view recovery & archiving | Implemented | `restore --view <id|prefix|tag> -- <path>...`, `diff --view`, `show --view`, `checkpoint -m`, `oplog --path`, read-only `verify`, and SHA-256-verified `sidecar export|import` |
| Machine-readable CLI & tags | Implemented | Versioned `--json` output (`schema_version: 1`, lossless `{utf8, hex}` bytes), named `.git/git2/tags/<name>` checkpoint tags, and structured exit codes (`0`–`6`) |
| Terminal UX | Implemented | Git-compatible ANSI color (`--color`, `color.*`, `--no-color`) and automatic pager (`GIT_PAGER`, `core.pager`, `pager.<cmd>`, `--no-pager`, `-p`), terminal-width diffstats, and quiet closed-pipe exits |
| Global context & aliases | Implemented | `-C`, `-c`, `--git-dir`, `--work-tree`, effective `--no-pager`/`-p`, `GIT_DIR`/`GIT_WORK_TREE`, and safe `[alias]` expansion (shell/leading-option aliases refused) |
| Native daily plumbing | Implemented | `init` (auto-adopt), journaled `rm`/`mv`, strict `checkout` shim, `completion` for 5 shells, and `manpage` generation; release archives ship completions/manpages |
| Rich inspection | Implemented | Editor-driven `commit`/amend/tag (`-F`, `-e`, `--cleanup`), rich `diff`/`show` (renames/copies, name-status, numstat, raw, word diff including color, binary attributes, combined merge diffs), interactive `add -p`/`restore -p`, and native offline (`PATH=""`) `range-diff` |
| Native plumbing, patches & worktree/bisect | Implemented | 12 native offline (`PATH=""`) read-only plumbing commands (`rev-parse`, `merge-base`, `describe`, `check-ignore`, `ls-files`, `grep`, `shortlog`, `blame`, `fsck`, `archive`, `reflog`, `config` reads), lockfile-safe `config` writes, native `apply`/`format-patch`/`am`, native `worktree`/`bisect`, local `submodule` plumbing (`status`/`summary`/`init`/`sync`/local-path `add`/`update`), and `Action::WritePseudoFile` (tag `15`); `ls-remote` and remote-URL `submodule` transport remain delegated |
| Formal verification & fuzzing | Implemented | Verified `#![no_std]` zero-dep `crates/git2-kernel` (`Verus` deductive proofs + `Kani` bounded model checking via `scripts/verify-kernel.sh`), 10 TLC-checked TLA+ protocol specs + 6 end-to-end runtime trace validators (`scripts/verify-tla.sh`), 17 `cargo-fuzz` codec targets (`fuzz/`), deterministic CI smoke tests, and a scheduled instrumented fuzz run |

See the [full roadmap](docs/roadmap.md) (`v0.1` through `v1.1+`) for completed work, upcoming milestones, and exit criteria.

## Why this project exists

Git already has reflogs and recoverable objects, but recovery is fragmented across refs, the index, worktree files, untracked files, and command-specific knowledge. git2’s intended product contract is simpler:

1. Before a supported mutation, capture the complete supported local state.
2. Apply the mutation using Git-compatible objects, refs, and index data.
3. Record the before/after transition in an immutable local operation log.
4. Let the user restore an earlier view without rewriting or deleting that history.

The current build implements all of `v0.1` plus Milestones 11–31: private format-5 packed recovery storage (`FastCDC` + `zstd` chunks alongside loose CAS), crash-recoverable `sidecar migrate` (`4 -> 5`), external-change import, the 4-phase pending-transaction journal (with `WritePseudoFile` tag 15), verified whole-view and surgical path `restore --view`, `recover`, `reset`, `undo`/`redo`, `add` (including `-p`), `rm`, `mv`, `commit`/`commit --amend` (including editor/message-file flows), rich `log`, `branch`, `switch`, strict `checkout`, `tag`, `diff` (and rich formats/`diff --view`), `show` (and `show --view`), native offline `range-diff`, path-scoped `restore` (including `-p`), `clean`, `stash`, `storage`, `gc [--pack]`, `verify`, `sidecar export`/`import`/`migrate`, native undo-safe `repack` & `maintenance`, opt-in Linux `inotify` `watch` daemon (`fsmonitor` + auto-checkpointing), `checkpoint -m --tag`, `oplog` filters (including `--path` and `--kind watch`), machine-readable `--json` schemas with structured exit codes, terminal color and an automatic pager, TLA+ protocol specifications with runtime failpoint trace validation and continuous codec fuzz targets, delegated `merge`/`rebase` (including `-i`)/`cherry-pick`/`revert`, native offline local read-only plumbing + `config` writes + `apply`/`format-patch`/`am` + `worktree`/`bisect`/local `submodule`, delegated `ls-remote` and remote-URL `submodule` transport, M26 reftable/sparse indexes, M27 shallow clones + policy-bounded external clean/smudge/`process` filters (including `git-lfs`) with offline raw-byte recovery, M28 packed CAS + undo-safe native repacking, and M29 `fsmonitor` acceleration + opt-in `git2 watch`. It also provides global `-C`/`-c`/`--git-dir`/`--work-tree` context, environment overrides, safe `[alias]` expansion, native `init`, shell completions, and manpage generation. Delegated `remote`, `clone`, `fetch`, `pull`, and `push` remain the network path. Git reflog writes, GPG/SSH signing, and opt-in client hooks are integrated with native mutations. M16 adds the stat cache and concurrent-Git consistency checks; M18 adds linked worktrees, submodule gitlinks/sparse checkouts, and SHA-256 repositories; M26 adds reftable reference storage and sparse indexes; M27 adds shallow clones and `git2.runFilters` trust-checked filter execution; M28 adds Format 5 FastCDC+zstd CAS packing, `sidecar migrate`, and native `repack`/`maintenance`; M29 adds `statcache` v2 `fsmonitor` acceleration and opt-in `git2 watch`.

## Supported environment

Linux is the tested target. git2 supports non-bare SHA-1 and SHA-256 repositories, linked worktrees and `git init --separate-git-dir` layouts, sparse checkouts (with a regular index or a cone-mode sparse index), reftable reference storage (including linked worktrees), and submodule gitlinks treated as opaque pinned pointers. It still refuses bare repositories, symlinked or unrecognized `.git` entries, non-cone sparse indexes, partial clones, mixed-hash repositories (`extensions.compatObjectFormat`), nested/uninitialized submodules, and mutating commands while a merge/rebase-like operation is in progress. Read-only inspection (`status`, `diff`, `log`, `show`, `branch`/`tag` listing, `oplog`) and `add`/`rm`/`commit` conflict resolution remain available in that state. Native conflict-recoverable patch workflows (`apply --3way`, `am`), `worktree`, `bisect`, local `submodule` plumbing, and delegated history commands manage their own recovery/pending state; a bisect session is supported and native commands keep working during it. A mutation refuses before writing if it would move a branch checked out in another worktree. `git2 submodule add`/`update` recover the superproject only; nested `.git/modules/...` contents are outside recovery views.

Each worktree keeps its own sidecar at `<git_dir>/git2/` — `.git/git2/` for the main worktree and `.git/worktrees/<id>/git2/` for a linked one — while refs and objects resolve through the common dir. Plain **`git worktree remove` deletes that worktree's sidecar**; use `git2 worktree remove`/`prune`, which archive it first (or pass `--discard-recovery`), or export it with `git2 sidecar export <archive>`.

Ignored files and repository-local Git configuration are outside the recovery guarantee, though ignored directories are never removed by restore, undo, reset, switch, or clean. Native reflogs are written by ref mutations and are not captured in recovery views, except that `.git/logs/refs/stash` is captured verbatim as a named view ref entry for stash recovery. The default eligible regular-file limit is 100 MiB; `adopt --max-file-mib` accepts up to 1024 MiB and persists the choice for future imports. New sidecars use format 5 with owner-private permissions, zlib-compressed loose CAS records, and optional `FastCDC` + `zstd` packs/recipes (`packs/` and `recipes/`). Format 4 stores remain readable for explicit migration via `git2 sidecar migrate` and are refused on normal writes until upgraded; Formats 1–3 are refused and left unchanged; see [recovery format](docs/recovery-format.md) before starting a new store.

Eligible regular-file capture and restore are streamed through incremental SHA-256/zlib with bounded memory; retention of Git object payloads during capture still materializes individual objects up to 128 MiB. Recovery data is never pruned automatically: `git2 storage` reports the footprint and `git2 gc` prunes only with an explicit policy, recording an oldest-kept-operation horizon that `oplog` and `undo` honor.

Object retention has its own bounds (128 MiB per Git object payload, 1,000,000 distinct retained objects, pack delta depth 64, and the whole-view limit) and refuses indexes with resolve-undo (REUC) entries; index and tree gitlinks are captured as opaque pointers and retain no submodule objects. Read the [compatibility matrix](docs/compatibility.md) before experimenting.

## Known limitations

- Still experimental: recovery metadata is clone-local, ignored files and repository config are outside the guarantee, and background monitoring is strictly opt-in (`git2 watch`).
- While a merge, rebase, cherry-pick, revert, or `am` is stopped, read-only `status`, `diff`, `log`, `show`, `branch`/`tag` listing, and `oplog` keep working, including Git's unmerged status codes and combined `diff --cc` output. `git2 add` stages resolutions (and `git2 commit` finishes a git2-started merge, cherry-pick, or revert); `git2 rm` removes conflicted paths only when the live bytes are recoverable from an index stage, and otherwise suggests `--cached`. Other mutations stay refused with the next `git2 add` / `--continue` / `--abort` step.
- Native line diffs may choose different but equivalent hunks than Git on large rewrites; `--patience` is refused.
- Interactive patch prompts have no `>`/`<` file navigation, and `P` prints without a pager.
- `!` shell aliases are refused (100% of local commands — including `merge`, `rebase`, `rebase -i`, `cherry-pick`, `revert`, `rerere`, `absorb`, `restack`, `split`, `squash`, `range-diff`, all 12 local plumbing commands, `config` writes, `apply`, `format-patch`, `am`, `worktree`, `bisect`, and local `submodule` plumbing — run natively offline without `git` on `PATH`; only network transport commands `clone`, `fetch`, `pull`, `push`, `ls-remote`, and remote-URL `submodule` transport delegate to installed Git).
- `submodule add`/`update` recover the superproject only; nested repository contents are not captured or rolled back.
- `rebase -i` refuses `--quit` and cannot combine `--json` with interactive todo editing.
- `diff --submodule=diff` is refused, `status.renames=copies` does not detect copies, and `show` takes one revision.
- Partial clones and mixed-hash repositories are refused (shallow clones and trust-bounded external `filter=` drivers / Git LFS are supported as of M27).

See the [compatibility matrix](docs/compatibility.md) for the full list.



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

`checkpoint` explicitly saves the current state of an adopted repository and prints the full 64-hex recovery view ID. A changed state appends one `git2:checkpoint` operation; an unchanged state returns the same view and appends nothing. By default git2 does not monitor ordinary Git in the background (unless opt-in `git2 watch` is running), so a checkpoint captures the state at the moment you run it. Captures retain the Git objects currently reachable from the saved refs, HEAD, and index, and saved views can be previewed with `git2 restore --view <id> --dry-run` and applied with `git2 restore --view <id>`.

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
git2 [-C <path>]... [-c <name>=<value>]... [--git-dir <path>] [--work-tree <path>] [--no-pager | -p|--paginate] <command>
git2 adopt [--max-file-mib <MiB>]
git2 init [-q] [-b|--initial-branch <name>] [--object-format sha1|sha256] [--no-adopt] [<dir>]
git2 checkpoint [-m|--message <label>] [--tag <name> [--force]] [--list-tags] [--delete-tag <name>] [--json]
git2 add [--all] [-p|--patch] [--] [<pathspec>...]
git2 rm [-r] [-f|--force] [--cached] [-n|--dry-run] [-q|--quiet] [--ignore-unmatch] [--] <pathspec>...
git2 mv [-f|--force] [-k] [-n|--dry-run] [-v|--verbose] [--] <source>... <destination>
git2 clean [-n|--dry-run] [-f] [-d] [--] [<pathspec>...]
git2 stash [push [-u|--include-untracked] [-m <msg>]] | list | show [-p] [<stash>] | apply [<stash>] | pop [<stash>] | drop [<stash>]
git2 commit [-m <message>]... [-F <file>] [-e|--edit] [--cleanup <mode>] [--amend] [-S[<keyid>]] [--no-gpg-sign] [--run-hooks] [--no-verify]
git2 log [-n|--max-count <n>] [--all|--branches|--tags|--remotes] [--oneline] [--graph] [--decorate[=<when>]] [--stat] [-p] [--name-only|--name-status] [-M[<n>]] [--author <re>] [--committer <re>] [--grep <re>] [--since <date>] [--until <date>] [--first-parent] [--reverse] [--pretty[=<fmt>]] [--format <fmt>] [--date <mode>] [--color[=<when>]] [--no-color] [<revision>...] [--] [<pathspec>...]
git2 branch [-v] | <name> [<start-point>] | -d|-D <name> | -m [<old>] <new>
git2 switch [--run-hooks] [-c|-C <new-branch>] [-d|--detach] [<target>]
git2 checkout [<branch> | - | -b|-B <new> [<start>] | --detach [<commit>] | [<tree-ish>] -- <pathspec>...]
git2 tag [-l] | <name> [<target>] | (-a|-s|-u <keyid>) [-m <msg>]... [-F <file>] [-e] [--cleanup <mode>] <name> [<target>] | -d <name>
git2 reset [--soft | --mixed | --hard] [<commit>]
git2 undo [--dry-run] [--json]
git2 redo [--dry-run] [--json]
git2 restore --view <id|prefix|tag> [--dry-run] [--json] [-- <path>...]
git2 restore [--staged] [--worktree] [-p|--patch] [-s|--source <rev>] [--dry-run] [--json] [--] <pathspec>...
git2 recover [--status | --rollback] [--json]
git2 status [-z|--nul] [-M|--find-renames[=<n>]] [--json] [--color[=<when>]] [--no-color] [--] [<pathspec>...]
git2 oplog [-n|--max-count <n>] [--oneline] [--kind <kind>] [--since <time>] [--path <pathspec>...] [--json] [--color[=<when>]] [--no-color]
git2 storage [--porcelain | --json]
git2 gc [--dry-run] [--keep-last <N> | --keep-days <days>] [--porcelain | --json]
git2 verify [--json]
git2 sidecar export <archive> | import <archive>
git2 diff [--staged|--cached] [--stat[=<width>]] [--name-only|--name-status|--numstat|--raw] [--shortstat] [--summary] [-M[<n>]] [-C[<n>]] [--no-renames] [-U<n>] [--word-diff[=plain|porcelain|color|none]] [--minimal|--histogram] [-s] [--color[=<when>]] [--no-color] [--json] [<commit> [<commit>]] [--] [<pathspec>...]
git2 diff --view <id|prefix|tag> [<id|prefix|tag>] [<format flags>] [--] [<pathspec>...]
git2 show [<object>] [<format flags>] [--color[=<when>]] [--no-color]
git2 show --view <id|prefix|tag> [<path>] [--json]
git2 range-diff [<git-range-diff args>...]
git2 range-diff --op <operation-id|prefix> [<ref>]
git2 merge [--ff-only | --no-ff] [-m <msg>] [--json] <commit> | --continue | --abort
git2 rebase [--onto <newbase>] [--json] <upstream> [<branch>] | -i [--autosquash] [-x <cmd>]... [--root] [--update-refs] [-r|--rebase-merges[=<mode>]] [--onto <newbase>] [<upstream> [<branch>]] | --continue | --abort | --skip | --edit-todo
git2 cherry-pick [--json] <commit>... | --continue | --abort
git2 revert [--json] <commit>... | --continue | --abort
git2 worktree add [--no-adopt] [<git args>...] <path> [<commit-ish>] | list | remove [-f] [--discard-recovery] <path> | move | prune [--discard-recovery] | lock | unlock
git2 bisect start [--term-old <term>] [--term-new <term>] [--first-parent] [--no-checkout] [<bad> [<good>...]]
git2 bisect good|bad|old|new|skip [<rev>...] | reset [<commit>] | log|terms|visualize|view | replay <logfile> | run <cmd>...
git2 apply [<git-apply args>...]
git2 format-patch [<git-format-patch args>...]
git2 am [<git-am args>...] | --continue | --skip | --abort | --show-current-patch
git2 submodule status|summary|init|sync [<git args>...]
git2 submodule add [<git args>...] <repository> [<path>]
git2 submodule update [<git args>...] [--] [<path>...]
git2 config|rev-parse|reflog|grep|blame|describe|check-ignore|merge-base|ls-files|ls-remote|shortlog|fsck|archive [<args>...]
git2 completion bash|zsh|fish|elvish|powershell
git2 manpage <directory>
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

`git2` owns its local semantics (with zero runtime `git` binary dependency for native local operations, except for opt-in signing programs, hooks, pager/editor, and user `bisect run` test commands). `gix` supplies difficult plumbing such as packed-object reads, index parsing, ignores/path traversal, status machinery, rename detection, revision resolution, and pathspec matching. Native `range-diff`, all 12 local plumbing commands, lockfile-safe `config` writes, native patch workflows (`apply`, `format-patch`, `am`), `worktree`, `bisect`, and local `submodule` plumbing never need `git` on `PATH` (verified by the offline smoke test). Network/remote commands (`clone`, `fetch`, `pull`, `push`, `remote`, `ls-remote`, plus remote-URL `submodule` transport) and multi-step history commands (`merge`, `rebase` including `-i`, `cherry-pick`, `revert`) still delegate to the installed `git` executable via strict argument vectors (`-c protocol.ext.allow=never`, non-interactive editors) while `git2` owns recovery snapshots, `pending/delegated` conflict rollback, `oplog`, and privacy guarantees.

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
