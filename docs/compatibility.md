# Compatibility and limitations

This document distinguishes what the code accepts today from what the project may support later. “Representable” means a low-level codec understands the data; it does not mean repository-level recovery supports it.

## Platform matrix

| Platform | Object debug commands | Repository/recovery commands | Test status |
| --- | --- | --- | --- |
| Linux | Available | Available | Active target |
| macOS | Expected to compile as Unix | Experimental and unverified | Native CI planned in v1.1+ (M36) |
| Windows | Object layer only | Compiled out | Planned in v1.1+ (M36) |

The repository and status modules intentionally use Unix byte-path and permission APIs today.

## Repository matrix

| Repository feature | Current behavior | Rationale / future gate |
| --- | --- | --- |
| SHA-1 objects | Supported | Current Git object implementation; format-5 sidecar preserves the versioned record layouts and adds packed CAS |
| SHA-256 objects | Supported (`git init --object-format=sha256`) | 32-byte/64-hex IDs; versioned v3 view and v2 pending/plan/delegated records |
| Mixed-hash repository (`extensions.compatObjectFormat`) | Refused before any write | Compatibility object format cannot be represented by one view format |
| Non-bare main worktree | Supported | v0.1 target |
| Bare repository | Refused | No worktree recovery semantics |
| Symlinked `.git` entry | Refused | Cannot be resolved safely with descriptor-relative no-follow opens |
| Single worktree | Supported | v0.1 target |
| Linked worktrees | Supported | Per-worktree sidecar at `<git_dir>/git2/`; shared refs/objects from the common dir; a branch checked out in another worktree is never moved |
| Separate Git directory or metadata outside `.git` | Supported | `gitdir:` files and `git init --separate-git-dir` resolve the worktree git dir and common dir |
| Alternate object databases | Refused | Borrowed objects cannot be vouched for locally |
| Shallow clones | Supported | Views record sorted shallow boundary OIDs in `git2-view\0\x05`, stop object retention at shallow grafts (requiring only the graft commits themselves and their trees), and restore `<common_dir>/shallow` through transactional `Action::WriteShallow` (`shallow.lock`) |
| Reftable reference storage (`extensions.refStorage = reftable`) | Supported (SHA-1 and SHA-256), including linked worktrees (each with its own per-worktree stack) | Views store files-shaped ref records in a v4 view that records the backend; ref and reflog writes append reftable tables under `tables.list.lock`, and git2 compacts the stack geometrically after its own writes. Restoring a view across `git refs migrate` is refused |
| Split index | Refused at discovery and again at capture | The raw top-level index is not self-contained; the `link` extension is refused |
| Sparse checkout with a regular index | Supported (cone and non-cone) | Skip-worktree entries stay absent and keep their flags; `.gitmodules`-style tracked content is ordinary |
| Sparse index (`index.sparse=true`, `sdir` entries) | Supported in cone mode; non-cone sparse indexes are refused | Raw index bytes are captured unchanged; commands work on an expanded index and git2 collapses it again on write. Trees named by `sdir` entries are retained with the view |
| Partial/promisor clone | Refused when promisor packs, `remote.*.promisor`, or `extensions.partialClone` are detected | Retention requires every reachable object to be present locally |
| Submodules/gitlinks | Supported as opaque pinned pointers | Index/tree `160000` entries retain no submodule objects; recovery views never read or restore submodule worktrees |
| Submodule management (`git2 submodule`) | Supported natively offline (`PATH=""`) for `status`/`summary`/`init`/`sync` and local-path `add`/`update`; remote-URL `add`/`update` delegates only transport | Superproject mutations are journaled; nested repository contents stay outside views. `foreach`, `deinit`, and `absorbgitdirs` are refused |
| Gitlinks in historical trees reached by retention | Supported | Traversal records the pointer but never follows the submodule commit |
| Nested/uninitialized submodules under the worktree | Refused at capture when not represented by an index gitlink | Not a capturable file tree; a tracked gitlink keeps its directory opaque |
| Index with resolve-undo (REUC) records | Refused at capture | Retention does not model resolve-undo entries |
| Nested repository under the worktree | Refused at capture | Not a capturable file tree, including bare nested repositories |
| Unresolved index conflicts | Supported natively for read-only commands, `add`/`rm`/`commit` conflict resolution, `rerere`, and `git2-view\0\x06` multi-stage conflict views | Multi-stage indexes and allowlisted conflict pseudo-files round-trip through `git2-view\0\x06`, `verify`, `gc`, and `restore --view`; normal clean mutations still refuse unresolved conflicts |
| In-progress merge | Native ORT merge, read-only commands, `git2 add`/`rm`/`commit`, `git2 rerere`, `--continue`, `--abort` work offline (`PATH=""`); other mutations stay refused | `MERGE_HEAD`/`MERGE_MSG`/`MERGE_MODE` written natively in Git's exact format |
| In-progress rebase | Native standard & interactive `rebase -i`, `git2 add`/`rm`/`commit --amend`, `git2 rerere`, `--continue`/`--skip`/`--edit-todo`/`--abort` work offline (`PATH=""`); other mutations stay refused | Standard `.git/rebase-merge/` state files written natively; `--update-refs` publishes all touched refs on completion and rolls back all refs on `--abort` |
| Cherry-pick/revert/sequencer | Native `cherry-pick`/`revert`, `git2 add`/`rm`/`commit`, `git2 rerere`, `--continue`/`--skip`/`--abort` work offline (`PATH=""`); other mutations stay refused | Standard `CHERRY_PICK_HEAD`/`REVERT_HEAD`/`.git/sequencer/` written natively |
| Beyond-Git stacked workflows (`absorb`, `restack`, `split`, `squash`) | Supported natively offline (`PATH=""`) with zero custom ref namespaces | Standard Git commits/refs only; `restack` uses oplog + reflog provenance and refuses branches checked out in another worktree; `git push --mirror` never leaks sidecar state |
| Bisect state | Supported ongoing state | `BISECT_*` files and `refs/bisect/*` are snapshotted (pseudo-state plus view) by `git2 bisect`; native `status`/`commit` etc. keep working mid-session |

Detection is conservative but not yet exhaustive. Unknown extensions or concurrent changes may still surface as lower-level errors. Expanding support requires restore and failure tests, not merely removing a refusal.

Linked worktrees keep independent sidecars, locks, pending journals, and operation logs; shared branches, tags, and objects are resolved through the common directory. Format 5 (and Format 4 after explicit `git2 sidecar migrate`) captures only the current worktree's own `refs/worktree/*`, `refs/bisect/*`, and `refs/rewritten/*`; Formats 1–3 are refused untouched, and unmigrated Format 4 stores refuse normal opens with explicit migration guidance. `git worktree remove` deletes that worktree's sidecar — archive it first with `git2 sidecar export <archive>` (and restore later with `git2 sidecar import <archive>`) if its local views are still needed. A planned ref/HEAD change that would move or delete a branch checked out in another worktree is refused before mutation (`unsupported repository: branch <name> is checked out in another worktree`). Hook paths resolve in the common dir; per-worktree refs and in-progress Git state stay in the worktree git dir.

## Object compatibility

| Object behavior | Status |
| --- | --- |
| Full 40-hex SHA-1 / 64-hex SHA-256 parsing | Implemented; format is explicit at every repository entry point |
| Canonical blob hashing | Implemented and compared with Git |
| Loose object zlib read/write | Implemented with hash verification and atomic write |
| Packed object read | Implemented through `gix`, tested after `git gc` |
| Commit parsing/serialization | Implemented, including byte messages and multiline extra headers |
| Tree parsing/serialization | Implemented, including non-UTF-8 names and gitlink modes |
| Annotated tag-specific model | Implemented (`Tag` parse/serialize, `git2 tag -a -m` with optional GPG/SSH signature, tag peeling) |
| Abbreviated object IDs | Implemented in the shared gix-backed revision resolver: unique prefixes of at least four hex digits, loose and packed, including explicit SHA-256 prefix expansion; ambiguous prefixes are refused. Single-object grammar includes `@`, `^`/`~`, peel/message-search suffixes, `<rev>:<path>`, index, reflog, upstream/push, and date selectors; revision sets include `A..B`, `A...B`, `^A`, `A^@`, `A^!`. Applies to `diff`, `show`, `reset`, `branch`, `tag`, `switch`, and restore sources |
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
| Git object closure reachable from saved refs/HEAD/index | Yes, on adoption, automatic imports, and explicit checkpoints, in the private CAS; gitlink pointers retain no objects | Yes (verified and rehydrated before publishing refs/index) |
| `.git/logs/refs/stash` | Yes, captured verbatim as a named view ref record; every new OID becomes a retention root | Yes, restored as a metadata file through the staged-inode lock discipline; excluded from generic reflog append/remove |
| Skip-worktree flags and gitlink index entries | Yes, in the raw index | Yes, restored verbatim; submodule worktrees are never touched |
| Ignored files | No | No (preserved untouched; obstructing ignored children refuse restore) |
| Deleted tracked path absence | Represented by omission plus captured index | Yes (extra eligible files removed by `restore --view`) |
| Empty directories | No | No (pruned on file removal unless holding kept ignored entries) |
| Git config/hooks/reflogs | No, except `.git/logs/refs/stash` (native ref mutations write reflog lines but do not capture them in views) | No (`undo`/`redo` append new reflog lines rather than rewinding); stash log is restored byte-for-byte |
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
- New format 5 sidecars are owner-private and store loose CAS payloads zlib-compressed alongside optional `FastCDC` + `zstd` packs; format 4 stores require explicit `git2 sidecar migrate`, and formats 1–3 sidecars are refused without migration.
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

External `filter=` clean/smudge/`process` drivers (including `git-lfs filter-process`) are policy-controlled via `git2.runFilters = auto | true | false` (default `auto`): drivers defined in trusted global/system/env/CLI configuration execute on `add` (including `-p`), `switch`, `checkout`, `reset`, `restore [-p] <path>`, `stash`, `diff`, `status`, and `rm` with `%f` POSIX shell quoting, timeout (`git2.filterTimeoutSeconds`, default 30s), and output size limits, while repository-local drivers (`.git/config` or worktree config) are refused before spawning unless overridden with `--run-filters` or global/system/CLI `git2.runFilters = true`. `--no-filters` (`false`) skips optional drivers and refuses `required = true` drivers. Recovery capture, `restore --view`, `undo`, and `redo` never run external filter processes and always persist and restore exact raw bytes offline. Non-UTF-8 `working-tree-encoding` remains refused.

## Concurrency limitations

An advisory lock excludes a second cooperating git2 writer. Ordinary Git does not use this lock, and background monitoring is strictly opt-in (`git2 watch`). Captures now use an incremental worktree scan backed by the owner-private, rebuildable `.git/git2/statcache` v2 (plus optional `fsmonitor` delta acceleration via `<git_dir>/git2/watch.sock`, Git `fsmonitor--daemon/ipc`, or trusted non-local `core.fsmonitor` v2 hooks; disabled with `git2.fsmonitor = false`): unchanged regular/executable files are matched by `(size, mtime sec/ns, ctime sec/ns, dev, ino, mode)` or verified unchanged `fsmonitor` delta state, and their content IDs are reused only when the CAS entry still exists and the mtime whole-second value is strictly older than the cache write time. Corrupt, v1, or unknown-version caches are ignored and rebuilt; `git2.statCache = false` disables reads while a fresh cache is maintained. Ignore/attribute/submodule metadata changes, directory/symlink changes, and monitor overflows always fall back to a verified full scan. Before and after each scan git2 fingerprints HEAD, loose/packed refs, index stat, and the presence and metadata of checked paths (plus a post-capture `fsmonitor` query on accelerated scans). It retries up to three times before refusing with `repository changed during capture; retry`. A foreign `index.lock` / `HEAD.lock` / `packed-refs.lock` / `shallow.lock` / ref `.lock` at capture start refuses before recording a view. When `git2 watch` is active, it yields via non-blocking `try_lock_optional` and `watch.lock` handshaking so interactive commands never fail from watcher contention. Mutations re-verify every touched path and re-capture the whole live view immediately before entering `Applying`. Symlinks are always re-read during capture; a writer privileged enough to change content while preserving every stat field (including ctime) can still defeat reuse, though CAS digest checks protect all reads from corrupt payloads. Under sustained concurrent writes, `checkpoint` may refuse after three retries rather than succeed.

## Known deviations from Git

Collected here so they are not mistaken for bugs. All are deliberate safe subsets of Git behavior:

- **Editor, message files, and cleanup:** `commit`/`commit --amend`/annotated `tag` follow Git's editor resolution (`GIT_EDITOR`, `core.editor`, non-dumb `VISUAL`, `EDITOR`, `vi`), `:`/`true` no-op forms, and `strip`/`whitespace`/`verbatim`/`scissors` cleanup. `-m` is repeatable and `-F -` reads stdin. Empty/comment-only messages abort before mutation. Signed tags no longer require `-m` when an editor supplies the message. Reviewers should not expect Git's exact locale-specific help text in the editor template.
- **Global options and aliases:** `-C`, `-c`, `--git-dir`, `--work-tree`, `--no-pager`, and `-p`/`--paginate` are implemented. Paging follows `pager.<command>`, `GIT_PAGER`, `core.pager`, and `PAGER` for the native paging commands; non-TTY output is never paged unless `-p`/`--paginate` is given. Command-line paths win over `GIT_DIR`/`GIT_WORK_TREE`, and explicit Git-dir/work-tree pairs must agree with the `.git` link. Aliases come from `-c`, repository, then global config; built-ins win, shell aliases (`!`) and expansions starting with a global option are refused, and expansion is capped at 100 names. Alias values use Git's `split_cmdline` quoting. Long-option abbreviations are refused with exit 2 rather than expanded.
- **`checkout`:** strict shim only. It forwards `<branch>`, `-`, `-b`/`-B`, `--detach`, and `[<tree-ish>] -- <pathspec>...` to `switch`/`restore`, and refuses ambiguous branch-vs-path input plus `-p`, `-m`, `--ours`/`--theirs`, `--orphan`, `-f`, `--conflict*`, and `--overlay` with exit 2. It never performs Git's DWIM remote-tracking branch creation. `-q` is accepted and ignored.
- **`init`:** native, but only non-bare repositories. `--bare`, `--template`, `--separate-git-dir`, and `--shared` are refused. Sample hooks are not copied. Reinitialization preserves existing metadata and the sidecar and ignores `-b` with a warning.
- **`rm`/`mv`:** behavior and refusal wording track Git, with explicit recovery guards. `rm` refuses gitlinks without `--cached`, unmerged entries, sparse/skip-worktree paths, special files, and ignored obstructions; `mv` refuses ignored files inside moved directories or an ignored destination overwrite, submodule moves, skip-worktree paths, and nested Git metadata. These are safety subsets, not silent skips. `rm --cached` and index-only `mv` work below a symlinked directory; plain `rm`/`mv` never delete or move through a symlinked parent (Git does), and use Git's `bad source` / `beyond a symbolic link` messages.
- **Pathspecs:** commands taking paths share Git-compatible shell-glob matching, leading-directory literals, `:(top)`/`:/`, `:(exclude)`/`:!`/`:^`, `:(literal)`, `:(glob)`, and `:(icase)`, honoring `GIT_LITERAL_PATHSPECS`. Attribute pathspecs (`:(attr:...)`), empty/NUL arguments, paths escaping the worktree, and literal `.git` metadata paths are refused. `git2 log` accepts revisions, revision sets, and pathspecs; it supports the documented flag subset rather than Git's full history-filtering surface.
- **Diff/show:** rename/copy detection, name-only/name-status, numstat, raw, summary/shortstat, word diff (plain/porcelain/color), unified context, minimal/histogram algorithms, binary attributes, terminal-width diffstats, ANSI color, and merge combined `--cc` diffs are supported. `--patience` and `--diff-algorithm=patience` are refused because the bundled engine does not implement them. `--stat` uses the terminal width (or `COLUMNS`) unless `--stat=<width>` is given. `git2 show` prints Git's dense combined diff for merges by default, with `-m`, `--first-parent`, `--cc`, and `-s` matching Git. `git2 show` takes pathspecs but only one revision. Submodule changes render as Git's `Subproject commit <oid>[-dirty]` (`--submodule=short|log`, `diff.submodule`); `--submodule=diff` is refused. `--json` remains `diff --stat` and `show --view` only. Line diffs may choose different but equivalent hunks than Git on large rewrites.
- **Status:** only HEAD→index renames are detected, no copy detection; without `-M` config-driven `status.renames`/`diff.renames` do not enable renames; index→worktree and intent-to-add rename cases are not reproduced (Git shows ` D` + `??` for ordinary worktree renames). Non-rename plain paths are quoted with Git's C-style rules as of M14. `--color`/`--no-color` color the two-column output; `-z` and `--json` never do. Plain `status` prints Git's long format; `-s`, `--porcelain[=v1|v2]`, `-b`, `--ignored[=traditional|matching]`, `-u<mode>`, and the `status.*` configuration (`short`, `branch`, `renames`, `showUntrackedFiles`, `relativePaths`) follow Git. `status.renames=copies` enables renames but not copy detection.
- **Color and pager:** ANSI output matches `git --color=always` for the supported native formats, but only the documented `color.*`, `log.graphColors`, and `git2.oplog.color.*` slots are consulted. The pager covers `diff`, `log`, `show`, `oplog`, `grep`, `blame`, `shortlog`, `reflog`, and `range-diff` (plus `status` when `pager.status` enables it); other commands never page. `NO_COLOR` is not special-cased.
- **Log:** `git2 log` supports the documented flags and formats, not Git's complete history-filtering surface (`--cherry-pick`, `--ancestry-path`, `--boundary`, notes, and signature display are absent). `log -g` is native for files and reftable repositories; `@{push}` and `mailmap.file`/`mailmap.blob` are not supported. `log --name-status` is within about 2x of Git on real histories and up to about 4x on adversarial deeply nested synthetic trees. Line diffs and `--graph` follow the shared engine, so equivalent-but-different hunk choices on large rewrites can change `-p`/`--stat` in the same way as `diff`.
- **Interactive patch mode:** `add -p`/`restore -p` implement line-by-line `y`/`n`/`q`/`a`/`d`/`s`/`e`/`p`/`P`/`?` prompts plus Git's `j`/`J`/`k`/`K`/`g`/`/` navigation; `>`/`<` file navigation is not implemented and `P` does not start a pager. A selected session is one journaled operation, so the index and worktree are captured and restored together. Prompts are colored only on a terminal and patch mode never pages.
- **Submodule:** `status`/`summary` are read-only passthroughs and `init`/`sync` write `.git/config` outside recovery. `add`/`update` record only the superproject; nested `.git/modules/...` and checked-out submodule files are not captured or rolled back. `add` only creates a submodule path from nothing (an existing path is refused) and reuses an existing module directory only with `--force`. `update` refuses dirty targeted submodules and `ext::` URLs. `foreach`, `deinit`, and `absorbgitdirs` are refused.
- **Interactive rebase:** `rebase -i` delegates todo execution to installed Git. `--quit` is refused, and `--json` cannot be combined with `-i` or `--edit-todo`. A conflict exits 1, an `edit`/`break` stop exits 0, and `--abort` restores the pre-rebase view including untracked files without running `git rebase --abort`.
- **Clean:** nested repositories, special files, and oversized eligible files are refused wholesale rather than skipped; empty untracked directories removed by `-d` are not recreated by `undo`; `core.quotePath=false` is not honored; running from a wholly untracked CWD with `-d` is refused; `-x`/`-X` are unknown flags (ignored files are never removed). Empty and populated ignored directories, explicitly named ignored directories, and untracked parents containing ignored entries are kept, matching `git clean -fd`.
- **Stash:** `apply`/`pop --index` restore the stashed index and refuse before mutation where Git would refuse (git2 refuses a dirty index before touching it; Git refuses after a partial rewrite); `<stash>` is limited to `stash@{N}`, `refs/stash@{N}`, or `N`; complex rename/tree-level merges are refused rather than resolved; `-u` covers non-ignored untracked files only. Gitlink-only changes are a no-op, like Git. Dropping a stash rewrites the following reflog entry the way `git reflog delete --rewrite --updateref` does.
- **Stat cache / concurrency:** the cache stores regular/executable files only and compares full stat including ctime and mode, so chmod/touch forces a re-hash; same-second files are always re-hashed on coarse filesystems. Re-verification before `Applying` adds one extra warm-cache scan. Truncating a torn reflog tail is a bounded destructive repair of the trailing unterminated fragment; an ordinary Git append in that narrow window could be lost. Foreign-lock refusal is scoped to capture-only flows; mutations with a durable pending plan keep the journal's staged-inode lock attribution so `recover --rollback` still works.
- **Submodules & sparse checkout:** gitlinks are opaque pinned `160000` pointers; `status`, `diff`, and `show` report a submodule's new commits and dirty content like Git (including reftable submodules), and switching away from a commit with a gitlink while its populated directory remains is refused with the nested-repository message. Restoring a view pins the gitlink commit but does not check out the submodule. Skip-worktree paths must stay absent; sparse-cone membership uses gix pattern matching and exotic non-cone patterns are refused rather than guessed; `git2 add` has no `--sparse`.
- **Linked worktrees:** `core.worktree` overrides are accepted only when Git resolves them consistently with discovery; symlinked `.git` entries are refused. Hooks resolve in the common dir but hook execution from a linked worktree is not separately exercised. Plain `git worktree remove` deletes the worktree's sidecar; `git2 worktree remove`/`prune` archive it first (or take `--discard-recovery`).
- **Range-diff:** native offline (`PATH=""`, no `git` binary required); `--op` resolves the operation from the before/after views and compares `before...after` directly from retained/local objects. Ref/tag ambiguity, absent refs, unchanged tips, detached-default refs, and program/network arguments are refused.
- **Patches:** native offline (`PATH=""`); `apply --check/--stat/--numstat/--summary` are read-only and need no adoption; clean mutating `apply` runs in the 4-phase `pending/active` journal, `--3way` conflicts stage unmerged entries in `pending/delegated` and have no `--continue` (use `recover`/`recover --rollback`), and `--reject`/`--unidiff-zero`/`--unsafe-paths` remain refused. `format-patch` is native read-only and its output files are ordinary untracked content. `am` runs natively (`pending/delegated`, updating `.git/rebase-apply/`), refuses `--quit` and `-i`/`--interactive`, keeps the original record on `--continue`/`--skip`, and `--abort` is git2 rollback.
- **Worktree/bisect/plumbing:** `worktree` (`add`/`list`/`remove`/`move`/`prune`/`lock`/`unlock`, with sidecar archiving and reftable stacks), `bisect` (`start`/marks/`skip`/`reset`/`replay`/`run`/`log`/`terms`/`visualize`/`view`, spawning only the caller's test command in `bisect run`), and local `submodule` plumbing (`status`/`summary`/`init`/`sync`/local-path `add` & `update`) run natively offline (`PATH=""`). All 12 local plumbing commands (`rev-parse`, `merge-base`, `describe`, `check-ignore`, `ls-files`, `grep`, `shortlog`, `blame`, `fsck`, `archive`, `reflog`, `config` reads + lockfile-safe `config` writes) also run natively offline (`PATH=""`), leaving only `ls-remote` and remote-URL `submodule` transport network-delegated; `config` writes and `submodule init`/`sync` remain outside recovery views and not undoable, and `archive`/pager/editor forms are ordinary external side effects.
- **SHA-256:** full IDs print as 64 hex and abbreviations stay at 7 characters; `extensions.compatObjectFormat` is refused. `Commit::parse` / `Tag::parse` still infer ID width from hex length in a few internal paths, though every repository-driven entry point uses the explicit object format.
- **Delegated rollback:** `rr-cache/` is always preserved. `--abort` refuses when a nested repository appeared during the stop (Git's abort succeeds and keeps it) and follows Git's `reset --merge` outcomes for files that were untracked before the operation. Crash rollback removes a directory created by a killed `worktree add`/`submodule add` only when it is provably the command's own; otherwise it refuses and names the path. If someone recreates a worktree at the same path on the same commit between the crash and the rollback, git2 cannot tell it apart from the command's own.
- **Path restore:** worktree-only restores refresh raw index stat cache data (dropping extensions) for rewritten paths, though staged entries/modes/OIDs are unchanged and `undo` restores exact index bytes; untracked files colliding with a source-driven file↔directory swap are refused; `--dry-run` computes an in-memory target view instead of persisting a preview. Surgical `restore --view <id> -- <path>...` restores only files matching `<path>` in the source view (leaving newer sibling files in a directory untouched, and keeping index/`HEAD`/refs unchanged).
- **Commit amend:** Git's default `i18n.commitEncoding` transcodes a non-UTF-8 message and drops `encoding` on `--no-edit`; git2 preserves the raw bytes and header instead. Plain `git gc` repacks refs into `packed-refs` (imported as `external-git`), which blocks `undo` by existing design; use `git2 repack` or `git2 maintenance` for undo-safe repacking and sidecar compaction.
- **Recoveries & inspection:** abbreviated recovery IDs require 8–64 hex characters; full IDs are not checked for existence at parse time; `--oneline` emits four fields plus optional ` # <message>` (and kinds containing spaces occupy extra whitespace tokens); summaries compare raw index IDs so a stat-only refresh can show `index changed` even when `undo` ignores it; `-n 0` prints nothing. `git2 diff --view` and `git2 show --view` read captured bytes directly from `.git/git2/` without acquiring the advisory lock or running external textconv/diff drivers. `git2 checkpoint -m <label>` always records a new labeled operation even when the state has not changed. Named checkpoint tags reject `8..=64` hex strings to stay unambiguous with `--view` IDs; `--json` (`schema_version: 1`) encodes byte-oriented fields as `{"utf8": string|null, "hex": "..."}` and remains pre-1.0 experimental (`--json` on `diff` requires `--stat`; `--json` on `show` requires `--view`).
- **Reflogs:** no-op `git2 switch <current-branch>` appends no `checkout: moving from x to x`; non-commit mutations use a fallback identity `git2 <git2@localhost>`; reconciliation completes any unterminated fragment that prefixes the planned line and truncates other torn tails back to the last newline (no fixed prefix-length heuristic); reflogs are append-only and never rewound. `.git/logs/refs/stash` is captured verbatim as a named view ref entry, and undo/redo exclude it (and `refs/stash`) from generic reflog append/remove logic so the list is restored byte-for-byte.
- **Signing:** `gpg.format=x509`, literal SSH `key::` keys, and `gpg.ssh.defaultKeyCommand` are refused; OpenPGP signing requires a working `gpg` signer that reports `SIG_CREATED`; signer output is buffered in memory.
- **Hooks:** `--no-verify` skips all commit hooks; no hook timeout (a hook can block the command); `core.hooksPath` relative paths resolve against the worktree root; post-hook snapshots (`git2:pre-hook`, `git2:hooks`) are undoable.
- **Delegated history:** conflicts exit 1; commit ranges skip the preflight `rev-parse ^{commit}` check and are validated by Git; revision arguments must be UTF-8 (conflicting file paths are captured as raw bytes).
- **GC:** deletion verification decompresses and digests every record, so collection is O(sidecar size); retained-object bytes overlap `cas_bytes` and are reported as a subset; `--dry-run` takes no lock, so its numbers are a point-in-time read.

## Known alpha risks

- Retention saves only the Git object closure available at capture time, and ordinary Git can still prune objects that were never captured.
- This is not a streaming *backup* tool: Git object payloads are still buffered during capture. Incremental scans and bounded-retry consistency checks reduce exposure to concurrent writes but do not replace a backup.
- `stash`, the expanded repository formats (linked worktrees, gitlinks/sparse, SHA-256), native M30/M31 plumbing/patches/worktree/bisect/local-submodule commands, and the delegated M24/M25 history commands are implemented with the limitations listed above. Color/pager, rich `log`, `add -p`/`restore -p`, `submodule add`/`update`, and `rebase -i` are implemented; their deviations are listed under [Known deviations from Git](#known-deviations-from-git).
- By default git2 does not monitor ordinary Git in the background unless the user explicitly runs opt-in `git2 watch`. Without a watcher, outside changes are imported only when `status`, `oplog`, `checkpoint`, `restore`, `reset`, `undo`, `redo`, `add`, `rm`, `mv`, `commit`, `clean`, `stash`, `branch`, `switch`, `tag`, patch/worktree/bisect/delegated-history commands, `fetch`, `pull`, `push`, or mutating `remote` (`remove`/`rename`) runs, and a checkpoint is a capture rather than a backup.
- Ordinary Git can race capture despite the git2 advisory lock; the stat cache and multi-phase fingerprints detect drift and retry up to three times, but a sustained writer makes the command refuse rather than succeed.
- Recovery-store sync errors are reported and process crash failpoints are tested across every transaction phase, though hardware power-loss testing is not yet implemented.
- Object-not-found classification in packed fallback relies partly on dependency error text and needs a typed error path.

These risks are reasons for the repository-wide experimental warning, not merely documentation caveats.

## Networking

`clone`, `fetch`, `pull`, `push`, `remote`, `ls-remote`, and remote-URL `submodule add`/`update` transport are implemented by delegating transport, authentication, and protocol handling to the installed `git` executable via strict argument vectors (`-c protocol.ext.allow=never` and `--` separators; ADR D013). The same strict-argv policy covers remaining delegated M32 history commands (`merge`, `rebase` including `-i`, `cherry-pick`, `revert`). Native `range-diff`, all 12 local plumbing commands, lockfile-safe `config` writes, native patch workflows (`apply`, `format-patch`, `am`), `worktree`, `bisect`, and local `submodule` plumbing require zero `git` executable at runtime (`PATH=""` verified). `git2` retains local recovery ownership:

- all local commands remain 100% independent of installed `git` (verified with `PATH=""`); only explicitly requested signing programs and opt-in hooks run other executables;
- delegated history commands (`merge`, `rebase`, `cherry-pick`, `revert`) use the same strict-argv runner and `pending/delegated` wrapper; a conflict exits 1 and leaves the record active for `--continue` / `--abort` or `recover`;
- `.git/git2/` recovery metadata and staged-only objects never leave the clone via `push` or `git push --mirror`, and `refs/git2/*` refspecs are blocked;
- `clone` auto-adopts supported repositories (`--no-adopt` opts out); `fetch` and `pull` capture pre-operation views in `pending/delegated` so even conflicted `pull --merge` / `--rebase` states can roll back cleanly via `git2 recover --rollback` (while manual Git conflict resolution strips optional `REUC` index extensions during `git2 recover`);
- `remote` configuration lives in `.git/config` outside recovery views, though `remote remove`/`rename` record local tracking-ref updates in `oplog`;
- `git2:push` entries are explicitly refused by `git2 undo`.
