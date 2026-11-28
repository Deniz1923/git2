# Compatibility and limitations

This document distinguishes what the code accepts today from what the project may support later. “Representable” means a low-level codec understands the data; it does not mean repository-level recovery supports it.

## Platform matrix

| Platform | Object debug commands | Repository/recovery commands | Test status |
| --- | --- | --- | --- |
| Linux | Available | Available | Active target |
| macOS | Expected to compile as Unix | Experimental and unverified | Native CI planned in v0.5 |
| Windows | Object layer only | Compiled out | Planned in v0.5 |

The repository and status modules intentionally use Unix byte-path and permission APIs today.

## Repository matrix

| Repository feature | Current behavior | Rationale / future gate |
| --- | --- | --- |
| SHA-1 objects | Supported | Current Git object implementation |
| SHA-256 objects | Refused | Object ID and tree encoding work required |
| Non-bare main worktree | Supported | v0.1 target |
| Bare repository | Refused | No worktree recovery semantics |
| Single worktree | Supported | v0.1 target |
| Linked worktrees | Refused | Shared refs/common-dir transaction design required |
| Separate Git directory or metadata outside `.git` | Refused | Git metadata must live in the worktree's own real `.git` directory |
| Alternate object databases | Refused | Borrowed objects cannot be vouched for locally |
| Shallow clones | Refused | `shallow` file detected; borrowed history breaks complete capture |
| Reftable reference storage | Refused | Only file-backed loose and packed refs are captured |
| Split index | Refused at discovery and again at capture | The raw top-level index is not self-contained; the `link` extension is refused |
| Sparse index/checkout | Refused at discovery and again at capture | Sparse markers, `SKIP_WORKTREE` flags, or `core.sparseCheckout` config detected |
| Partial/promisor clone | Refused when promisor packs, `remote.*.promisor`, or `extensions.partialClone` config are detected | Missing objects violate complete local capture assumptions |
| Submodules/gitlinks | Refused at repository level | Nested repository state not captured |
| Gitlinks in historical trees reached by retention | Refused at capture | Reachability traversal refuses submodule-linked trees |
| Index with resolve-undo (REUC) records | Refused at capture | Retention does not model resolve-undo entries |
| Nested repository under the worktree | Refused at capture | Not a capturable file tree, including bare nested repositories |
| Unresolved index conflicts | Refused | Multi-stage index restoration not implemented |
| In-progress merge | Refused for native mutations; managed by `git2 merge` | `MERGE_HEAD` detected; delegated commands require no foreign operation and use `pending/delegated` with `--continue`/`--abort` |
| In-progress rebase | Refused for native mutations; managed by `git2 rebase` | `rebase-apply`/`rebase-merge` detected; delegated wrapper owns conflict state |
| Cherry-pick/revert/sequencer | Refused for native mutations; managed by `git2 cherry-pick` / `git2 revert` | Operation state files detected; delegated wrapper owns conflict state |
| Bisect state | Refused when `BISECT_LOG` exists | Not in v0.1 scope |

Detection is conservative but not yet exhaustive. Unknown extensions or concurrent changes may still surface as lower-level errors. Expanding support requires restore and failure tests, not merely removing a refusal.

## Object compatibility

| Object behavior | Status |
| --- | --- |
| Full 40-hex SHA-1 parsing | Implemented |
| Canonical blob hashing | Implemented and compared with Git |
| Loose object zlib read/write | Implemented with hash verification and atomic write |
| Packed object read | Implemented through `gix`, tested after `git gc` |
| Commit parsing/serialization | Implemented, including byte messages and multiline extra headers |
| Tree parsing/serialization | Implemented, including non-UTF-8 names and gitlink modes |
| Annotated tag-specific model | Implemented (`Tag` parse/serialize, `git2 tag -a -m` with optional GPG/SSH signature, tag peeling) |
| Abbreviated object IDs | Implemented in the shared revision resolver: unique prefixes of at least four hex digits, loose and packed; ambiguous prefixes are refused. Applies to `diff`, `show`, `reset`, `branch`, `tag`, `switch`, and restore sources |
| Object writes | `git2 add` writes staged loose blobs via `.git/index.lock`; `git2 commit` (including `--amend`) writes trees, commit objects, and refs/HEAD; `git2 tag -a`/`-s` persists annotated tag objects; `git2 restore`/`recover`/`undo`/`redo` rehydrate retained objects; `diff`/`show`/`debug hash-object` stay read-only |
| Retained object closure | Implemented for refs/HEAD/index roots with tag/commit/tree traversal; writes no public refs or objects |

## Captured state

| State | Captured | Restorable today |
| --- | --- | --- |
| Raw HEAD | Yes | Yes (`restore --view`) |
| Loose refs under `refs/` | Yes | Yes (`restore --view`, including D/F swaps) |
| Raw `packed-refs` | Yes | Yes (`restore --view`) |
| Raw index | Yes, checksum-verified with a size-bounded decode and semantic validation at capture too | Yes (`restore --view`) |
| Present tracked regular files | Yes, with the on-disk mode | Yes (`restore --view`) |
| Present tracked executable files | Yes, with the on-disk mode even when the index disagrees | Yes (`restore --view`) |
| Present tracked symlinks | Yes, as the raw target without dereference | Yes (`restore --view`) |
| Non-ignored untracked files | Yes, through a checked walk that never applies filters | Yes (`restore --view`) |
| Git object closure reachable from saved refs/HEAD/index | Yes, on adoption, automatic imports, and explicit checkpoints, in the private CAS | Yes (verified and rehydrated before publishing refs/index) |
| Ignored files | No | No (preserved untouched; obstructing ignored children refuse restore) |
| Deleted tracked path absence | Represented by omission plus captured index | Yes (extra eligible files removed by `restore --view`) |
| Empty directories | No | No (pruned on file removal unless holding kept ignored entries) |
| Git config/hooks/reflogs | No (reflog lines are written by native ref mutations but not captured in views) | No (`undo`/`redo` append new reflog lines rather than rewinding) |
| File ownership/ACL/xattrs/timestamps | No | No |

Captured file kinds follow the worktree, never the index: a staged executable whose
execute bit is cleared on disk is captured as a regular file. Reads are descriptor-relative
from one open worktree root: on Linux, parent directories are opened `O_PATH` for
traversal only, so searchable-but-unreadable directories remain usable; parent components
are opened without following symlinks (a symlinked parent is refused, and a regular
ancestor is deliberately kept an access error rather than being recast as an absent
path), symlink leaves are read with `readlinkat` and never opened, and only regular files
are ever opened, non-blocking, with reads bounded by the configured limit at read time and
re-checked for size drift so a file that changes size mid-read fails instead of being
persisted as a truncated prefix. Refusals happen before the recovery sidecar is created,
and the index semantics validated at discovery are validated again on the bytes captured.

## Size and storage limits

- Default maximum eligible regular-file size: 100 MiB.
- `git2 adopt --max-file-mib N` sets a persisted limit of up to 1024 MiB; automatic imports use the same limit.
- A baseline containing at least 5 GiB produces a warning.
- Index capture verifies nonzero raw checksums (Git can explicitly omit the checksum) and bounds decode allocations by four times the index's own size.
- Recovery fields are bounded to 16 MiB when decoding.
- Record counts are bounded to 10,000,000 when decoding.
- Whole recovery views are bounded to 64 MiB, operations to 1 MiB, and CAS payloads to 1 GiB.
- Each retained Git object payload is bounded to 128 MiB; packed delta chains are limited to depth 64 with a 128 MiB aggregate inflated-instruction budget. Decoding can also use two object-sized working buffers.
- Retention keeps at most 1,000,000 distinct Git objects, further bounded by the 64 MiB whole-view limit.
- New format 3 sidecars are owner-private and store CAS payloads zlib-compressed; format 1 and format 2 sidecars are refused without migration.
- There is no automatic garbage collection or pruning. `git2 storage` reports the footprint and `git2 gc` prunes only under an explicit `--keep-last`/`--keep-days` policy; a successful collection publishes `.git/git2/horizon`, which `oplog`/`undo`/`redo` honor.
- Eligible regular-file capture, restore, and rehydration stream through incremental SHA-256/zlib with bounded memory (a 512 MiB file test asserts < 128 MiB resident set). Retention of Git object payloads during *capture* still materializes individual objects up to 128 MiB.
- A file that changes size, inode, or mtime between classification and streaming capture is refused instead of being stored as torn content.

The configurable file limit is a safety valve, not a claim of efficient large-file support.

## Path and content behavior

Unix paths and Git path data are treated as bytes. `git2 status -z` is the safe interface for names containing newlines or invalid UTF-8. The default newline-delimited `status` form now applies Git's full C-style quoting to every path field (spaces, tabs, newlines, control bytes, `"`, `\`, and bytes ≥ 0x80), so it is human-readable; use `-z` for byte-exact scripting. Rename output uses `source -> destination` with the same quoting, and `-z` writes `destination\0source\0`.

Captured filesystem entries may be regular, executable, or symlink. Directories and special files such as devices, sockets, and FIFOs are rejected when encountered as eligible entries, and a symlinked parent directory is rejected rather than followed.

## Filters, attributes, and ignores

Eligible-untracked enumeration uses a checked `gix` directory walk that applies repository
ignore rules and classifies nested repositories and special entries, but never runs
tracked-file content conversion or configured executable filters. Ignored files are
deliberately excluded from the v0.1 guarantee; ignored nested repositories and special
entries stay outside it too.

`git2 add` applies built-in `.gitattributes`, `core.autocrlf`, `core.eol`, and ignore/literal path rules via `gix` and refuses active external `filter=` clean/process drivers and non-UTF-8 `working-tree-encoding`. Similarly, `git2 reset --hard` and `git2 switch` apply built-in checkout EOL conversion via `gix` and refuse active external smudge/process filters.

## Concurrency limitations

An advisory lock excludes a second cooperating git2 writer. Ordinary Git does not use this lock. There is no background monitor. The stat-cached incremental worktree scan and the multi-phase consistency/retry protocol for concurrent ordinary-Git activity planned in Milestone 16 are **not merged**; a file that changes size, inode, or mtime during streaming capture is refused, but same-size edits with restored mtimes are not detected a second time.

## Known deviations from Git

Collected here so they are not mistaken for bugs. All are deliberate safe subsets of Git behavior:

- **No editor support:** `commit` requires `-m` (or `--no-edit` with `--amend`); signed annotated tags require `-m`.
- **Diff/show:** merge commits show header/message only, with no combined diff; no rename/copy detection, color, pager, or external diff/textconv drivers; binary means NUL in the first 8000 bytes (`*.bin -diff` attributes are not honored); `--stat` always uses width 80 and ignores `COLUMNS`; randomized patch placement is validated with `git apply --check` rather than byte equality.
- **Status:** only HEAD→index renames are detected, no copy detection; without `-M` config-driven `status.renames`/`diff.renames` do not enable renames; index→worktree and intent-to-add rename cases are not reproduced (Git shows ` D` + `??` for ordinary worktree renames). Non-rename plain paths are quoted with Git's C-style rules as of M14.
- **Clean:** nested repositories, special files, and oversized eligible files are refused wholesale rather than skipped; empty untracked directories removed by `-d` are not recreated by `undo`; `core.quotePath=false` is not honored; running from a wholly untracked CWD with `-d` is refused; `-x`/`-X` are unknown flags (ignored files are never removed).
- **Path restore:** worktree-only restores refresh raw index stat cache data (dropping extensions) for rewritten paths, though staged entries/modes/OIDs are unchanged and `undo` restores exact index bytes; untracked files colliding with a source-driven file↔directory swap are refused; `--dry-run` computes an in-memory target view instead of persisting a preview.
- **Commit amend:** Git's default `i18n.commitEncoding` transcodes a non-UTF-8 message and drops `encoding` on `--no-edit`; git2 preserves the raw bytes and header instead. Plain `git gc` repacks refs into `packed-refs` (imported as `external-git`), which blocks `undo` by existing design.
- **Recoveries:** abbreviated recovery IDs require 8–64 hex characters; full IDs are not checked for existence at parse time; `--oneline` emits four fields but kinds containing spaces occupy extra whitespace tokens; summaries compare raw index IDs so a stat-only refresh can show `index changed` even when `undo` ignores it; `-n 0` prints nothing.
- **Reflogs:** no-op `git2 switch <current-branch>` appends no `checkout: moving from x to x`; non-commit mutations use a fallback identity `git2 <git2@localhost>`; partial-line replay uses an 81-byte prefix heuristic; reflogs are append-only and never rewound.
- **Signing:** `gpg.format=x509`, literal SSH `key::` keys, and `gpg.ssh.defaultKeyCommand` are refused; OpenPGP signing requires a working `gpg` signer that reports `SIG_CREATED`; signer output is buffered in memory.
- **Hooks:** `--no-verify` skips all commit hooks; no hook timeout (a hook can block the command); `core.hooksPath` relative paths resolve against the worktree root; post-hook snapshots (`git2:pre-hook`, `git2:hooks`) are undoable.
- **Delegated history:** conflicts exit 1; commit ranges skip the preflight `rev-parse ^{commit}` check and are validated by Git; revision arguments must be UTF-8 (conflicting file paths are captured as raw bytes).
- **GC:** deletion verification decompresses and digests every record, so collection is O(sidecar size); retained-object bytes overlap `cas_bytes` and are reported as a subset; `--dry-run` takes no lock, so its numbers are a point-in-time read.

## Known alpha risks

- Retention saves only the Git object closure available at capture time, and ordinary Git can still prune objects that were never captured.
- This is not a streaming *backup* tool: Git object payloads are still buffered during capture, and no stat-cache/concurrent-Git consistency protocol is merged.
- There is no editor flow, and `stash` (M13) plus expanded repository formats (M18) are not merged.
- git2 does not monitor ordinary Git in the background. Outside changes are imported only when `status`, `oplog`, `checkpoint`, `restore`, `reset`, `undo`, `redo`, `add`, `commit`, `clean`, `branch`, `switch`, `tag`, delegated history commands, `fetch`, `pull`, `push`, or mutating `remote` (`remove`/`rename`) runs, and a checkpoint is a capture rather than a backup.
- Ordinary Git can race capture despite the git2 advisory lock.
- Recovery-store sync errors are reported and process crash failpoints are tested across every transaction phase, though hardware power-loss testing is not yet implemented.
- Object-not-found classification in packed fallback relies partly on dependency error text and needs a typed error path.

These risks are reasons for the repository-wide experimental warning, not merely documentation caveats.

## Networking

`clone`, `fetch`, `pull`, `push`, and `remote` are implemented by delegating transport, authentication, and protocol handling to the installed `git` executable via strict argument vectors (`-c protocol.ext.allow=never` and `--` separators; ADR D013). `git2` retains local recovery ownership:

- all local commands remain 100% independent of installed `git` (verified with `PATH=""`); only explicitly requested signing programs and opt-in hooks run other executables;
- delegated history commands (`merge`, `rebase`, `cherry-pick`, `revert`) use the same strict-argv runner and `pending/delegated` wrapper; a conflict exits 1 and leaves the record active for `--continue` / `--abort` or `recover`;
- `.git/git2/` recovery metadata and staged-only objects never leave the clone via `push` or `git push --mirror`, and `refs/git2/*` refspecs are blocked;
- `clone` auto-adopts supported repositories (`--no-adopt` opts out); `fetch` and `pull` capture pre-operation views in `pending/delegated` so even conflicted `pull --merge` / `--rebase` states can roll back cleanly via `git2 recover --rollback` (while manual Git conflict resolution strips optional `REUC` index extensions during `git2 recover`);
- `remote` configuration lives in `.git/config` outside recovery views, though `remote remove`/`rename` record local tracking-ref updates in `oplog`;
- `git2:push` entries are explicitly refused by `git2 undo`.
