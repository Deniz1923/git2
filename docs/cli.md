# CLI reference

The current binary exposes only implemented commands. Planned commands are documented in the roadmap, not accepted as no-op placeholders.

## Global behavior

```text
git2 <COMMAND>
git2 --help
git2 --version
```

Errors are written to standard error (or stdout as structured JSON when `--json` is passed) and return a structured non-zero exit status. Successful data/output is written to standard output. Repository discovery starts at the current directory and walks upward.

### Global options

```text
git2 [-C <path>]... [-c <name>=<value>]... [--git-dir <path>] [--work-tree <path>]
     [--no-pager | -p|--paginate] <command> ...
```

- `-C <path>` changes the process directory before dispatch, like `git -C`. It may be repeated; each value is relative to the previous one. An empty value is a no-op. A missing directory refuses with `cannot change to '<path>'` before any repository work.
- `-c <name>=<value>` adds a configuration override. `-c <name>` means `name=true`; an empty name is refused (`empty configuration name in -c`) before any sidecar or repository write. Later occurrences win, and the overrides apply to repository discovery/`gix` reads, native identity/reflog/hook decisions, and delegated `git` children.
- `--git-dir <path>` and `--work-tree <path>` select explicit Git metadata and working-tree paths. Command-line values win over `GIT_DIR` and `GIT_WORK_TREE`. When both are given they must agree with the worktree's `.git` link; when only `--work-tree` is given Git still discovers the repository from the current directory and refuses a worktree that belongs to a different repository.
- `--no-pager` and `-p`/`--paginate` control the automatic pager. `--no-pager` disables it; `-p`/`--paginate` forces it even when stdout is not a terminal. Without either flag, paging follows the per-command rules in [Color and pager](#color-and-pager). Global options must appear before the subcommand, matching Git.
- Global options must appear before the subcommand, matching Git. The command context is also forwarded to delegated `git` children and opt-in hooks. Abbreviated long options are not expanded: an unknown prefix is a usage error (exit 2) before any repository write.

### Color and pager

Native renderers (`diff`, `log`, `show`, `status`, `oplog`, and interactive patches) emit Git-compatible ANSI color. `--color[=auto|always|never]` overrides the decision, `--no-color` disables it, and `--color` without a value means `always`. `auto` (the default) enables color only when stdout is a terminal and `TERM` is not `dumb`. Configuration is read in Git's order: `color.diff`, `color.status`, `color.interactive`, or `color.ui` for the command family, with per-slot overrides (`color.diff.meta`, `color.diff.old`, `color.diff.new`, `color.status.added`, `color.decorate.branch`, `color.interactive.prompt`, `log.graphColors`, and git2's own `git2.oplog.color.id`, `git2.oplog.color.kind`, `git2.oplog.color.summary`, `git2.oplog.color.message`). `--word-diff=color` implies color unless `--no-color` is given. Non-TTY output, `-z`, `--json`, and porcelain-only formats emit no escape bytes. `git2 branch` follows `color.branch` and the `color.branch.*` slots.

The pager is automatic when stdout is a terminal. `diff`, `log`, `show`, and `oplog` page by default; `status` pages only when `pager.status` enables it. Selection follows Git: `pager.<command>` (with `false` disabling and any other value enabling or naming a command), then `GIT_PAGER`, `core.pager`, `PAGER`, and finally `less` (with `LESS=FRX` and `LV=-c` supplied when unset). An empty pager value or `cat` disables paging. `--no-pager` disables it and `-p`/`--paginate` forces it. A pager that quits early or a consumer that closes the pipe exits quietly: status `0` when a pager was used, otherwise `141` (`SIGPIPE`).

### Aliases

An unknown subcommand is resolved through Git's `[alias]` configuration before reporting an error. Values are read from `-c alias.<name>=...` first, then repository config, then the global config. Built-in subcommands always win, so an `[alias] status = log` never shadows `git2 status`.

- Values are split with Git's `split_cmdline` rules (whitespace separators, single quotes literal, double quotes with backslash escapes, unquoted backslash escaping). Trailing arguments on the command line are appended to the expansion.
- Expansions may themselves name aliases; expansion is recursive and refreshes the global context, but a repeated name or more than 100 expansions refuses with `alias loop detected`.
- Shell aliases (`!...`) are refused because they would bypass the recovery journal: `alias '<name>' is a shell alias; git2 does not run shell aliases because they bypass recovery. Use 'git <name>' instead.`
- An expansion whose first token starts with `-` is refused (`starts with a global option`); put global options before the alias name instead.
- Global aliases work outside a repository when the global config or a `-c` override supplies them. A name with no alias reports `git2: '<name>' is not a git2 command. See 'git2 --help'.` and exits 1.

Structured exit codes across `git2`:

| Exit code | Meaning |
| --- | --- |
| `0` | Success (or clean `--dry-run`) |
| `1` | Conflict stop (with active `pending/delegated` conflict state) or general error |
| `2` | CLI argument / usage error |
| `3` | Active pending transaction refused mutation (`PendingTransaction`) |
| `4` | Live state diverged or outside change blocks `undo`/`redo` (`Diverged`) |
| `5` | Sidecar or object corruption, or `git2 verify` found issues (`CorruptRecovery` / `CorruptObject`) |
| `6` | Requested `undo`/`redo` crossed a published `git2 gc` horizon (`HorizonReached`) |

Commands supporting `--json` (`schema_version: 1`, single-line canonical RFC 8259 JSON): `status`, `oplog`, `storage`, `gc`, `recover`, `verify`, `diff --stat` (with or without `--view`), `show --view`, `checkpoint`, `undo`, `redo`, `restore`, `merge`, `rebase`, `cherry-pick`, and `revert`. Every raw byte-oriented field (`path`, `source_path`, `command`, `head`, ref names/values, message labels, conflict paths, file content in `show --view --json`) encodes losslessly as `{"utf8": string | null, "hex": "<lowercase hex>"}`. Failures in `--json` mode emit `{"schema_version":1,"command":"...","ok":false,"error":{"code":"...","exit_code":<n>,"message":"...","recovery_commands":[...]}}` cleanly on stdout (plus `diverged_scopes`, `conflicts`, `tx_id`, or `restore_view` as applicable), with delegated Git stdio captured rather than leaking onto stdout.

The supported repository commands are available on Unix builds. Linux is the tested target. Native local commands (including `range-diff`, all 12 local plumbing commands, `config` writes, `apply`, `format-patch`, `am`, `worktree`, `bisect`, and local `submodule` plumbing) need no installed `git` binary at runtime; network transport (`clone`, `fetch`, `pull`, `push`, `remote`, `ls-remote`, and remote-URL `submodule` transport) and delegated M32 history commands (`merge`, `rebase`, `cherry-pick`, `revert`) do. Opt-in signing programs (`gpg`, `ssh-keygen`), a configured editor, a configured pager, opt-in client hooks, and caller-supplied `bisect run` test commands are the other external programs local commands may run.

Non-bare SHA-1 and SHA-256 repositories are supported, including linked worktrees, `.git` files (`gitdir:` / `commondir`), `git init --separate-git-dir`, sparse checkouts with a regular index, and submodule gitlinks. Sparse indexes, partial/promisor clones, and mixed-hash repositories (`extensions.compatObjectFormat`) are refused before any write. In a linked worktree the private sidecar lives at `<git_dir>/git2/` (`.git/worktrees/<id>/git2/`), shared refs/objects come from the common dir, and any mutation that would move or delete a branch checked out in another worktree is refused. Plain `git worktree remove` deletes that worktree's sidecar; `git2 worktree remove` and `git2 worktree prune` archive it first unless `--discard-recovery` is given.

Native ref mutations write Git reflog entries under `core.logAllRefUpdates = true` (default: `HEAD`, `refs/heads/*`, `refs/remotes/*`, `refs/notes/*`), `always` (all refs, including tags), or `false` (only append to logs that already exist). Reflog identity comes from `GIT_COMMITTER_*` then `user.*`; non-commit mutations use a deterministic `git2 <git2@localhost>` fallback when no identity is configured. Reflogs are append-only history: `undo`, `redo`, and `restore --view` append `git2: undo <12-hex>`, `git2: redo <12-hex>`, or `git2: restore <12-hex-view-id>` lines rather than rewinding earlier ones. Reflog appends are replay-aware: reconciliation skips a line that was already fully written, completes a partial line that prefixes the planned line, and truncates any other unterminated tail back to the last newline before appending. Reflogs are otherwise not part of recovery views; the single exception is `.git/logs/refs/stash`, captured verbatim in views for `git2 stash` recovery.

## Revision syntax

Native revision handling is shared through `git2-core::refs`, a gix-backed resolver with Git-compatible grammar. Single-object commands (`reset`, `branch`, `tag`, `switch`, `restore -s`, `diff`, `show`) accept:

- `@` and `HEAD`, full refs (`refs/heads/main`, `refs/remotes/origin/main`), short local branch/tag names, remote-tracking names such as `origin/main`, and full or unique abbreviated object IDs (at least four hex digits; ambiguous abbreviations are refused);
- `^`/`^N` parent selectors, `~N` first-parent steps, their combinations (`HEAD^2~1`), peel suffixes (`^{}`, `^{commit}`, `^{tree}`, `^{tag}`), message search (`^{/regex}` and `:/regex`), `<rev>:<path>`, index lookups (`:<path>`, `:0:<path>`), reflog selectors (`HEAD@{N}`, `main@{1}`, `@{-1}`), and upstream/push tracking selectors (`@{u}`, `@{upstream}`, `@{push}`);
- revision sets (`A..B`, `A...B`, `^A`, `A^@`, `A^!`, and an omitted range side) for commands that take ranges. `A...B` includes both tips and excludes every merge base, matching `git rev-parse`.

Refusals are explicit: a short name that exists as both a branch and a tag is refused (`ambiguous revision "x" matches both a branch and a tag`), an unborn `HEAD` reports `current branch <name> does not have any commits yet`, an unknown expression reports `unknown revision`, a range passed to a single-object command is refused, and a non-commit result requested as a commit reports `expected commit`. Native revision arguments must be UTF-8; delegated commands pass their arguments to installed Git unchanged. `git2 log` accepts revision sets and ranges, as documented under [`git2 log`](#git2-log).

## Pathspec syntax

Commands that take paths share `git2-core::pathspec`. Arguments are bytes interpreted relative to the current directory inside the worktree; use `--` before a path that begins with `-`.

- By default Git-style shell globs apply: `*` and `?` cross `/`, and a literal name also matches everything below that directory.
- Supported magic: `:(top)`/`:/` (anchor at the worktree root), `:(exclude)`/`:!`/`:^` (subtract), `:(literal)` (no globbing), `:(glob)` (path-aware globs), `:(icase)` (ASCII case folding), and combinations of these.
- Exclude-only pathspecs select everything not excluded. Each positive pattern that matches nothing is reported by the commands documented below; `--` separators are always accepted.
- Empty and NUL-containing arguments are refused, as are paths that escape the worktree and literal `.git` metadata paths. Attribute pathspecs (`:(attr:...)`) and unknown magic are refused. Non-UTF-8 bytes match verbatim; `GIT_LITERAL_PATHSPECS` is honored.
- Pathspecs are applied by `add`, `rm`, `restore`, `clean`, `status`, `diff`, `show`, `log`, `oplog --path`, and the path form of `checkout`.

## `git2 adopt`

```text
git2 adopt [--max-file-mib <MiB>]
```

Creates the first private recovery baseline in the current worktree's Git directory: `.git/git2/` for the main worktree, `.git/worktrees/<id>/git2/` for a linked worktree, or the external Git directory for `git init --separate-git-dir`. Shared branches, tags, and `packed-refs` come from the common directory; `HEAD`, `index`, `refs/worktree/*`, `refs/bisect/*`, and `refs/rewritten/*` come from the worktree Git directory. Each worktree has an independent operation log, lock, and pending journal, and recovery data is never a Git ref.

Captured state:

- raw HEAD;
- loose refs and packed refs;
- raw index, if present;
- present tracked files;
- present non-ignored untracked files;
- the Git object closure reachable from those saved refs, HEAD, and index (see below).

Options:

- `--max-file-mib <MiB>`: per-regular-file capture limit, default `100`, maximum `1024`.

The command refuses an already adopted repository. It also refuses unsupported repository states and eligible files over the limit. On success it prints the captured file count, eligible worktree-content bytes before deduplication, and full recovery view ID. The byte count does not include the raw index, retained Git objects, or view/operation metadata.

The selected size limit is stored in `.git/git2/policy`. Later checkpoints and automatic imports performed by `status` or `oplog` use that same limit.

Formats 1–3 sidecars are refused, not upgraded or removed. To start a new format 5 store, first preserve the old directory separately (existing format 4 stores can be upgraded in place with `git2 sidecar migrate`); see the [format notes](recovery-format.md#status-and-compatibility).

Captured baseline and checkpoint views can be previewed and applied with `git2 restore --view <id> [--dry-run]`. Eligible regular files are streamed through an incremental SHA-256 hasher and zlib encoder into create-only CAS temporaries before publication. Files above the persisted limit are refused before any sidecar bytes are written; a file that changes size, inode, or modification time during capture is refused rather than stored as torn content.

Adoption accepts both SHA-1 and SHA-256 object formats (full Git IDs print as 40 or 64 lowercase hex digits). It also accepts sparse checkouts with a regular index: skip-worktree entries stay absent from the worktree and their flags are restored verbatim. Gitlink (`160000`) entries are opaque pinned pointers: `.gitmodules` is ordinary content, but submodule worktrees are never read or copied. The incremental scanner uses the owner-private, rebuildable `.git/git2/statcache`; see [checkpoint](#git2-checkpoint) and the [recovery format](recovery-format.md#stat-cache).

## `git2 init`

```text
git2 init [-q|--quiet] [-b|--initial-branch <name>] [--object-format sha1|sha256] [--no-adopt] [<directory>]
```

Creates or reinitializes a non-bare Git repository natively, without running installed `git`, then captures a `.git/git2/` baseline unless `--no-adopt` is passed. `<directory>` defaults to the current directory; missing parent directories are created. The created metadata is the ordinary Git layout (`config`, `description`, `info/exclude`, `HEAD`, `objects/`, `refs/`, and an empty `hooks/` with no sample hooks). `init.defaultBranch` is read from the global config when `-b` is absent, then `master` is used.

Output matches Git's wording:

```text
Initialized empty Git repository in <canonical-git-dir>/
adopted <N> files (<bytes> bytes) as view <64-hex-view-id>
```

A reinitialization prints `Reinitialized existing Git repository in <git-dir>/`, preserves existing metadata and an existing sidecar, and warns on stderr (`warning: re-init: ignored --initial-branch=<name>`) when `-b` is supplied. `--quiet` suppresses both stdout lines but never the warning. `--object-format sha1|sha256` is checked against an existing repository and a mismatch is refused.

Writes use create-new temporaries, file sync, rename, and directory sync. Refusals happen before writing for a destination that is a symlink or non-directory, a `.git` entry that is a file or symlink, an invalid branch name, a different object format, or an invalid capture policy. `--bare`, `--template`, `--separate-git-dir`, and `--shared` are parsed for honest diagnostics but refused (`not supported`). `init` is a repository-creation flow, not a pending journal transaction.

## `git2 checkpoint`

```text
git2 checkpoint [-m|--message <label>] [--tag <name> [--force]] [--json]
git2 checkpoint --list-tags [--json]
git2 checkpoint --delete-tag <name> [--json]
```

Requires an adopted repository. Explicitly captures the current supported state and prints the full 64-character lowercase-hex recovery view ID (or manages named session tags under `.git/git2/tags/`):

```text
checkpointed <file-count> files (<bytes> bytes) as view <64-hex-view-id>
```

When `-m`/`--message <label>` is provided, the label is validated (non-empty, non-whitespace, no NUL bytes, at most 64 KiB) and recorded via additive `git2-operation\0\x02` metadata, always appending a new `git2:checkpoint` operation (printing `... as view <view-id> as operation <op-id>`) even when the state has not changed since the previous view. Without `-m`, an unchanged state returns the same view ID and appends no operation.

Session tags (`--tag`, `--force`, `--list-tags`, `--delete-tag`):

- `--tag <name>` validates `<name>` (`1..=128` ASCII `[A-Za-z0-9._-]`, not `.`/`..`/leading `-`/`tmp_git2_*`, and not 8–64 hex characters so tags never collide with view IDs) and writes `.git/git2/tags/<name>` atomically pointing to the checkpointed view ID. Duplicate tags fail before recording any operation unless `--force` is given;
- `--list-tags` reads tags without acquiring the writer lock; `--delete-tag <name>` removes only the tag pointer while keeping underlying views/operations intact;
- Tagged views act as reachability roots for `git2 gc`, are audited by `git2 verify`, are preserved by `git2 sidecar export|import`, and are accepted anywhere `--view <id|prefix|tag>` is accepted (`restore --view`, `show --view`, `diff --view`).

Behavior:

- If the supported state changed since the last capture, it writes a new immutable view and appends one `git2:checkpoint` operation whose `before` is the previously selected view.
- If nothing changed, it returns the same view ID as the current view and appends no operation.
- It requires an adopted repository and refuses before creating a sidecar in an unadopted one.
- By default git2 does not monitor ordinary Git in the background (unless opt-in `git2 watch` is running). A checkpoint is an explicit snapshot taken when the command runs; outside edits are otherwise imported by `status` or `oplog` as `external-git` operations.
- The scan is stat-cached: unchanged regular/executable files are matched by size, mtime, ctime, device, inode, and mode and are not re-read; cached content IDs are reused only while still present in the CAS and not racily clean (mtime must be strictly older than the cache write time at whole-second granularity). Corrupt or unknown-version caches are ignored and rebuilt. `git2.statCache = false` disables reading the cache while a fresh cache is still maintained.
- Every capture also takes cheap before/after fingerprints of HEAD, refs, index, and captured file stat, retrying up to three times; a capture that keeps changing refuses with `repository changed during capture; retry`. A foreign `index.lock`, `HEAD.lock`, `packed-refs.lock`, or loose-ref `.lock` at capture start refuses with `unknown Git lock <path> is present; wait for the other Git process to finish` before any view is recorded.

Like adoption and automatic imports, a checkpoint also retains the current Git object closure in the private sidecar: OIDs from the physical loose and packed refs (including values shadowed by a newer loose ref and peeled OIDs in `packed-refs`), the object named by HEAD (or an unborn branch with no object), concrete stage-zero index blobs, and valid cache-tree entries. It follows tag, commit, and tree edges to retain their referenced objects. Retention only reads Git objects and writes canonical bytes into the private CAS; it does not create or change public refs or Git objects.

Scope and limits: checkpoint refuses indexes with resolve-undo (REUC) records; gitlink entries in indexes and retained trees are pinned but never followed or retained as objects. Each retained object payload is bounded to 128 MiB, the map to 1,000,000 distinct Git objects, packed delta chains to depth 64 with a 128 MiB aggregate instruction budget, and the whole view to 64 MiB. A required object that is missing or over a limit refuses the checkpoint before a new view is exposed. `.git/logs/refs/stash` is captured verbatim as a named view ref record, and every new OID in that reflog is retained as a Git-object root.

Earlier formats 1–3 are refused untouched, and unmigrated format 4 stores require explicit `git2 sidecar migrate`; format 5 keeps the versioned view/operation layouts and stores CAS entries as loose zlib records alongside optional `FastCDC` + `zstd` packs/recipes. Saved views can be restored later with `git2 restore --view <id>`, which rehydrates missing objects from the private CAS and runs through the 4-phase pending-transaction journal.

## `git2 status`

```text
git2 status [-s|--short | --long | --porcelain[=v1|v2]] [-b|--branch] [-z|--nul] [-M|--find-renames[=<n>]]
            [-u|--untracked-files[=no|normal|all]] [--ignored[=no|traditional|matching]] [--json]
            [--color[=<when>]] [--no-color] [--] [<pathspec>...]
```

Shows HEAD → index and index → worktree changes in Git's formats:

- Plain `git2 status` (or `--long`) prints Git's long format byte-for-byte: branch and upstream lines (ahead/behind/diverged/gone), in-progress merge, rebase, cherry-pick, revert, `am`, and bisect paragraphs, the `Changes to be committed`, `Unmerged paths`, `Changes not staged for commit`, and `Untracked files` sections with Git's hints (`advice.statusHints`), and the trailing summary. Paths are relative to the current directory unless `status.relativePaths=false`.
- `-s`/`--short` prints the two-column format (cwd-relative paths); `--porcelain` / `--porcelain=v1` prints it with repository-relative paths and never colors; `--porcelain=v2` prints Git's `1`/`2`/`u`/`?`/`!` records with mode, object-ID, rename-score, and submodule (`N...` / `S<c><m><u>`) fields. `-b` adds the `## <branch>...<upstream> [ahead N, behind M]` line, or the `# branch.*` headers in v2. `-z` NUL-terminates records.
- `-u` selects the untracked mode (`normal` collapses untracked directories, as Git does by default; `all` lists every file; `no` hides them). `--ignored` lists ignored paths (`traditional` collapses directories; `matching` lists matching files; `matching` with `-uno` is refused like Git).
- Configuration follows Git: `status.short`, `status.branch`, `status.showUntrackedFiles`, `status.renames` / `diff.renames` (rename detection on by default; `copies` enables renames only), and `status.relativePaths`. `-M[<n>]` sets the rename threshold.
- During a stopped merge or rebase, unmerged entries use Git's `UU`, `AA`, `DU`, `UD`, `AU`, `UA`, and `DD` codes (and `u` records in v2).
- `--json` emits the versioned report described under [Global behavior](#global-behavior); `--color` colors the long and short formats like `color.status`. `status` does not page unless `pager.status` enables it.

Optional pathspecs limit the report like `git status -- <pathspec>...`, using the shared [pathspec syntax](#pathspec-syntax). On an adopted repository, `status` first imports a changed current state as one `external-git` recovery operation; on an unadopted supported repository it only calculates status. External imports use the same stat-cached, multi-phase-consistent capture as checkpoints and refuse before recording anything if an ordinary Git lock is present. Submodule states match Git (new commits, modified and untracked content, `diff.ignoreSubmodules` / per-submodule `ignore`), including reftable submodules and sparse checkouts.

## `git2 diff`

```text
git2 diff [--staged | --cached] [--stat[=<width>]] [--name-only | --name-status | --numstat | --raw]
          [--shortstat] [--summary] [-M[<n>]] [-C[<n>]] [--find-copies-harder] [--no-renames]
          [-U<n>] [--word-diff[=plain|porcelain|color|none]] [--word-diff-regex <re>]
          [--minimal | --histogram | --diff-algorithm <alg>] [-s|--no-patch]
          [--submodule[=short|log|diff]] [--color[=<when>] | --no-color] [--json]
          [--run-filters | --no-filters] [<commit> [<commit>]] [--] [<path>...]
git2 diff --view <id|prefix> [<id|prefix>] [<format flags>] [--] [<path>...]
```

Prints a read-only Git-compatible diff to standard output. With `--view <id|prefix>` (mutually exclusive with `--staged`), it compares the given recovery view against another view (or against the live repository worktree/index/refs when no second view is given), reading only differing CAS payloads directly without materializing a temporary worktree or taking the advisory lock. Without `--path` filters, differences in `HEAD`, `index`, or `refs` are printed in a deterministic metadata header before file patches or `--stat`. Without `--view`, with no commit it compares the index to the working tree; `--staged`/`--cached` compares HEAD (empty tree when unborn) to the index. One commit compares that commit to the working tree (or to the index with `--staged`); two commits compare commit to commit. Pathspec filters are parsed once and applied before file contents are read, using the shared [pathspec syntax](#pathspec-syntax). Worktree content receives the same EOL conversion and `core.filemode` handling as `git2 add`.

Rich formatting options:

- `--stat[=<width>]` uses the terminal width (or `COLUMNS`) and falls back to 80 columns; an explicit `--stat=<width>` wins. `--shortstat`, `--summary`, `--name-only`, `--name-status`, `--numstat`, and `--raw` select Git's compact formats. `--json` is accepted only with `--stat` and emits the versioned diffstat report.
- `-M[<n>]`/`--find-renames[=<n>]` and `-C[<n>]`/`--find-copies[=<n>]` detect renames/copies; `--find-copies-harder` searches unchanged sources; `--no-renames` disables detection. Thresholds follow Git's `parse_rename_score` (bare digits are tenths, a trailing `%` is literal, `.` restarts the fraction, zero falls back to 50%). Without an explicit flag, `diff.renames` is honored.
- `-U<n>`/`--unified <n>` changes context lines. `--word-diff[=plain|porcelain|color|none]` and `--word-diff-regex <re>` render word-level changes; `--word-diff=color` implies color and still honors `--no-color`.
- `--minimal` and `--histogram` select a line algorithm; `--diff-algorithm myers|minimal|histogram` does the same by name. `--patience` and `--diff-algorithm=patience` are refused because the bundled engine does not implement them.
- `-s`/`--no-patch` suppresses patch and stat output. Binary detection honors `.gitattributes` `-diff`/`binary` as well as NUL in the first 8000 bytes.
- `--color[=<when>]` / `--no-color` control ANSI color, and `diff` pages by default on a terminal unless `--no-pager`, `pager.diff`, or `GIT_PAGER` disables it.
- `--submodule[=short|log]` controls gitlink rendering; without the flag `diff.submodule` is honored. `short` prints `Subproject commit <oid>[-dirty]` and `log` prints Git's `Submodule <path> ...` commit summary. `--submodule=diff` (or `diff.submodule=diff`) is refused: recursively diffing nested repository contents is outside the native engine, so use Git directly for that mode.

Arguments before `--` are disambiguated as Git does: a value that resolves as a revision (or stored view under `--view`) and does not exist as a path (or captured path in the base view) is a revision/view, a non-existing value with wildcard characters or pathspec magic starts the pathspec list, and a value that is both (or neither) is refused. After `--`, every value is a CWD-relative Git pathspec. Revisions use the shared [revision syntax](#revision-syntax).

Output matches Git's unified format byte-for-byte: `diff --git a/<p> b/<p>`, mode changes, `index <7hex>..<7hex>[ <mode>]`, rename/copy headers, `---`/`+++`, context lines, `\ No newline at end of file`, binary notices, and C-quoted paths with default `core.quotePath=true`. `--stat` emits Git's diffstat with insertion/deletion counts and byte sizes for binary files. It writes no files, never acquires `.git/git2/lock`, and runs no installed `git`.

Refusals include more than two commits (or more than one target view), `--staged` with two commits or `--view`, ambiguous object-ID or view prefixes, unsupported revision syntax, `--patience`, conflicted/split indexes, and pathspecs escaping the worktree. Gitlink changes render byte-identically to Git as mode `160000` with `-Subproject commit <old>` / `+Subproject commit <new>` lines; the worktree side reads the submodule's checked-out commit (including reftable submodules) and appends `-dirty` for tracked local changes, matching Git's default `diff`. `--submodule=short|log` and `diff.submodule` select the rendering; `--submodule=diff` is refused.

## `git2 show`

```text
git2 show [<object>] [<format flags>] [--color[=<when>] | --no-color]
          [--] [<pathspec>...]
git2 show --view <id|prefix|tag> [<path>] [--json]
```

Prints a read-only inspection of the object named by `<object>` (default `HEAD`), or—with `--view <id|prefix>`—inspects a saved recovery view directly from `.git/git2/`. With `--view` and no `<path>`, it prints the view's `HEAD`, index ID, refs, captured file list (`<mode> <12-hex-cas> <path>`), retained-object count, and (for shallow clones) shallow graft OIDs (`"shallow_oids"` in `--json`); with `--view <id|prefix> <path>`, it streams the verified raw captured file bytes (or symlink target) to standard output, refusing directories and missing paths. Without `--view`, a commit prints the canonical header (including `Merge:` for merges), author and date, four-space-indented message, then a patch. Merge commits print Git's dense combined diff by default; `-m` prints a separate patch against each parent, `--first-parent` compares only the first parent, `--cc` forces the combined form, and `-s`/`--no-patch` suppresses it. An annotated tag prints its own header, tagger/date, and message before the peeled target; trees list immediate entry names with a trailing `/` for subtrees; blobs print raw bytes.

Commit formatting accepts `--oneline`, `--format <format>` (`%H`, `%h`, `%s`, `%an`, `%ae`, `%ad`, `%n`, `%%`), and the full diff formatting/rename/copy/word-diff flags documented under [`git2 diff`](#git2-diff), including `--stat`, `--name-only`, `--name-status`, `--numstat`, `--raw`, `--summary`, `--shortstat`, `-M`, `-C`, `-U`, `--word-diff`, and `--color`/`--no-color`. `--json` is accepted only with `--view`. On a terminal, `show` pages by default unless `--no-pager`, `pager.show`, or `GIT_PAGER` disables it.

The argument accepts the shared [revision syntax](#revision-syntax), including `HEAD`, branches, tags, full or abbreviated object IDs, `~N`, `HEAD^{tree}`, and `HEAD:path`. Without `--`, arguments are disambiguated as in `git2 diff`: revisions and existing paths are distinguished, an ambiguous value is refused, and one optional revision may be followed by pathspecs. With `--`, every following value is a CWD-relative Git pathspec. Pathspecs limit the patch and the `--stat`/`--name-only`/`--name-status`/`--numstat`/`--raw` summaries, including combined merge diffs, and suppress the whole output when no changed path matches, exactly like Git. Output is raw bytes on standard output; the command never mutates Git state and works in repositories that were never adopted.

## `git2 range-diff`

```text
git2 range-diff [<range-diff args>...]
git2 range-diff --op <operation-id|prefix> [<ref>]
```

Compares commit ranges natively offline (`PATH=""`, no `git` subprocess required) with automatic pager wiring (`GIT_PAGER`/`core.pager`/`pager.range-diff`). Without `--op`, it is read-only; arguments that could execute a program or reach the network (`ext::`, `--upload-pack`, `--receive-pack`, `--exec`) are refused.

With `--op`, requires an adopted repository and resolves the operation by full ID or unique 8+ hex prefix. It reads the operation's `before` and `after` views, resolves `<ref>` in both (default: the ref `HEAD` pointed to in the before view; a detached before view requires an explicit ref), peels annotated tags to commits, and compares `<before>...<after>`. Branch/tag ambiguity and refs absent from either view are refused; an operation that did not change the ref is refused (`operation did not change <ref>`); more than one `<ref>` is refused; an object pruned outside git2 is reported. Ref names are byte-safe.

## `git2 restore`

```text
git2 restore --view <id|prefix|tag> [--dry-run] [-- <path>...]
git2 restore [--staged] [--worktree] [-s|--source <rev>] [--run-filters | --no-filters] [--dry-run] [--] <path>...
git2 restore [-p|--patch] [-s|--source <rev>] [--run-filters | --no-filters] [--] <path>...
```

`--view` selects either whole-view recovery (when `<path>...` is omitted) or surgical worktree recovery of specific captured paths from `<id|prefix>` (when `-- <path>...` is given); `--view` is mutually exclusive with `--staged`, `--worktree`, and `--source`. The non-`--view` path form restores CWD-relative pathspecs from the index, `HEAD`, or a revision.

Options:

- `--view <id|prefix>`: target recovery view to preview or apply. Accepts the full 64-character lowercase-hex ID or a unique prefix of at least 8 hexadecimal characters (uppercase is normalized). Unknown, non-hex, too-short, and ambiguous prefixes are refused before any change; output still reports the resolved full ID. When combined with `-- <path>...`, only files present in `<id|prefix>` matching those pathspecs are restored into the working tree (including uncommitted and non-ignored untracked files), leaving unrelated modified files, newer files under a directory pathspec, `.git/index`, `HEAD`, and refs untouched while verifying only the target CAS payloads and recording an undoable `git2:restore --view <id> -- <paths>` operation (`restored <N> path(s) from view <source> at view <after> as operation <op>`). Unmatched pathspecs, D/F collisions with live files, skip-worktree entries, gitlink collisions, and live-ignored targets are refused before writes.
- `--staged`: restore index entries for the matched paths (source defaults to `HEAD`).
- `--worktree`: restore worktree files for the matched paths (source defaults to the index). With neither flag, `--worktree` is implied.
- `-p`, `--patch`: interactively choose hunks. With no `--staged`/`--worktree` flag the worktree is restored; `--staged` unstages selected hunks and `--staged --worktree` restores both. The selected hunks are applied in one journaled `git2:restore` operation after a single pre-operation capture, so `git2 undo` restores the index and worktree exactly. `-s`/`--source` selects the source revision as usual. See [Interactive patch mode](#interactive-patch-mode).
- `-s`, `--source <rev>`: revision whose tree supplies restored blobs (commit, annotated tag, tree, optional `~N`).
- `--dry-run`: validate the plan and emit one single-line byte-safe (`\"...\"`-escaped when needed) change line per affected object, worktree path, index, ref, `packed-refs`, or `HEAD`, writing nothing. Prints `no changes` for an empty plan.

Whole-view behavior:

- refuses before writes if a pending transaction exists, any required target view/CAS payload/retained Git object is missing or corrupt, a pre-existing foreign Git `.lock` exists for a touched metadata path, an ignored child blocks directory replacement, or an ignore-rule change creates an ambiguous or unverified entry transition;
- allows non-destructive path reclassification (such as a captured entry becoming ignored in the target, or an on-disk ignored file already matching a target tracked file byte-for-byte and mode-for-mode) without unnecessary worktree writes, while refusing differing obstructing ignored files;
- on apply, imports outside changes if needed, runs through the 4-phase pending-transaction journal, rehydrates missing Git objects into `.git/objects/` before publishing refs or index, swaps files/directories and D/F loose refs safely, leaves ignored files untouched, and appends one `git2:restore --view <id>` operation;
- directories ignored in both the live and target profiles are out of scope: empty and populated ignored directories are never reported, rewritten, or removed, so a no-op restore stays a no-op instead of failing with a directory-not-empty error;
- in linked worktrees every ref/reflog/index target resolves through the common-vs-per-worktree rule, so a restore cannot rewind another worktree's `HEAD` or index.

Path-form behavior:

- the shared Git-compatible pathspec syntax applies (`*.rs` matches across directories by default; `:(glob)` enables path-aware globs, `:(literal)` disables globbing, `:!`/`:(exclude)` subtracts, `:/`/`:(top)` anchors at the worktree root, and `:(icase)` folds case); a directory pathspec covers every tracked path below it; paths absent from the source are removed from the index or deleted from the worktree as Git does, while untracked and ignored files are never touched;
- worktree writes reuse the `switch`/restore smudge conversion, executable bits, symlinks, and safe file↔directory swaps; index stat data is refreshed for rewritten paths in worktree-only mode (staged entries, modes, and OIDs stay unchanged);
- the complete target view is built from the current view with only matched paths replaced, planned through the same restore planner and committed through the 4-phase journal as a `git2:restore ...` operation, reversible with `git2 undo` (including byte-exact dirty-file restoration);
- apply prints `restored <N> path(s) at view <64-hex> as operation <64-hex>`; `--dry-run` writes nothing.

Path-form refusals include pathspecs matching nothing, unmerged or intent-to-add index entries, skip-worktree (sparse) paths, gitlink↔file transitions, untracked paths blocking a file↔directory swap, invalid sources, and the existing restore refusals (pending transaction, foreign locks, diverged live view, missing/corrupt CAS, ignored obstructions, nested repositories).

## `git2 recover`

```text
git2 recover [--status | --rollback]
```

Operates on `.git/git2/pending/` even when an interrupted mutation leaves the working tree or Git metadata in a partial layout.

Modes:

- `--status`: read-only inspection of any active pending transaction (`tx_id`, phase, command, before/target views, progress, and deterministic operation ID), leaving sidecar state untouched;
- `--rollback`: rolls back an un-selected (`Prepared`, `Applying`, or `Finalizing`) transaction to its durable `before` view by verifying the pre-state (`Prepared`) or reversing applied actions in reverse order up to `next_action`, refusing after recovery `HEAD` has already moved;
- default (no flags): idempotently reconciles any interrupted transaction—aborting cleanly if `Prepared`, resuming and finalizing if `Applying`/`Finalizing`, or cleaning pending state without duplicating history if recovery `HEAD` already selected the deterministic operation ID. Foreign Git locks, live divergence, or sidecar corruption are refused untouched.

A delegated rollback (including `--abort` on history, patch, worktree, or bisect conflicts) first checks whether it would change a branch checked out in another worktree. If so, it refuses and leaves the Git state available to continue. Otherwise, it normalizes an undecodable, split/sparse, unmerged, or `REUC`-carrying index back to the exact raw index bytes of the durable `before` view, then removes transient conflict state (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `AUTO_MERGE`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `MERGE_AUTOSTASH`, `SQUASH_MSG`, `MERGE_RR`, and `rebase-merge/`, `rebase-apply/`, `sequencer/`). It restores the delegated record's captured pseudo-state bytes (`ORIG_HEAD`, `FETCH_HEAD`, and the `BISECT_*` set, including `BISECT_LOG`), removing files that were absent before the command. Rerere data under `rr-cache/` is never deleted. Reflog appends at the pending cursor are replay-aware and torn tails are repaired. In a linked worktree, `recover` walks `.git` files and `commondir` to find that worktree's sidecar; other worktrees are untouched.

A crash rollback of a delegated record saves the live pre-rollback state first: when it differs from the recorded `before` view, it is captured as a restorable view and pinned by a `rollback-<16-hex-txid>` tag before any action is reversed, and the command prints `saved the pre-rollback live state as view <id>; restore it with git2 restore --view <id>`. Explicit `git2 <kind> --abort` is not a crash rollback: it preserves untracked files the user created while resolving conflicts, matching Git. Rollback refuses before writing on a foreign Git lock, a moved recovery `HEAD`, a branch checked out in another worktree, a missing or corrupt `before` view, or a created worktree/submodule worktree that still holds local changes or nested history; the error names the obstacle so it can be resolved and the rollback retried.

## `git2 oplog`

```text
git2 oplog [-n|--max-count <n>] [--oneline] [--kind <kind>] [--since <time>] [--path <path>...]
           [--json] [--color[=<when>] | --no-color]
```

Requires an adopted repository. When no transaction is pending, it imports external changes if needed (retaining the current Git object closure, like `status` and `checkpoint`), then prints immutable operations newest first. When a pending transaction exists, it prints a warning to standard error, skips external-change import, and displays the last durable history read-only. The walk is horizon-aware: a `git2 gc` collection stops the parent chain at the oldest kept operation rather than reporting a pruned parent as corruption.

Options:

- `-n`, `--max-count <n>`: limit the number of *matching* entries (newest first); `0` prints nothing.
- `--kind <kind>`: match the rendered kind exactly after stripping an optional `git2:` prefix, so `--kind undo` equals `--kind git2:undo` and `--kind 'reset --hard HEAD'` matches that full command; `--kind reset` does not match `git2:reset --hard HEAD`.
- `--since <time>`: inclusive lower bound as Unix seconds (including negative values), `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM:SSZ` (UTC). Invalid dates and overflowing numbers are refused.
- `--path <pathspec>...`: filter to operations whose before/after transitions added, modified, or removed a worktree file or semantic index entry matching the shared CWD-relative Git pathspec syntax.
- `--oneline`: print `<12-hex-id> <unix-seconds> <kind> <summary>` (plus ` # <message>` when an operation carries a `v2` label) for scripting.
- `--color[=<when>]` / `--no-color`: color IDs, kinds, summaries, and labels using the `git2.oplog.color.*` slots. `oplog` pages by default on a terminal; `--json` output is never colored or paged.

Default output keeps the immutable record line and adds the summary line (plus `  message: <label>` when a `v2` label is present):

```text
<64-char-operation-id> <unix-seconds> <kind> <64-char-before-view> -> <64-char-after-view>
  summary: files +A added (...), ~M modified (...), -R removed (...); index changed|unchanged; refs +A added (...), ~U updated (...), -D deleted (...); HEAD moved|unchanged[; shallow changed]
```

Path lists are byte-sorted, escaped with Git C-style quoting, and truncated to the first five names followed by `... and N more`. The compact `--oneline` summary is `files+A/~M/-R,index:changed|same,refs+A/~U/-D,head:moved|same[,shallow:changed]`; kinds containing spaces still occupy more than four whitespace fields. Summaries read each entry's before/after views, so a missing or corrupt referenced view now refuses the command.

Kinds currently include:

- `adopt`;
- `external-git`;
- `git2:checkpoint`, emitted by `git2 checkpoint`;
- `git2:restore --view <id>` and `git2:restore ...` for path restores;
- `git2:reset --<mode> <rev>`, emitted by `git2 reset`;
- `git2:add ...`, emitted by `git2 add`;
- `git2:rm ...` and `git2:mv ...`, emitted by the native `rm`/`mv` mutations;
- `git2:clean`, emitted when `clean -f` removes files;
- `git2:stash-push`, `git2:stash-apply`, `git2:stash-pop`, and `git2:stash-drop`, emitted by the corresponding `git2 stash` mutations (a no-op push or a read-only `stash` command appends nothing);
- `git2:commit`, emitted by `git2 commit`; `git2:commit --amend` for amends;
- `git2:branch ...`, `git2:switch ...`, `git2:tag ...`, emitted by branch, switch, and tag mutations (all undoable via `git2 undo`; `checkout` forwards to these and never has its own kind);
- `git2:merge ...`, `git2:rebase ...`, `git2:cherry-pick ...`, `git2:revert ...`, emitted by delegated history commands;
- `git2:apply ...`, `git2:am ...`, `git2:worktree ...`, `git2:submodule ...`, and `git2:bisect ...`, emitted by the patch, worktree, submodule, and bisect commands when the captured view changes (`rebase -i` records `git2:rebase -i ...`);
- `git2:fetch ...`, `git2:pull ...`, `git2:remote remove|rename ...` (undoable via `git2 undo`), with any embedded URL credentials (`scheme://user:pass@host`) redacted as `***`;
- `git2:push ...`, emitted when local tracking refs move during `git2 push` (explicitly refused by `git2 undo`);
- `git2:undo` and `git2:redo`;
- `git2:pre-hook` / `git2:hooks` snapshots taken when opt-in hooks run, including snapshots of state-changing `post-commit` and `post-checkout` hooks;
- other `git2:<command>` values in the format, reserved for future mutating commands.

An unchanged `checkpoint` does not append a new operation, so repeated identical saves leave `oplog` unchanged. Default output is not yet declared a stable porcelain format; `--porcelain` formats exist only for `storage` and `gc`.

## `git2 add`

```text
git2 add [--all] [--run-filters | --no-filters] [--] [<path>...]
git2 add [-p|--patch] [--run-filters | --no-filters] [--] [<path>...]
```

Requires an adopted repository and stages changes to `.git/index` transactionally (writing newly staged loose blobs before updating `index` via `.git/index.lock` and appending one `git2:add` operation).

Behavior:

- treats every `<path>` argument as a CWD-relative Git pathspec using the shared [pathspec syntax](#pathspec-syntax) (use `--` for leading `-` names); non-UTF-8 bytes match verbatim and empty/NUL arguments are refused;
- refuses a positive pathspec that matched nothing with Git's `pathspec '<x>' did not match any files`; exclude-only pathspecs select everything not excluded;
- stages new, modified, and deleted entries (including directory trees and directory deletions), or pass `-A` / `--all` across the repository;
- applies built-in `.gitattributes` / `core.autocrlf` / `core.eol` text-to-Git conversions via `gix`, preserves executable bits and raw symlink targets without filtering;
- runs trusted global/system/CLI `filter=` clean and `pkt-line` v2 `process` drivers (including `git-lfs`) under `git2.runFilters = auto` (refusing repo-local drivers unless `--run-filters` / `git2.runFilters = true` is set, or skipping optional / refusing required drivers with `--no-filters`), and refuses non-UTF-8 `working-tree-encoding`, ignored explicit targets, nested `.git` directories, special entries, and pre-existing foreign `.git/index.lock` files without touching Git state;
- a pathspec naming a populated submodule stages its current `HEAD` as a gitlink (`160000`), like `git add <sub>`; `--all` stages gitlink bumps and never stages deletions for skip-worktree files, and paths outside the sparse-checkout cone are refused.
- `-p`/`--patch` displays each file's unified diff and asks per hunk or per file-mode change. It supports `y`/`n`/`q`/`a`/`d`, `s` to split a hunk, `e` to edit the hunk in `$GIT_EDITOR`/`core.editor`, `p`/`P` to reprint, and `?` for help. Selected hunks are staged in one index transaction after a complete pre-operation capture; a quit with no selection writes nothing. CRLF conversion, byte-unsafe paths, and the pathspec rules above apply.

### Interactive patch mode

`git2 add -p` and `git2 restore -p` share one line-based prompt engine. For `add`, the prompt is `Stage this hunk`; for `restore`, it is `Discard this hunk from worktree`, `Unstage this hunk`, or `Discard this hunk from index and worktree`, matching Git. Git's `j`/`J`/`k`/`K`/`g`/`/` navigation keys work as in Git, and the prompt lists only the letters valid at the current hunk; `>`/`<` file navigation is not implemented. Prompts and patches are colored only when stdout is a terminal and color is enabled; patch mode never starts a pager. Every completed session is one journaled operation (`git2:add ...` or `git2:restore ...`), so `git2 undo` and crash recovery cover the whole selection. An empty selection appends no operation.

## `git2 rm`

```text
git2 rm [-r] [-f|--force] [--cached] [-n|--dry-run] [-q|--quiet] [--ignore-unmatch] [--run-filters | --no-filters] [--] <pathspec>...
```

Requires an adopted repository and removes tracked files from the index, and from the worktree unless `--cached`, inside the 4-phase pending journal as one undoable `git2:rm` operation. Paths use the shared [pathspec syntax](#pathspec-syntax).

Behavior:

- without `-f`, refuses staged/index differences, local worktree modifications, and files whose staged content differs from both HEAD and the worktree, with Git's wording and hints (`use --cached to keep the file, or -f to force removal`);
- `-n`/`--dry-run` prints the same `rm '<path>'` lines and writes nothing; `-q` suppresses them; output paths use Git's C-style quoting;
- a literal directory or a glob matching below a directory requires `-r` (`fatal: not removing '<dir>' recursively without -r`); `--ignore-unmatch` makes an unmatched positive pathspec succeed;
- removes now-empty parent directories after the files, but leaves a directory containing remaining untracked content;
- gitlinks may be removed only with `--cached`; unmerged index entries, skip-worktree/sparse paths, special files, nested metadata transitions, and missing tracked paths are refused before mutation; unmatched pathspecs are fatal without `--ignore-unmatch`.

Unadopted repositories, pending transactions, unmerged selections, and foreign Git locks are refused before any write. Git's fatal pathspec/recursion errors exit 128; safety refusals exit 1. `git2 undo` restores removed bytes, modes, symlinks, and the exact prior index.

## `git2 mv`

```text
git2 mv [-f|--force] [-k] [-n|--dry-run] [-v|--verbose] [--] <source>... <destination>
```

Requires an adopted repository and moves or renames tracked files and directories inside the pending journal as one undoable `git2:mv` operation. Directory moves carry their tracked and untracked children; executable bits, symlink targets, and non-UTF-8 names are preserved.

Behavior:

- one source renames to the destination; several sources require an existing directory destination and move into it;
- `-n` prints Git's `Checking rename of '<source>' to '<destination>'` lines followed by `Renaming ...` lines and writes nothing; `-v` prints one `Renaming <source> to <destination>` line per applied move;
- `-f` overwrites an existing non-directory destination (tracked or untracked); `-k` skips sources that would fail and moves the rest, reporting failures without aborting the successful moves.

Refusals use Git's `fatal:` wording and exit 128 before mutation: unadopted repository, pending transaction, foreign `index.lock`, unresolved conflict, missing or duplicate source, source equal to destination, moving a path into itself or a child, invalid destination, ignored files inside a moved directory or an ignored destination overwrite, submodule moves, skip-worktree/sparse paths, and nested Git metadata. `git2 undo` restores every moved entry byte-for-byte.

## `git2 clean`

```text
git2 clean [-n|--dry-run] [-f] [-d] [--] [<path>...]
```

Requires an adopted repository and removes present non-ignored untracked worktree entries. Without `-f` (and with `-n` even together with `-f`) it is a read-only preview printing `Would remove <path>` / `Would remove <dir>/` and writes nothing; with `-f` it prints `Removing <path>` / `Removing <dir>/` and appends one undoable `git2:clean` operation after capturing every removed file in the pre-operation view.

Paths use the shared CWD-relative Git pathspec syntax (use `--` for leading `-`). An explicit matching directory is recursive even without `-d`; a pathspec that matches no untracked entry simply produces no output. Without `-d`, files inside wholly-untracked directories matched only by a broader glob are left alone; with `-d` those directories are removed recursively and reported as one line. Ignored files are never removed and `-x`/`-X` are rejected. Empty, populated, explicitly named, nested, and non-UTF-8-named ignored directories are never reported or removed, matching `git clean -fd`; where an untracked parent also contains ignored entries, only its non-ignored files are removed individually. Submodule directories are opaque and never scanned. Output uses Git's default quoted, CWD-relative paths with no summary line. `git2 undo` restores removed file bytes, executable bits, and symlinks; empty untracked directories removed by `-d` are not recreated.

Refusals before any mutation include unadopted repositories, pending transactions, foreign locks, nested Git repositories, special files, eligible files above the capture limit, and an attempt to remove the current working directory with `-d`.

## `git2 stash`

```text
git2 stash [--run-filters | --no-filters] [push [-u|--include-untracked] [-m <msg>]] | list | show [-p] [<stash>] | apply [--index] [<stash>] | pop [--index] [<stash>] | drop [<stash>]
```

Saves staged, unstaged, and (with `-u`) non-ignored untracked changes as Git-compatible stash commits (`I`, optional `U`, and `W` parents), updates `refs/stash` and its reflog, and resets the index/worktree to `HEAD`. `-m <msg>` produces the `On <branch>: <msg>` worktree-commit message instead of `WIP on <branch>`; `-u` and `-m` also work on bare `git2 stash` (the default push). All mutations run in one undoable journaled transaction (`git2:stash-push`, `git2:stash-apply`, `git2:stash-pop`, `git2:stash-drop`), and `git2 undo` restores refs, index, worktree, and the stash list byte-for-byte.

- `git2 stash` / `git2 stash push [-u] [-m <msg>]`: prints `Saved working directory and index state <message>`. With no local changes it prints `No local changes to save`, appends nothing, and exits 0. A detached `HEAD` uses `(no branch)`.
- `git2 stash list`: prints `stash@{N}: <message>` newest first, reading `.git/logs/refs/stash` directly. A malformed reflog is refused.
- `git2 stash show [-p] [<stash>]`: prints the diffstat of `stash^1..stash`, or the unified patch with `-p`. `<stash>` accepts `stash@{N}`, `refs/stash@{N}`, or `N`, and defaults to `stash@{0}`.
- `git2 stash apply [<stash>]`: three-way applies with base `stash^1`, ours the current index, and theirs the stash worktree tree using `gix` tree merging. New files are staged, modifications stay unstaged, and files from an untracked parent are restored. It does not change the ref or reflog and records `git2:stash-apply`; success is silent. With `--index` (also on `pop`) the stashed index is recreated as well, including file↔gitlink changes; a dirty index or an index patch that does not apply is refused before any mutation with Git's `Conflicts in index. Try without --index.` / local-changes messages.
- `git2 stash pop [<stash>]`: applies and drops in one transaction (`git2:stash-pop`), printing `Dropped refs/stash@{N} (<oid>)`.
- `git2 stash drop [<stash>]`: removes the selected reflog entry with `git reflog delete --rewrite --updateref` semantics (rewriting the next entry's old OID, updating or deleting `refs/stash`, deleting the log when empty). It prints `Dropped refs/stash@{N} (<oid>)`, records `git2:stash-drop`, and `git2 undo` restores the exact prior log.

Refusals before any mutation include an unborn `HEAD` (`You do not have the initial commit yet`), unknown or out-of-range stashes (`stash@{N} is not a stash reference`), malformed stash reflogs (incomplete line, missing message tab, malformed OID/identity/timestamp/timezone, multi-line message, or NUL byte), a pending transaction, local changes that would be overwritten (`Your local changes to the following files would be overwritten by merge:`), a three-way conflict (`stash apply would conflict; resolve the changes manually before applying`), an untracked collision (`untracked file <path> would be overwritten by stash apply`), NUL in `-m`, and unsupported stash commit topology. Complex rename/tree-level merges are refused rather than guessed. Native Git can apply git2 stashes and vice versa.

Submodule and sparse behavior: I and W trees carry gitlinks exactly as Git does (the W tree uses the index gitlink, never the submodule's checked-out commit); gitlink-only changes are a no-op. Skip-worktree entries keep their blobs and flags and skipped paths are never written to the worktree. In linked worktrees, `stash list`/`show` read the stash log from the common dir and `refs/stash` there is shared. Concurrent ordinary Git edits to `.git/logs/refs/stash` during a stash mutation are detected as view divergence and refused. SHA-256 repositories use 64-hex OIDs throughout.

## `git2 commit`

```text
git2 commit [-m <message>]... [-F <file>] [-e|--edit] [--cleanup <mode>]
            [-S[<keyid>]] [--no-gpg-sign] [--run-hooks] [--no-verify]
git2 commit --amend [(-m <message>)... | -F <file> | -e|--edit | --no-edit] [--cleanup <mode>]
            [-S[<keyid>]] [--no-gpg-sign] [--run-hooks] [--no-verify]
```

Requires an adopted repository and creates a root or single-parent commit from the stage-zero index snapshot on detached `HEAD` or the leaf branch referenced by `HEAD`. A successful native commit appends Git-compatible reflog entries for `HEAD` and the checked-out branch (`commit: <subject>` or `commit (initial): <subject>`) as part of the same pending transaction.

Message input and editor:

- `-m` is repeatable; messages are joined as separate paragraphs. `-F <file>` reads a file (`-` reads standard input) and conflicts with `-m`.
- With no message (`-m`/`-F`), the command opens the configured editor on `.git/COMMIT_EDITMSG`. `-e`/`--edit` opens it even when `-m`/`-F` was supplied. `--amend --no-edit` reuses the current raw message without an editor.
- Editor resolution follows Git: `GIT_EDITOR`, `core.editor`, `VISUAL` (unless `TERM` is absent or `dumb`), `EDITOR`, then `vi`. `:` and `true` are no-op editors; editors containing arguments or shell syntax run through `sh -c`. An editor failure, a dumb terminal with no editor, or an empty/comment-only message aborts before any journaled mutation.
- `--cleanup strip|whitespace|verbatim|scissors` selects Git's message cleanup. The default is `strip` when an editor opens and `whitespace` for `-m`/`-F`; `verbatim` preserves exact bytes and newline state. The template uses `#` comments, honoring `core.commentChar` (`auto` resolves to `#`).

Behavior:

- builds canonical trees bottom-up using Git's directory-`/` sort order and persists new trees and the commit via the 4-phase pending journal (recording a `git2:commit` operation reversible via `git2 undo`);
- resolves author and committer identity/timestamps from `GIT_AUTHOR_*` / `GIT_COMMITTER_*` and `user.name` / `user.email`, refusing if either is absent or contains forbidden header bytes;
- refuses blank or NUL commit messages, empty/unchanged trees (`HEAD^{tree}` or empty unborn index), `INTENT_TO_ADD` (`git add -N`) or `REUC` index entries, non-UTF-8 `i18n.commitEncoding`, and pre-existing foreign locks before mutation.

Signing:

- `-S[<keyid>]` / `--gpg-sign[=<keyid>]` signs explicitly; `--no-gpg-sign` never signs and conflicts with `-S`. Without either flag, `commit.gpgSign` decides.
- `gpg.format` selects `openpgp` (signer `gpg.program`, default `gpg`; requires `[GNUPG:] SIG_CREATED`) or `ssh` (signer `gpg.ssh.program`, default `ssh-keygen`; requires `user.signingKey` to be a private-key file). `x509`, literal `key::` keys, and `gpg.ssh.defaultKeyCommand` are refused.
- The signature covers the unsigned commit bytes and is stored in a Git-compatible multi-line `gpgsig` header after `committer`. Signing runs before the journal starts, so a failed signer cannot change refs, index, or objects. `git verify-commit` accepts the result.

Hooks (opt-in):

- By default active commit hooks are refused. Opt in with `git2.runHooks = true` or `--run-hooks`; `--no-verify` skips all commit hooks without an opt-in.
- With opt-in, git2 writes `.git/COMMIT_EDITMSG`, snapshots pre-hook state as a durable `git2:pre-hook` operation, runs `pre-commit`, `prepare-commit-msg <file> message`, and `commit-msg <file>`, re-reads the message and staged index, then performs the journaled commit and appends `git2:hooks`.
- A failing `pre-commit`, `prepare-commit-msg`, or `commit-msg` aborts without committing and leaves hook mutations recoverable via `git2 undo` or `git2 restore --view`. `post-commit` runs after success and only warns on failure (`warning: \`<hook>\` hook failed with exit status <n>` on standard error). If an active `post-commit` hook changes the index or worktree, the recovery lock is re-acquired and the resulting state is captured as a durable `git2:hooks` operation (also when the hook fails after mutating); a silent hook appends nothing, so `git2 undo` first removes the hook changes before undoing the commit. The amend path snapshots post-commit hook mutations the same way.
- Hooks resolve from `core.hooksPath` or `.git/hooks/`, run only when executable, and receive Git's hook environment with stdout/stderr streamed through.

`commit --amend`:

- Requires a non-unborn `HEAD`; provide at least one of `-m`/`-F`/`-e`, `--no-edit`, or (with `--amend`) no message, in which case the current commit's message is opened in the editor. `--no-edit` without `--amend` is an error.
- The new commit takes its tree from the current index, keeps the original parent list (root stays root, merge keeps all parents) and the original author line byte-for-byte, and gets a freshly resolved committer. `-m` normalizes the message like plain `commit` and drops an obsolete `encoding` header; `--no-edit` preserves the original raw message bytes and all extra headers including `encoding`. Stale `gpgsig` / `gpgsig-sha256` headers are always dropped and a fresh signature is added only when signing is requested (signed commits can be amended).
- Refuses an unborn `HEAD`, a tree equal to the first parent's tree, blank/NUL messages, ITA/REUC entries, operations that ordinary Git started, and foreign locks (during a git2-started rebase stop it runs `git commit --amend` inside the rebase). It appends a `commit (amend): <subject>` reflog line and records a `git2:commit --amend` operation; the pre-amend commit and tree remain retained so `git2 undo` restores the old tip, index, and worktree even after Git object pruning.
- Output: `amended <commit> (tree <tree>) at view <view> as operation <operation>` (plain commit prints `committed …`).

## `git2 log`

```text
git2 log [--all] [--branches] [--tags] [--remotes] [-n|--max-count <n>] [--skip <n>]
         [--oneline] [--abbrev-commit|--no-abbrev-commit] [--abbrev <n>]
         [--decorate[=short|full|auto|no]] [--no-decorate] [--graph]
         [--stat] [-p|--patch] [--name-only] [--name-status] [-M[<n>]] [--no-renames]
         [--author <re>] [--committer <re>] [--grep <re>] [--all-match] [-i|--regexp-ignore-case]
         [--since|--after <date>] [--until|--before <date>]
         [--first-parent] [--merges] [--no-merges] [--reverse] [--topo-order] [--date-order]
         [--full-history] [--pretty[=<format>]] [--format <format>] [--date <mode>]
         [--color[=<when>] | --no-color] [<revision>...] [-- <pathspec>...]
```

Read-only commit history. With no revision arguments it walks from `HEAD`; `--all`, `--branches`, `--tags`, and `--remotes` add roots, and several tips or revision sets (`A..B`, `A...B`, `^A`, omitted range sides) select the walked set. `-n`/`--max-count` and `--skip` bound the selected commits after filtering. History follows every parent; `--first-parent` follows only first parents, `--merges`/`--no-merges` filter by parent count, and `--reverse` reverses the final output. The default order matches Git (children before parents), and `--topo-order`/`--date-order` request Git's topological orderings. `--full-history` disables Git's default TREESAME history simplification.

Arguments before `--` are disambiguated like `git log`: a value that resolves as a revision and is not an existing path is a revision, a pathspec-looking value that does not resolve is a path, and a value that is both (or neither) is refused with Git's `ambiguous argument` wording. After `--`, every value is a CWD-relative Git pathspec using the shared [pathspec syntax](#pathspec-syntax). Pathspecs apply Git's default history simplification unless `--full-history` is given. Byte-unsafe and leading-`-` paths are supported.

Formatting and filtering:

- `--oneline` prints the abbreviated commit ID and subject. `--abbrev-commit` abbreviates built-in headers, `--no-abbrev-commit` prints full IDs on the oneline header, and `--abbrev <n>` sets the width (default 7).
- `--decorate[=short|full|auto|no]` and `--no-decorate` control ref decorations. Without an explicit flag, `log.decorate` is honored; otherwise decorations are `short` only when stdout is a terminal.
- `--stat`, `-p`/`--patch`, `--name-only`, and `--name-status` render changes per commit using the shared diff engine. `-M[<n>]` enables rename detection and `--no-renames` disables it. `--graph` draws Git's ASCII graph; a diffstat uses the terminal width and is narrowed by the graph prefix width.
- `--author`, `--committer`, and `--grep` take byte-regex patterns (OR within a category, `--all-match` requires every category to match, `-i` ignores case). `--since`/`--until` accept the same absolute, Unix, ISO, and relative dates as `oplog --since`.
- `--pretty[=<format>]`/`--format <format>` select `oneline`, `short`, `medium` (the default), `full`, `fuller`, `raw`, `format:<template>`, or `tformat:<template>`. The template supports `%H`, `%h`, `%T`, `%t`, `%P`, `%p`, `%an`, `%ae`, `%ad`, `%ar`, `%at`, `%ai`, `%aI`, committer equivalents, `%s`, `%b`, `%B`, `%d`, `%D`, `%n`, `%xNN`, and `%%`; `format:` uses separator semantics (the template supplies line breaks) and `tformat:` terminates each entry with a newline. `--date` selects `default`, `iso`, `iso-strict`, `relative`, `local`, `short`, `raw`, or `unix`.
- `--color[=<when>]`/`--no-color` color the header, decorations, graph, patch, and stat according to `color.diff.*`, `color.decorate.*`, and `log.graphColors`. `log` pages by default on a terminal.

`git2 log` refuses a pending transaction, unborn `HEAD`, malformed arguments, invalid dates, and unsupported combinations before writing anything. It never mutates Git state or the sidecar, and it works in repositories that were never adopted.
- `-g`/`--walk-reflogs` walks reflogs instead of history (default `HEAD`; named refs, `--all`, `--branches`, `--tags`, `--remotes`, and other worktrees' `HEAD` in linked worktrees), for files and reftable repositories. Selectors `<ref>@{N}`, `<ref>@{<date>}`, `@{N}` (current branch), `@{-N}`, and `@{upstream}`/`@{u}` start the walk where Git does. Formats support `%gd`, `%gD`, `%gs`, `%gn`, `%ge`, `%gN`, `%gE` (`.mailmap` in the worktree); `--grep-reflog` filters reflog messages. Combinations Git refuses (`-g` with `--graph`, ranges, `--reverse`, topo/date ordering) are refused with Git's message.
- `--raw`, `--numstat`, `-C[<n>]`/`--find-copies`, and `--find-copies-harder` render per-commit changes like Git.

## `git2 branch`

```text
git2 branch [-v|-vv] [-a|--all | -r|--remotes] [-l|--list [<pattern>...]] [--color[=<when>] | --no-color]
git2 branch <name> [<start-point>]
git2 branch (-d|--delete | -D) <branch-name>
git2 branch (-m|--move) [<old-branch>] <new-branch>
```

Requires an adopted repository for mutating operations (listing is read-only) and runs every branch creation, rename, and deletion inside the 4-phase pending-transaction journal (`git2 undo`-capable).

Behavior:

- listing reads both loose `refs/heads/`, `.git/packed-refs`, and `refs/remotes/`, marking the active branch (or `(HEAD detached at <short-id>)`) with `*`; `-a` adds remote-tracking branches, `-r` lists only remotes, `-v` appends the 7-character OID, tracking state, and commit subject, and `-vv` also names the upstream. Symbolic remote refs print as `<ref> -> <target>`. `--color=always|never|auto`, `color.branch`, and `color.branch.current/local/remote/upstream/plain` match Git's ANSI output byte-for-byte;
- create resolves `<start-point>` (default `HEAD`, supporting branches, tags with annotated tag peeling, 40-hex commit IDs, and `~N`) and refuses invalid names, duplicates, D/F ref collisions, and foreign ref locks;
- delete handles both loose and packed branches (refusing to delete the branch checked out at `HEAD` or targeted by another symbolic ref; `-d` verifies full ancestry reachability from `HEAD` across merge commits while `-D` deletes unmerged branches cleanly with full object rehydration on `git2 undo`);
- rename updates loose/packed refs, D/F swaps (`a` ↔ `a/b`), and `HEAD` when renaming the current branch;
- creation writes `branch: Created from <start-point as typed>`, rename moves the log to the new path and appends `Branch: renamed <old-ref> to <new-ref>`, and deletion removes the branch reflog (subject to `core.logAllRefUpdates`).

## `git2 switch`

```text
git2 switch [--run-hooks] [--run-filters | --no-filters] <branch>
git2 switch [--run-hooks] [--run-filters | --no-filters] (-c <new-branch> | -C <new-branch>) [<start-point>]
git2 switch [--run-hooks] [--run-filters | --no-filters] (-d|--detach) [<commit>]
```

Requires an adopted repository and switches branches or detaches `HEAD` transactionally via 2-tree checkout (`source_tree` → `target_tree`) with dirty-worktree overwrite protection.

Behavior:

- preserves staged changes, unstaged edits, and untracked files on paths unchanged between `HEAD` and the target commit;
- refuses cleanly without touching `HEAD`, `.git/index`, or files if any staged modification, unstaged edit, mode change, untracked file, ignored file, or D/F shape collision would be overwritten;
- handles executables, symlinks, non-UTF-8 paths, file↔directory swaps, `.gitignore` transitions, and built-in EOL conversions, recording `git2:switch ...` operations reversible via `git2 undo`;
- appends `checkout: moving from <old> to <new>` to `logs/HEAD`; `-c` also writes `branch: Created from <start-point as typed>` and `-C` writes `branch: Reset to <start-point as typed>`. A no-op switch appends nothing.
- with `git2.runHooks = true` or `--run-hooks`, a successful switch runs `post-checkout <old-oid> <new-oid> 1` from the worktree root; failure produces a stderr warning and does not undo the switch. State-changing `post-checkout` hooks are snapshotted as a `git2:hooks` operation so their edits are undoable. `reset`, `add`, and other local commands run no hooks.
- in sparse checkouts, gitlink entries are updated in the index only; skip-worktree files are never materialized and their flags survive. Switching to a gitlink whose submodule is not checked out is refused rather than creating or populating that directory.

## `git2 checkout`

```text
git2 checkout [--run-filters | --no-filters] [ARG]...
```

A strict, unambiguous compatibility shim that never guesses between a branch and a path. It forwards only these forms:

- `<branch>` switches to an existing local branch (`git2 switch <branch>`); a commit-ish or tag detaches at it;
- `-` switches to the branch named by the most recent `checkout: moving from ... to ...` HEAD reflog entry, or detaches at `@{-1}` when the previous checkout was detached;
- `-b <new> [<start>]` / `-B <new> [<start>]` forwards to `switch -c` / `switch -C`;
- `--detach [<commit>]` forwards to `switch --detach`;
- `[<tree-ish>] -- <pathspec>...` forwards to `restore`: with no tree-ish it restores the worktree from the index; with a tree-ish it restores both index and worktree from that source.

Refusals exit 2 without touching the repository and include an exact hint:

- a single path-looking argument is refused with `use 'git2 restore -- <path>'`;
- an argument that is both a path and a local branch gets both the `restore` and `switch` hints;
- a name that exists only as a remote-tracking branch is refused because Git would create a local tracking branch; the hint is `git2 switch -c <name> <remote>` (plus `git2 branch ...`);
- unsupported checkout options are refused with a targeted message (`-p`/`--patch`, `-m`/`--merge`, `--ours`/`--theirs`, `--orphan`, `-f`/`--force`, `--conflict*`, `--overlay`/`--no-overlay`), as are extra positionals, missing arguments, and non-UTF-8 branch/revision names. `-q`/`--quiet` is accepted and ignored.

Forwarded operations use the normal `switch`/`restore` journal and are undoable. `checkout` is deliberately not a full Git checkout.

## `git2 tag`

```text
git2 tag [-l|--list]
git2 tag <tag-name> [<target>]
git2 tag (-a | -s | -u <keyid>) [-m <message>]... [-F <file>] [-e|--edit] [--cleanup <mode>] <tag-name> [<target>]
git2 tag -d <tag-name>
```

Lists tags across `refs/tags/` and `packed-refs` or performs undoable lightweight/annotated tag creation and deletion.

Behavior:

- lightweight tags create `refs/tags/<name>` pointing directly at the resolved commit/object OID;
- `-a` creates an unsigned canonical Git tag object (message from `-m`/`-F` or the editor; reusing `GIT_COMMITTER_*` / `user.*` identity, refusing non-UTF-8 `i18n.commitEncoding`, blank messages, or foreign locks) and retains the tag object privately so `git2 undo` restores deleted tags even after Git object pruning;
- `-a` creates an unsigned canonical Git tag object; `-m` is repeatable and `-F <file>` reads a file (`-` reads standard input). With neither, or with `-e`, the configured editor opens `.git/TAG_EDITMSG`; resolution and cleanup match `commit` (`strip` by default when editing, `whitespace` otherwise), and an empty message aborts. `-s` / `--sign` creates a signed annotated tag (implies `-a`) and `-u <keyid>` / `--local-user <keyid>` signs with an explicit key; signing does not require `-m` when an editor supplies the message. Annotated tags also sign when `tag.gpgSign` or `tag.forceSignAnnotated` is set. Signing follows the same `gpg.format` / signer policy as `commit`, appends the signature armor to the tag payload, and verifies with `git verify-tag`; unsupported formats and signer failures are refused before mutation.
- With `core.logAllRefUpdates=always`, tag creation writes `tag: tagging <7-hex> (<commit subject>, <YYYY-MM-DD UTC date>)` to `logs/refs/tags/<name>`; `-d` removes that log. The default `true` policy does not create tag reflogs.
- `-d <tag-name>` removes loose or packed tags cleanly (stripping any peeled `^<oid>` line in `packed-refs`).

## `git2 reset`

```text
git2 reset [--soft | --mixed | --hard] [--run-filters | --no-filters] [<commit>]
```

Requires an adopted repository and moves `HEAD` (or its current local branch ref when symbolic) to `<commit>`, leaving `ORIG_HEAD` unchanged. It appends `reset: moving to <rev as typed>` to `logs/HEAD` on every invocation (even a no-op) and to the current branch's reflog when its OID actually moves.

Modes:

- `--soft`: moves only `HEAD` or its target branch ref; leaves the index and working tree untouched;
- `--mixed` (default): moves `HEAD` or its branch and rebuilds `.git/index` from the target commit tree; leaves the working tree untouched;
- `--hard`: moves `HEAD` or its branch, rebuilds `.git/index`, and resets tracked working tree paths (overwriting colliding non-ignored untracked files cleanly so `undo` can recover them, preserving unrelated non-ignored untracked and ignored paths, and refusing ignored obstructions or nested repositories before mutation). Empty and populated ignored directories are left untouched; gitlink entries are rebuilt in the index only and skip-worktree files are never materialized. A fresh reset always appends its own reflog line even when a previous reset in the same second produced a byte-identical line; a reset interrupted and reconciled with `git2 recover` completes the append idempotently, repairing a short torn fragment without duplicating a fully written line.

Target revisions:

- defaults to `HEAD` when `<commit>` is omitted;
- accepts `HEAD`, full 40-hex SHA-1 or 64-hex SHA-256 commit IDs, unique abbreviated IDs of at least four hex digits (loose and packed; ambiguous prefixes are refused), local branch names (`refs/heads/<name>`), tag names (`refs/tags/<name>`, peeling annotated tags to commits and refusing ambiguous branch+tag names), and optional `<target>~N` suffixes up to `10,000` first-parent steps;
- refuses unborn targets, `^` / `@{...}` / `..` syntax, and non-commit objects before mutating state; trees containing gitlinks are fine — their index entries are updated without touching submodule worktrees.

## `git2 undo`

```text
git2 undo [--dry-run]
```

Non-destructively undoes the latest eligible completed `git2` mutation (`reset`, `restore`, path restore, `add`, `rm`, `mv`, `commit`, `commit --amend`, `clean`, all `stash` mutations, branch/switch/tag mutations, delegated history/patch/worktree/bisect operations, hook snapshots, `undo`, and `redo`) by restoring its durable `before` view through the 4-phase pending journal and appending one `git2:undo` operation. Running `git2 undo` again undoes that undo, keeping the full history intact; `git2 redo` is the explicit counterpart. Because a post-commit/post-checkout hook snapshot is its own operation, the first `undo` after such a hook removes the hook's changes; use `git2 restore --view <id>` to jump directly to an earlier snapshot such as the pre-commit view. Undo never removes ignored directories, and in linked worktrees it cannot rewind another worktree's branch, `HEAD`, or index.

Options:

- `--dry-run`: verifies eligibility and displays single-line byte-safe preview changes without modifying Git state or sidecar history.
- Recovery ID prefixes: `restore --view` accepts 8–64 hex characters; `undo` does not take an ID argument.

Behavior:

- plain read-only Git checks such as `git status` that only refresh `.git/index` stat-cache fields or `TREE` extensions (including when imported as a stat-only `external-git` entry by `status` or `oplog`) do not block `undo`, while `undo` still restores the exact captured raw pre-operation `.git/index` bytes;
- refuses any staged entry path, stage, mode, OID, flag, worktree, ref, or `HEAD` divergence, and refuses `adopt`, `checkpoint`, or semantic `external-git` entries at recovery `HEAD`;
- divergence and substantive external-change refusals now name the diverging scopes (HEAD, refs, index, worktree) and include an exact `git2 restore --view <12-hex-prefix>` command plus the full ID as the supported escape hatch. No automatic merge, stash, or partial restore is attempted;
- `undo` and `redo` refuse to cross a `git2 gc` horizon: the recorded oldest kept operation cannot be undone (use `git2 restore --view <view>` instead);
- ref moves append a `git2: undo <12-hex-operation-id>` reflog entry; reflogs are never rewound, while refs, index, and worktree return to the captured bytes.

## `git2 redo`

```text
git2 redo [--dry-run]
```

Redo is the explicit counterpart to `git2 undo`. It is valid only when the first eligible operation at recovery HEAD (after skipping semantically empty `external-git` imports, exactly as `undo` does) is `git2:undo`; it re-applies that undo's `before` view as a new append-only `git2:redo` operation through the same 4-phase journal, so it is itself undoable. A chain of undos redoes the most recently undone step, one step per invocation.

It refuses with `nothing to redo: ...` when the latest operation is not an undo, a newer mutation happened, the repository state diverged (including across a `gc` horizon), or a transaction is pending. Apply prints `redid operation to view <view-id> as operation <op-id>` and appends a `git2: redo <12-hex>` reflog line; `--dry-run` prints the byte-safe change preview (or `no changes`) without writing.

## `git2 storage`

```text
git2 storage [--porcelain] [--json]
```

Read-only report of the private `.git/git2/` footprint. Under the advisory lock it prints file counts and on-disk bytes for `cas/`, `packs/`, `recipes/`, `views/`, `operations/`, pending files, top-level control files, and totals, plus the retained Git-object subset, deduplicated logical packed bytes, and reachable/unreachable byte split. Reachability starts at recovery `HEAD`, follows the horizon-aware operation chain, includes both views of every kept operation and all CAS payloads, chunk recipes, pack chunks, and retained objects they reference, and honors active pending records. Retained-object bytes are a documented subset of CAS bytes, not an addition to totals. It never modifies the sidecar.

Human output prints sections (`cas:`, optional `packed cas:`, `views:`, `operations:`, `retained objects:`, `pending:`, `top-level:`, `total:`, `reachable:`, `unreachable:`). `--porcelain` emits stable `key value` lines: `cas_count`, `cas_bytes`, `views_count`, `views_bytes`, `operations_count`, `operations_bytes`, `retained_objects_count`, `retained_objects_bytes`, `pending_count`, `pending_bytes`, `top_count`, `top_bytes`, `total_count`, `total_bytes`, `reachable_bytes`, `unreachable_bytes`, `packed_cas_bytes`, `pack_count`, `recipe_count`, and `dedup_logical_bytes`.

## `git2 gc`

```text
git2 gc [--dry-run] [--keep-last <N> | --keep-days <days>] [--pack] [--porcelain] [--json]
```

Explicitly removes unreachable recovery records; it never prunes silently. It verifies every `cas/`, `packs/`, `recipes/`, `views/`, and `operations/` record (decode, digest, and compressed/chunked CAS verification) before the first write and refuses with zero deletions on any failure. It also refuses before writing if `pending/` is non-empty (including debris), the store is not format 5, a horizon flag is invalid, or a horizon pointer names an operation outside the current chain.

Without a keep flag it deletes only unreachable operations, views, and CAS payloads/recipes/dead pack chunks. With `--pack`, eligible loose CAS payloads `>= 64 KiB` are chunked (`FastCDC` + `zstd`) into `.g2p`/`.g2i` packs and recipes, existing sparse packs are compacted, and verified redundant loose files are removed. `--keep-last N` keeps the N most recent operations (minimum 1); `--keep-days D` keeps the contiguous prefix from HEAD whose timestamps are within D days. The selected HEAD is always kept. The oldest kept operation is recorded durably in the additive `.git/git2/horizon` file before deletion, and `oplog`, `undo`, and `redo` stop at or refuse to cross it. `--dry-run` computes the identical plan without taking the advisory lock or touching a byte. Deletion and compaction order makes interrupted runs safely resumable; `GIT2_GC_FAILPOINT=io:<after_horizon|after_new_pack_written|before_delete:N|after_delete:N|after_old_pack_removed|after_complete>` injects errors in debug builds.

Human output reports removed counts and bytes saved, before/after totals matching `git2 storage`, and `horizon: <64-hex | ->`. Porcelain keys are `dry_run`, `operations_removed`, `views_removed`, `cas_removed`, `bytes_removed`, `before_files`, `before_bytes`, `after_files`, `after_bytes`, `horizon` (`-` when none).

## `git2 verify`

```text
git2 verify [--json]
```

Runs a strictly read-only integrity audit of the private `.git/git2/` recovery store without acquiring or creating `.git/git2/lock` and without modifying or pruning any record. It validates top-level control files, decodes and SHA-256-verifies every operation and view, verifies every `.g2p`/`.g2i` pack pair and chunk recipe, streams and verifies every CAS payload (detecting single-bit flips, truncation, and trailing bytes), checks `HEAD` and `horizon` reachability with parent-cycle detection, audits active `pending/active` or `pending/delegated` records and `.git/git2/tags/*` checkpoint pointers, checks retained Git object closures, flags dangling view/CAS/chunk references on unreachable records, and emits warnings (rather than failure) for corrupt rebuildable `statcache` files or temporary debris. Exits `0` with a summary on a clean store and exits `5` (`EXIT_CORRUPT`) on any integrity error (`ok: false` with `issues` in `--json` mode).

## `git2 sidecar`

```text
git2 sidecar export <archive>
git2 sidecar import <archive>
git2 sidecar migrate [--pack] [--dry-run] [--json]
```

Archives, restores, and upgrades a worktree's `.git/git2/` sidecar:

- `export <archive>`: acquires the advisory lock, refuses active `pending/` records or existing `<archive>` paths, runs a full `git2 verify` audit first, and streams allowlisted sidecar files (`format`, `policy`, `HEAD`, optional `horizon`, `tags/*`, `operations/`, `views/`, `cas/`, `packs/`, `recipes/`) to `<archive>` without replacing an existing file.
- `import <archive>`: requires an unadopted repository (`<git_dir>/git2` absent), verifies the archive header, repository object format, path allowlist, per-record size bounds, and full archive SHA-256 inside a private staging directory, runs full `verify_store` validation, and atomically publishes `<git_dir>/git2` with `NOREPLACE` (leaving `<git_dir>` completely clean on any refusal). Use `export` before `git worktree remove` to preserve a linked worktree's recovery history.
- `migrate [--pack] [--dry-run] [--json]`: upgrades a Format `4\n` recovery store cleanly to Format `5\n` (no-op when already at Format `5\n`, refusing Formats `1`–`3`). It verifies the entire Format 4 store before creating `packs/` and `recipes/`, records a durable `pending/migrate` journal marker, optionally packs loose CAS payloads `>= 64 KiB` (`--pack`) while preserving all loose copies until `format` flips atomically to `5\n`, and only then unlinks verified redundant loose copies and clears `pending/migrate`. `--dry-run` verifies and reports planned savings without touching disk.

## `git2 repack`

```text
git2 repack [-a|--all] [-d|--prune-loose] [--dry-run] [--window <N>] [--depth <N>] [--json]
```

Packs native Git objects under `<common_dir>/objects/pack/` into canonical Git `.pack` v2 + `.idx` v2 files (SHA-1 and SHA-256, `OFS_DELTA` sliding-window compression) cleanly offline (`PATH=""`). Unlike `git gc`, `git2 repack` **never** packs or rewrites `packed-refs` or loose refs, so `git2 undo` continues to work immediately afterward without triggering `external-git`. New packfiles are verified in full before any redundant loose object or superseded pack is pruned (`-d`).

## `git2 maintenance`

```text
git2 maintenance [--no-repack] [--no-pack-sidecar] [--verify | --no-verify] [--dry-run] [--json]
```

Runs undo-safe repository maintenance in one command: native `git2 repack -a -d` (unless `--no-repack`), Format 5 sidecar CAS packing & pack compaction (unless `--no-pack-sidecar`), and full post-maintenance `git2 verify` integrity verification (unless `--no-verify`).

## `git2 watch`

```text
git2 watch [--debounce-ms <MS>] [--max-checkpoints-per-min <N>] [--no-checkpoint] [--json]
git2 watch --status [--json]
git2 watch --stop [--json]
```

Strictly opt-in foreground Linux `inotify` daemon and owner-private `fsmonitor` server for an adopted repository:

- Binds `.git/git2/watch.sock` (`0600`) and `.git/git2/watch.pid` (`0600`), verifies peer UID via `SO_PEERCRED`, serves `QUERY`, `STATUS`, and `STOP` over the socket, and cleans up stale unreferenced sockets safely on startup.
- Records debounced (default `500 ms`), rate-limited (default `12/min`) `git2:watch` (`OperationKind::Watch`) checkpoints when idle edits occur (unless `--no-checkpoint`), yielding cleanly via `try_lock_optional()` and `.git/git2/watch.lock` handshaking so interactive `git2` commands never suffer spurious lock contention.
- `--status`: queries live watcher state (`running`, `pid`, `epoch`, `checkpoints_recorded`, `queries_served`, `watch_count`).
- `--stop`: sends `STOP` to the active daemon and waits for clean socket removal.
- `--no-checkpoint`: answers `fsmonitor` `QUERY` deltas over `watch.sock` without creating background `git2:watch` operations.
- Disable all `fsmonitor` backends per repo with `git config git2.fsmonitor false`. Use `git2 oplog --kind watch` to filter watcher snapshots.


## `git2 debug hash-object`

```text
git2 debug hash-object <path>
git2 debug hash-object --stdin
```

Hashes bytes as a Git blob and prints the full object ID (40 hex for SHA-1 repositories, 64 hex for SHA-256). This command is read-only: no repository is required and no object is written. `--stdin` conflicts with a path. Only blob hashing is exposed.

## `git2 debug cat-object`

```text
git2 debug cat-object <full-sha1>
git2 debug cat-object --type-only <full-sha1>
```

Reads a loose or packed object from the discovered repository. This command is read-only; by default it prints raw object payload bytes to standard output.

Options:

- `-t`, `--type-only`: print `blob`, `tree`, `commit`, or `tag` instead of payload bytes.

Only full object IDs are accepted (40 hex for SHA-1, 64 hex for SHA-256).

## Native history & conflict commands (zero `git` dependency)

`merge`, `rebase` (standard and interactive `-i`), `cherry-pick`, `revert`, `rerere`, and conflict-resolution `add`/`rm`/`commit` inside git2-owned operations execute natively in Rust with zero local `git` runtime dependency (`PATH=""` verified). They validate preconditions locally, import external changes, write `pending/delegated` with redacted command text, and run the native ORT merge engine (`merge_engine.rs`) and sequencer (`sequencer.rs`, `rebase.rs`) against standard Git state files (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `sequencer/`, `rebase-merge/`, `rr-cache/`). A clean result captures an after-view and appends one undoable `git2:<kind> ...` operation. A conflict leaves the pending record active, prints the unmerged paths as raw bytes on standard error with next steps, and **exits 1**:

```text
<kind> <detail> stopped with conflicts in:
  <unmerged path bytes>
Resolve them with `git2 add <path>`, then run `git2 <kind> --continue`; or run `git2 <kind> --abort` to restore view <64-hex>
```

Resolve with `git2 add` and run `--continue`, or discard with `--abort`. `--continue` reuses the original pending record so the finished operation keeps the original `before_view`; `--abort` restores that view byte-for-byte (including dirty untracked files) without calling the matching `git ... --abort`. Aborting after a staged conflict resolution (`git2 add`, which creates a `REUC` extension) is supported: the index is normalized to the captured raw bytes before any in-progress file is removed, so the abort cannot get stuck. Rerere data under `rr-cache/` is preserved, `REBASE_HEAD` and other transient markers are removed, and pre-existing `ORIG_HEAD` / `FETCH_HEAD` bytes are restored. `git2 recover --status` shows `phase: delegated` and `conflict state: present`; `git2 recover` finalizes a Git-resolved conflict as one operation and `git2 recover --rollback` restores the pre-command view with the same safeguards.

#### Working inside a stopped merge, rebase, cherry-pick, revert, or am

Read-only inspection stays native and needs no adoption: `status` (including Git's `UU`, `AA`, `DU`, `UD`, `AU`, `UA`, and `DD` porcelain codes), `diff` (combined `diff --cc` output, `* Unmerged path`, `--staged`, `--name-only`, `--name-status`, and `--stat`), `log`, `show`, `branch`/`tag` listing, and `oplog`. A native journal in `Prepared`/`Applying`/`Finalizing` is still refused; only a stopped `pending/delegated` record is inspectable.

`git2 add <pathspec>...` and `git2 add -A` run `git add` inside the caller's directory. When git2 owns the stopped record, the original `before_view` stays active, `--abort` still restores the pre-operation state, and no extra oplog operation is appended. `git2 rm <pathspec>...` runs `git rm` inside the record but refuses to delete a conflicted file whose live bytes match no index stage (save the edits or use `--cached`). `git2 commit [-m ...] [--amend] [--no-edit]` runs `git commit`; completing a merge, cherry-pick, or revert finalizes the record exactly like `--continue`, while a commit at an interactive rebase `edit` stop keeps the record active. Hooks follow the same policy as `--continue` (Git runs them; `--no-verify` skips). When ordinary Git started the operation, `add` is a direct `git add` passthrough; `rm` and `commit` refuse with a hint to finish with the tool that started it.

`restore`, `checkout`, `switch`, `reset`, `stash`, `clean`, `mv`, `add -p`, and every other mutating command remain refused with the next `git2 add` / `--continue` / `--abort` step. Empty, NUL-containing, leading-dash, `ext::`, and private `refs/git2/` / `.git/git2` arguments are refused before mutation. Missing `git` on `PATH` is an explicit error.

### `git2 merge`

```text
git2 merge [--ff-only | --no-ff] [-m <msg>] <commit>
git2 merge --continue
git2 merge --abort
```

Fast-forward or `--no-ff` merge commits are recorded as one undoable operation. `--ff-only` refuses a divergence without mutating anything. Clean output is `merge <commit> at view <view> as operation <op>`, or `merge <commit>: already up to date at view <view>`.

### `git2 rebase`

```text
git2 rebase [--onto <newbase>] [--json] <upstream> [<branch>]
git2 rebase -i [--autosquash] [-x|--exec <cmd>]... [--root] [--update-refs]
              [-r|--rebase-merges[=<mode>]] [--onto <newbase>] [<upstream> [<branch>]]
git2 rebase --continue | --abort | --skip | --edit-todo
```

Runs a rebase through installed Git. A non-interactive rebase with no `-i` behaves as before: `--onto` replays onto `<newbase>`, an optional `<branch>` is checked out first, and each `--continue` may stop again at a later commit. The record stays pending until Git finishes, then one operation is appended with the original pre-rebase view.

`-i`/`--interactive` leaves the user's normal `GIT_SEQUENCE_EDITOR` and `GIT_EDITOR` in place (no non-interactive editor variables), so the todo list is edited exactly as Git would edit it. `--autosquash` moves `fixup!`/`squash!` commits under their target (as in Git, it requires `-i`), `-x`/`--exec <cmd>` inserts `exec <cmd>` after each entry, `--root` rebases all reachable commits to the root, `--update-refs` moves local branches that point at rebased commits, and `-r`/`--rebase-merges[=<mode>]` preserves merge commits (`--rebase-merges=rebase-cousins` forwards a mode). `--onto <newbase> <upstream>` and an optional trailing `<branch>` are supported.

Interactive stops are explicit:

- a conflict prints the raw unmerged paths, keeps `pending/delegated` active, and exits 1; stage resolutions with `git2 add` and run `--continue`, or run `--abort`;
- an `edit` (or `break`) stop exits 0 like Git, keeps the pending record and `.git/rebase-merge/`, and `--continue` resumes; `git2 commit --amend` works during the stop and keeps the record active;
- `--skip` drops the current patch and continues;
- `--edit-todo` opens the sequence editor and keeps the pending rebase; it prints that the rebase is still active;
- `--abort` restores the exact pre-rebase view, including untracked files, without running `git rebase --abort`;
- `--quit` is refused because it would orphan the pending record; use `--abort` or ordinary `git rebase --quit`.

A finished interactive rebase records one undoable `git2:rebase -i ...` operation whose `before_view` is the original pre-rebase state. `--json` cannot be combined with `-i` or `--edit-todo` (exit 2) because the interactive session writes to the terminal; a non-interactive rebase keeps the usual `--json` outcome.

### `git2 cherry-pick`

```text
git2 cherry-pick <commit>...
git2 cherry-pick --continue
git2 cherry-pick --abort
```

Applies commits or commit ranges such as `A..B` in order. Later conflicts keep the original record active across multiple continues.

### `git2 revert`

```text
git2 revert <commit>...
git2 revert --continue
git2 revert --abort
```

Reverts commits natively in the same conflict-recoverable transaction. Conflicts offer `git2 add` / `git2 rm` followed by `--continue`, `--skip`, or `--abort`.

### `git2 rerere`

```text
git2 rerere [clear | forget <pathspec>... | diff | remaining | status | gc]
```

Native Reuse Recorded Resolution operating on Git's standard `<common_dir>/rr-cache/` and `<git_dir>/MERGE_RR` with Git-compatible normalized SHA-1/SHA-256 conflict-ID hashing (`rerere.enabled`, `rerere.autoUpdate`, `gc.rerereResolved`, `gc.rerereUnresolved`). `.git/rr-cache/` is never deleted or rewound by `git2 undo` or `--abort`.

## Beyond-Git stacked & history workflows (`absorb`, `restack`, `split`, `squash`)

All four run natively offline (`PATH=""`), use standard Git objects/refs with zero custom ref namespaces, support `--dry-run` and `--json` (`schema_version: 1`), and record one atomic undoable operation (`git2 undo`).

### `git2 absorb`

```text
git2 absorb [-b|--base <rev>] [-r|--and-rebase] [-a|--all] [-f|--force] [-n|--dry-run] [--max-stack <n>] [--json]
```

Routes staged (or `--all` tracked) hunks into the unique earlier unpushed commit in the mutable stack that owns those lines as `fixup!` commits, or folds them immediately with `--and-rebase`. Ambiguous hunks touching multiple stack commits are never guessed: they remain unabsorbed and are reported with competing commit OIDs. Refuses commits reachable from `refs/remotes/*` unless `--base` or `--force` is passed.

### `git2 restack`

```text
git2 restack [--base <rev>] [-n|--dry-run] [--json] [<branch>...]
git2 restack --continue | --abort
```

Discovers stacked local descendant branches whose parent branch was amended or rebased (using private `.git/git2/` oplog + standard Git reflog provenance, with zero custom ref namespaces) and replays them in topological order without duplicating parent commits. Refuses before mutation if any target branch is checked out in another linked worktree or the worktree is dirty.

### `git2 split`

```text
git2 split [--target <rev>] [--first-message <msg>] [--second-message <msg>] [--update-refs] [-n|--dry-run] [--json] <path>...
```

Splits `HEAD` (or `--target <rev>`) into two sequential commits partitioned by `<path>...`, replaying descendants and updating stacked branches when `--update-refs` is set. Refuses dirty worktrees, merge commits, and degenerate 0%/100% splits before mutation.

### `git2 squash`

```text
git2 squash [--into <rev>] [-m|--message <msg>] [--no-edit] [--update-refs] [-n|--dry-run] [--json] [<rev>...]
```

Folds `HEAD` into `HEAD~1`, folds a commit range (`<from>..<to>`) into one commit, or squashes currently staged index changes directly `--into <rev>`, replaying descendants and updating stacked refs atomically.

## Patch commands (`apply`, `format-patch`, `am`)

All three execute natively in Rust with zero runtime `git` dependency (`PATH=""` verified). Clean `apply` mutations use the 4-phase `pending/active` journal; `--3way` conflicts and `am` series use `pending/delegated`; read-only checks and `format-patch` require neither adoption nor a transaction.

### `git2 apply`

```text
git2 apply [<apply args>...]
```

`--check`, `--stat`, `--numstat`, and `--summary` (without `--apply`) are read-only inspection forms: they need no adopted repository, write nothing, and do not touch the sidecar. Every other form is a native mutation: it requires an adopted repository, refuses a pending transaction or an in-progress Git operation, runs cleanly in `pending/active` (or `pending/delegated` when `--3way` conflicts occur), and appends one undoable `git2:apply ...` operation when the view changes. `-` reads the patch from stdin.

`--reject` and `--unidiff-zero` are refused because they can leave partial or inconsistent results; `--unsafe-paths` is refused because a patch could touch paths outside the worktree. `--3way` conflicts record stage 1–3 unmerged index entries and conflict markers, exit 1 with the raw conflict paths and recovery steps: resolve and run `git2 recover`, or run `git2 recover --rollback` to restore the pre-command view byte-for-byte. There is no `apply --continue`.

### `git2 format-patch`

```text
git2 format-patch [<format-patch args>...]
```

Read-only native `format-patch` emission (both `--stdout` and `.patch` files under cwd or `-o`). Patch files written to disk are ordinary files and later appear as untracked worktree entries; no recovery operation is recorded.

### `git2 am`

```text
git2 am [<am args>...]
git2 am --continue | --skip | --abort | --show-current-patch
```

Applies a mailbox series natively (updating `.git/rebase-apply/`, objects, index, worktree, and refs/reftable + reflogs) inside `pending/delegated` as one undoable `git2:am ...` operation. A conflict or failed patch exits 1 with hints and recovery steps. `--continue` and `--skip` keep the original pending record and `before_view`, so the final operation spans the whole series; `--abort` restores the pre-command view with git2 rollback cleanly offline. `--show-current-patch[=raw|diff]` is read-only.

Refused before mutation: no adopted repository, a pending transaction, an in-progress Git operation, `--quit` (it would orphan the pending record; use `--abort`), `-i`/`--interactive`, more than one lifecycle action, and extra arguments next to `--continue`/`--skip`/`--abort`.

## `git2 worktree`

```text
git2 worktree add [--no-adopt] [<git-worktree-add args>...] <path> [<commit-ish>]
git2 worktree list [<git args>...]
git2 worktree remove [-f|--force ...] [--discard-recovery] <worktree>
git2 worktree move [<git args>...]
git2 worktree prune [--discard-recovery] [<git args>...]
git2 worktree lock [<git args>...]
git2 worktree unlock [<git args>...]
```

All 7 `worktree` subcommands run natively in Rust offline (`PATH=""` verified); `add`, `remove`, and `prune` record the invoking worktree's view change in `pending/delegated`. A current-worktree pending transaction is refused first.

- `add` creates the admin directory (supporting both files and reftable ref storage), `.git` link, and checked-out tree natively without invoking `git`, then adopts every newly created worktree unless `--no-adopt`; it prints `adopted worktree <path> (<N> files, <B> bytes) as view <id>` or `added worktree <path> without adoption`. A branch created with `-b`/`-B` and the invoking worktree's own view change are undoable from that worktree.
- `remove` refuses to remove the current or main worktree, refuses when the target sidecar has a pending transaction, and exports the target sidecar before deleting its admin directory and worktree directory. The archive is written with mode `0700` to `<common>/git2-archives/worktree-<id>-<unix-seconds>.git2a` (non-ASCII/unsafe id bytes percent-encoded) and printed with the exact `git2 sidecar import <archive>` command. Pass `-f` (`--force`) to remove a dirty worktree and `-f -f` to remove a locked one; `--discard-recovery` skips archiving. An archive failure refuses removal before writing.
- `prune` inspects stale admin directories natively, exports any existing sidecars unless `--discard-recovery`, and removes the stale admin entries (`--dry-run` / `-n` reports candidates without archiving or writing).
- `move`, `list`, `lock`, and `unlock` run natively without spawning `git`. The sidecar lives in `<common>/worktrees/<id>/git2/`, so `move` preserves it automatically.

Archives are ordinary sidecar format; re-add the worktree, `cd` into it, and run `git2 sidecar import <archive>` to restore that worktree's history. Restore/remove/prune do not recreate removed worktree files or branch checkouts.

## `git2 bisect`

```text
git2 bisect start [--term-old <term>] [--term-new <term>] [--first-parent] [--no-checkout] [<bad> [<good>...]]
git2 bisect good|bad|old|new|skip [<rev>...]
git2 bisect reset [<commit>]
git2 bisect log|terms|visualize|view [<git args>...]
git2 bisect replay <logfile>
git2 bisect run <cmd>...
```

All `bisect` subcommands run natively offline (`PATH=""` verified, with `bisect run` spawning only the caller's test command):

- Mutating steps (`start`, marks, `skip`, `reset`, `replay`, `run`) require an adopted repository, refuse a pending transaction or an in-progress Git operation, validate positional revisions as commits before any write, compute reachability midpoints in Rust, and execute through the 4-phase journal using `Action::WritePseudoFile` (tag `15`), ref updates, and `switch::plan_checkout_only` (`run` journals via `pending/delegated`, leaving it active for `git2 recover --rollback` if interrupted). `--no-checkout`, `--first-parent`, and custom `--term-old`/`--term-new` terms are supported.
- Read-only `log`, `terms`, `visualize`, and `view` run natively (`visualize`/`view` render via `log::run`). `refs/bisect/*` and `BISECT_*` pseudo-state snapshots are captured so undo and rollback restore the byte-identical session and prior checkout. Native commands such as `status` and `commit` keep working during a session.

## `git2 submodule`

```text
git2 submodule status [<git submodule status args>...]
git2 submodule summary [<git submodule summary args>...]
git2 submodule init [<git submodule init args>...]
git2 submodule sync [<git submodule sync args>...]
git2 submodule add [<git submodule add args>...] <repository> [<path>]
git2 submodule update [<git submodule update args>...] [--] [<path>...]
```

Read-only (`status`, `summary`), config (`init`, `sync`), cleanliness validation, and local-path (`file://`, absolute, relative, local path) `add`/`update` run natively offline (`PATH=""` verified). Only remote transport URLs (`http://`, `https://`, `ssh://`, `git://`, SCP) in `add`/`update` delegate clone/fetch wire transport to installed Git with strict argv and the caller's directory.

- `status` and `summary` are native read-only commands. `init` and `sync` write `.git/config` and module `remote.*.url` entries natively via atomic `.lock` files; they are outside recovery views and not undoable.
- `add` is a superproject mutation recorded in `pending/delegated`. It refuses `ext::` URLs, NUL bytes, private `refs/git2`/`.git/git2` tokens, an existing worktree target, an existing `.git/modules/<name>` unless `--force`, a pending transaction, and an in-progress Git operation before running. `--name` and `-b`/`--branch` are supported natively (and remote clones honor `--reference`/`--depth`/`--jobs`). On success it prints `submodule add at view <id> as operation <op>` and notes that nested contents are outside recovery views.
- `update` is also a superproject mutation recorded in `pending/delegated`. It refuses `ext::` URLs in `.gitmodules`/`.git/config`, a symlinked submodule path, and any targeted checked-out submodule (recursively) with uncommitted changes before mutating (nested worktree contents are not captured, so an update could overwrite them). Local-path `--init`, `--recursive`, `--remote`, and pathspecs run natively; with no path arguments every index gitlink is a target.
- `foreach`, `deinit`, and `absorbgitdirs` are refused: they run arbitrary commands or delete/move nested repository history that git2 cannot restore.

Nested repository contents (`.git/modules/<name>` and the checked-out submodule files) are outside recovery views. `git2 undo` and `git2 recover --rollback` restore only the superproject (`index`, `.gitmodules`, gitlink, and refs). For an `add`, rollback may remove the worktree the command created when its `.git` file points inside `.git/modules` and the checkout is disposable; it always keeps `.git/modules/<name>`, so the nested history survives. Re-adding later needs `git2 submodule add --force` (or manual removal of the module directory). The command prints that note. A worktree with local commits, uncommitted changes, a missing absorbed `.git` file, or a `.git` directory is refused rather than deleted.

`submodule status`/`summary` output, exit status, and arguments are Git's. `git2 status` still reports gitlinks as opaque pinned pointers.

## Native local plumbing & `ls-remote`

```text
git2 config | rev-parse | reflog | grep | blame | describe | check-ignore
     | merge-base | ls-files | shortlog | fsck | archive [<args>...]
git2 ls-remote [<args>...]
```

All 12 local plumbing commands (`config` reads & writes, `rev-parse`, `reflog` show/exists, `grep`, `blame`, `describe`, `check-ignore`, `merge-base`, `ls-files`, `shortlog`, `fsck`, `archive`) run natively in Rust offline (`PATH=""` verified), with automatic pager wiring on `grep`, `blame`, `shortlog`, and `reflog`. Only `ls-remote` delegates to installed Git for remote wire transport. None of these commands touch `.git/git2/` recovery journals or sidecars:

- `config` writes (`--add`, `--replace-all`, `--unset`, `--unset-all`, `--rename-section`, `--remove-section`, `-e`/`--edit`, etc.) use atomic `.lock` files via lossless `gix::config::File` editing and are **not undoable** (`.git/config` is outside recovery views).
- `archive -o <file>` writes an ordinary archive file (`tar`/`tar.gz`/`zip`); `grep -O`/`--open-files-in-pager` may run a pager.
- Refused before running, with exit 2: `reflog expire|delete|drop` (would rewrite/delete history), `ls-remote --upload-pack`/`-u...` and `ext::` URLs (execute a caller program), `archive --remote`/`--exec` (fetch or execute remotely), and `fsck --lost-found` (writes `.git/lost-found`).

## Completion and manpages

```text
git2 completion bash|zsh|fish|elvish|powershell
git2 manpage <directory>
```

`completion` prints a completion script for the full command tree (including global options and `checkout`). `manpage` creates `<directory>` and writes `git2.1` plus `git2-<subcommand>.1` for every top-level command. Both work outside a repository and do not need installed `git`. The release tarball ships generated completions and manpages.

## Remote & network commands (delegated to `git`)

All remote/network commands invoke installed `git` using strict argument vectors (`-c protocol.ext.allow=never` and `--` argument barriers), never a shell, while rejecting `-`-prefixed values, `ext::` URLs, and `refs/git2/` refspecs. Unlike local commands, these commands require `git` on `PATH`. They work from linked worktrees too: Git runs with the linked worktree as its working directory, shared tracking refs and objects land in the common dir, and recovery metadata stays in that worktree's private sidecar.

### `git2 remote`

```text
git2 remote [-v|--verbose]
git2 remote add <name> <url>
git2 remote remove <name>
git2 remote rename <old> <new>
git2 remote get-url [--push] [--all] <name>
git2 remote set-url [--push] <name> <newurl> [<oldurl>]
```

Manages configured remotes in `.git/config`. On adopted repositories, `remove` and `rename` execute inside a delegated pending transaction so any deleted or renamed `refs/remotes/<name>/*` tracking refs are captured in `oplog` (`.git/config` itself stays outside v0.1 recovery views).

### `git2 clone`

```text
git2 clone [--branch <name>] [--origin <name>] [--no-adopt] [--max-file-mib <MiB>] [--] <url> [<directory>]
```

Clones `<url>` and automatically runs `git2 adopt --max-file-mib <MiB>` (default `100`) unless `--no-adopt` is passed. If the cloned repository uses an unsupported layout (such as submodules or files above the limit), the valid Git clone remains intact on disk while adoption explains why recovery storage was not created.

### `git2 fetch`

```text
git2 fetch [--all] [-p|--prune] [-t|--tags] [--] [<remote>] [<refspec>...]
```

Requires an adopted repository and delegates `git fetch` inside a delegated pending transaction. Updated tracking refs and tags are recorded as an undoable `git2:fetch` operation; an up-to-date fetch appends no operation, and clean offline/auth failures clear pending state automatically.

### `git2 pull`

```text
git2 pull [--ff-only | --merge | --rebase] [-p|--prune] [--] [<remote>] [<refspec>...]
```

Requires an adopted repository and defaults to `--ff-only`. Optional `--merge` (passes `--no-rebase --no-edit`) and `--rebase` wrap the pull in a conflict-recoverable delegated transaction:

- clean updates append an undoable `git2:pull` operation;
- non-fast-forward `--ff-only` refusals cleanly record any fetched tracking refs without leaving pending state stuck;
- merge or rebase conflicts (or interruptions) keep `.git/git2/pending/delegated` active so you can either resolve conflicts manually in Git and run `git2 recover` (stripping optional `REUC` resolve-undo extensions cleanly) or abort everything back to the pre-pull snapshot with `git2 recover --rollback`.

### `git2 push`

```text
git2 push [-u|--set-upstream] [--tags] [-d|--delete] [--force-with-lease | -f|--force] [-n|--dry-run] [--] [<remote>] [<refspec>...]
```

Refuses any pending transaction or refspec naming `refs/git2/`. Prints a clear notice on standard error (and stronger warning on `--force`) because commits already sent to a remote cannot be retracted by local `git2 undo`. On adopted repositories, any local tracking refs moved by the push record a `git2:push` operation explicitly marked non-undoable by `git2 undo`.
