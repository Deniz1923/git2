# CLI reference

The current binary exposes only implemented commands. Planned commands are documented in the roadmap, not accepted as no-op placeholders.

## Global behavior

```text
git2 <COMMAND>
git2 --help
git2 --version
```

Errors are written to standard error and return a non-zero exit status. Successful data/output is written to standard output. Repository discovery starts at the current directory and walks upward. The delegated `merge`, `rebase`, `cherry-pick`, and `revert` commands additionally exit `1` on an unresolved conflict, after printing the conflict paths and the `--continue` / `--abort` next steps on standard error; the pending transaction stays active.

The supported repository commands are available on Unix builds. Linux is the tested target. Local commands need no installed `git` binary at runtime; delegated history/network commands do. Opt-in signing programs (`gpg`, `ssh-keygen`) and opt-in client hooks are the only other external programs local commands may run.

Native ref mutations write Git reflog entries under `core.logAllRefUpdates = true` (default: `HEAD`, `refs/heads/*`, `refs/remotes/*`, `refs/notes/*`), `always` (all refs, including tags), or `false` (only append to logs that already exist). Reflog identity comes from `GIT_COMMITTER_*` then `user.*`; non-commit mutations use a deterministic `git2 <git2@localhost>` fallback when no identity is configured. Reflogs are append-only history: `undo`, `redo`, and `restore --view` append `git2: undo <12-hex>`, `git2: redo <12-hex>`, or `git2: restore <12-hex-view-id>` lines rather than rewinding earlier ones. Reflogs are not part of recovery views.

## `git2 adopt`

```text
git2 adopt [--max-file-mib <MiB>]
```

Creates the first private recovery baseline in `.git/git2/`.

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

Format 1 and format 2 sidecars are refused, not upgraded or removed. To start a new format 3 store, first preserve the old directory separately; see the [format notes](recovery-format.md#status-and-compatibility).

Captured baseline and checkpoint views can be previewed and applied with `git2 restore --view <id> [--dry-run]`. Eligible regular files are streamed through an incremental SHA-256 hasher and zlib encoder into create-only CAS temporaries before publication. Files above the persisted limit are refused before any sidecar bytes are written; a file that changes size, inode, or modification time during capture is refused rather than stored as torn content.

## `git2 checkpoint`

```text
git2 checkpoint
```

Requires an adopted repository. Explicitly captures the current supported state and prints the full 64-character lowercase-hex recovery view ID:

```text
checkpointed <file-count> files (<bytes> bytes) as view <64-hex-view-id>
```

Behavior:

- If the supported state changed since the last capture, it writes a new immutable view and appends one `git2:checkpoint` operation whose `before` is the previously selected view.
- If nothing changed, it returns the same view ID as the current view and appends no operation.
- It requires an adopted repository and refuses before creating a sidecar in an unadopted one.
- git2 does not monitor ordinary Git in the background. A checkpoint is an explicit snapshot taken when the command runs; outside edits are otherwise imported by `status` or `oplog` as `external-git` operations.

Like adoption and automatic imports, a checkpoint also retains the current Git object closure in the private sidecar: OIDs from the physical loose and packed refs (including values shadowed by a newer loose ref and peeled OIDs in `packed-refs`), the object named by HEAD (or an unborn branch with no object), concrete stage-zero index blobs, and valid cache-tree entries. It follows tag, commit, and tree edges to retain their referenced objects. Retention only reads Git objects and writes canonical bytes into the private CAS; it does not create or change public refs or Git objects.

Scope and limits: checkpoint refuses indexes with resolve-undo (REUC) records and historical trees containing gitlink entries. Each retained object payload is bounded to 128 MiB, the map to 1,000,000 distinct Git objects, packed delta chains to depth 64 with a 128 MiB aggregate instruction budget, and the whole view to 64 MiB. A required object that is missing or over a limit refuses the checkpoint before a new view is exposed.

Earlier format 1 and format 2 stores are refused untouched; format 3 keeps the version 2 view/operation layout and stores CAS entries zlib-compressed on disk. Saved views can be restored later with `git2 restore --view <id>`, which rehydrates missing objects from the private CAS and runs through the 4-phase pending-transaction journal.

## `git2 status`

```text
git2 status [-z|--nul] [-M|--find-renames[=<n>]]
```

Shows a path-sorted two-column status derived from HEAD → index and index → worktree comparisons.

The internal status model uses familiar porcelain codes:

| Code | Meaning |
| --- | --- |
| `A` | Added |
| `M` | Modified |
| `D` | Deleted |
| `T` | Type changed |
| `R` | Renamed |
| `C` | Copied |
| `U` | Unmerged |
| `??` | Untracked |

Repository validation refuses an unresolved multi-stage index before status, so `U` is modeled but not currently part of the supported CLI path.

The first column is the index relative to HEAD; the second is the worktree relative to the index.

Options:

- `-z`, `--nul`: terminate each record with NUL. Path bytes are not quoted or transcoded and this is the required mode for robust scripting.
- `-M`, `--find-renames[=<n>]`: detect staged renames between HEAD and the index. With no value the similarity threshold is Git's default 50%. Values follow Git's `parse_rename_score`: bare digits are a fraction of ten (`-M9` is 90%, `-M100` is 10%), a trailing `%` makes the number a literal percentage (`-M100%` requires an exact rename), and a `.` restarts the fraction (`-M.9` is 90%). A parsed score of zero (`-M0`, `-M0%`) falls back to the 50% default. An invalid value is refused by the argument parser.

With `-M`, porcelain v1 renders a rename as `R  <source> -> <destination>`; with `-z` it renders `R  <destination>\0<source>\0`, and combined states such as `RM` are preserved. Non-`-z` output applies Git's full C-style quoting to **every** path field (spaces, tabs, newlines, control bytes, `"`, `\`, and bytes ≥ 0x80 become octal escapes) instead of writing raw bytes. Without `-M`, rewrite tracking is explicitly disabled: delete/add pairs are shown even when `status.renames` or `diff.renames` is set in config. Only HEAD→index rewrites are detected; index→worktree and intent-to-add renames are not, and no copy detection is exposed.

On an adopted repository, `status` first imports a changed current state as one `external-git` recovery operation, retaining the current Git object closure in the sidecar. On an unadopted supported repository, it only calculates status. External imports use the same bounded streaming capture as checkpoints.

## `git2 diff`

```text
git2 diff [--staged | --cached] [--stat] [<commit> [<commit>]] [--] [<path>...]
```

Prints a read-only Git-compatible unified diff to standard output. With no commit it compares the index to the working tree; `--staged`/`--cached` compares HEAD (empty tree when unborn) to the index. One commit compares that commit to the working tree (or to the index with `--staged`); two commits compare commit to commit. Untracked files are never shown, and worktree content is cleaned exactly as `git2 add` would clean it, so EOL-only changes under `core.autocrlf` do not appear.

Arguments before `--` are disambiguated as Git does: a value that resolves as a revision and does not exist as a path is a revision, the first non-revision starts the literal path list, and a value that is both (or neither) is refused. After `--`, every value is a literal CWD-relative file or directory. Revisions accept `HEAD`, branches, tags, full or unique abbreviated object IDs (at least four hex digits, loose or packed), and optional `~N`.

Output matches Git's unified format byte-for-byte: `diff --git a/<p> b/<p>`, mode changes, `index <7hex>..<7hex>[ <mode>]`, `---`/`+++`, three context lines, `\ No newline at end of file`, binary notices (NUL in the first 8000 bytes), and C-quoted paths with default `core.quotePath=true`. `--stat` emits Git's 80-column non-tty diffstat with insertion/deletion counts and byte sizes for binary files. It writes no files, opens no recovery store, and runs no installed `git`.

Refusals include more than two commits, `--staged` with two commits, ambiguous object-ID prefixes, unsupported revision syntax, conflicted/split indexes, and pathspecs escaping the worktree.

## `git2 show`

```text
git2 show [<object>]
```

Prints a read-only inspection of the object named by `<object>` (default `HEAD`). A commit prints the canonical header (including `Merge:` for merges), author and date, four-space-indented message, then the patch against its first parent (empty tree for a root commit); **merge commits print the header and message only, with no combined diff**. An annotated tag prints its own header, tagger/date, and message before the peeled target; trees list immediate entry names with a trailing `/` for subtrees; blobs print raw bytes.

The argument accepts `HEAD`, branches, tags, full or abbreviated object IDs, `~N`, `HEAD^{tree}`, and `HEAD:path`. Output is raw bytes on standard output; the command never mutates Git state and works in repositories that were never adopted.

## `git2 restore`

```text
git2 restore --view <id|prefix> [--dry-run]
git2 restore [--staged] [--worktree] [-s|--source <rev>] [--dry-run] [--] <path>...
```

The two forms are mutually exclusive. The whole-view form requires a recovery view ID from `adopt`, `checkpoint`, or `oplog`; the path form restores literal CWD-relative files or directories from the index, `HEAD`, or a revision.

Options:

- `--view <id|prefix>`: target recovery view to preview or apply. Accepts the full 64-character lowercase-hex ID or a unique prefix of at least 8 hexadecimal characters (uppercase is normalized). Unknown, non-hex, too-short, and ambiguous prefixes are refused before any change; output still reports the resolved full ID.
- `--staged`: restore index entries for the matched paths (source defaults to `HEAD`).
- `--worktree`: restore worktree files for the matched paths (source defaults to the index). With neither flag, `--worktree` is implied.
- `-s`, `--source <rev>`: revision whose tree supplies restored blobs (commit, annotated tag, tree, optional `~N`).
- `--dry-run`: validate the plan and emit one single-line byte-safe (`\"...\"`-escaped when needed) change line per affected object, worktree path, index, ref, `packed-refs`, or `HEAD`, writing nothing. Prints `no changes` for an empty plan.

Whole-view behavior:

- refuses before writes if a pending transaction exists, any required target view/CAS payload/retained Git object is missing or corrupt, a pre-existing foreign Git `.lock` exists for a touched metadata path, an ignored child blocks directory replacement, or an ignore-rule change creates an ambiguous or unverified entry transition;
- allows non-destructive path reclassification (such as a captured entry becoming ignored in the target, or an on-disk ignored file already matching a target tracked file byte-for-byte and mode-for-mode) without unnecessary worktree writes, while refusing differing obstructing ignored files;
- on apply, imports outside changes if needed, runs through the 4-phase pending-transaction journal, rehydrates missing Git objects into `.git/objects/` before publishing refs or index, swaps files/directories and D/F loose refs safely, leaves ignored files untouched, and appends one `git2:restore --view <id>` operation.

Path-form behavior:

- a directory pathspec covers every tracked path below it; paths absent from the source are removed from the index or deleted from the worktree as Git does, while untracked and ignored files are never touched;
- worktree writes reuse the `switch`/restore smudge conversion, executable bits, symlinks, and safe file↔directory swaps; index stat data is refreshed for rewritten paths in worktree-only mode (staged entries, modes, and OIDs stay unchanged);
- the complete target view is built from the current view with only matched paths replaced, planned through the same restore planner and committed through the 4-phase journal as a `git2:restore ...` operation, reversible with `git2 undo` (including byte-exact dirty-file restoration);
- apply prints `restored <N> path(s) at view <64-hex> as operation <64-hex>`; `--dry-run` writes nothing.

Path-form refusals include pathspecs matching nothing, unmerged or intent-to-add index entries, untracked paths blocking a file↔directory swap, invalid sources, and the existing restore refusals (pending transaction, foreign locks, diverged live view, missing/corrupt CAS, ignored obstructions, nested repositories).

## `git2 recover`

```text
git2 recover [--status | --rollback]
```

Operates on `.git/git2/pending/` even when an interrupted mutation leaves the working tree or Git metadata in a partial layout.

Modes:

- `--status`: read-only inspection of any active pending transaction (`tx_id`, phase, command, before/target views, progress, and deterministic operation ID), leaving sidecar state untouched;
- `--rollback`: rolls back an un-selected (`Prepared`, `Applying`, or `Finalizing`) transaction to its durable `before` view by verifying the pre-state (`Prepared`) or reversing applied actions in reverse order up to `next_action`, refusing after recovery `HEAD` has already moved;
- default (no flags): idempotently reconciles any interrupted transaction—aborting cleanly if `Prepared`, resuming and finalizing if `Applying`/`Finalizing`, or cleaning pending state without duplicating history if recovery `HEAD` already selected the deterministic operation ID. Foreign Git locks, live divergence, or sidecar corruption are refused untouched.

## `git2 oplog`

```text
git2 oplog [-n|--max-count <n>] [--oneline] [--kind <kind>] [--since <time>]
```

Requires an adopted repository. When no transaction is pending, it imports external changes if needed (retaining the current Git object closure, like `status` and `checkpoint`), then prints immutable operations newest first. When a pending transaction exists, it prints a warning to standard error, skips external-change import, and displays the last durable history read-only. The walk is horizon-aware: a `git2 gc` collection stops the parent chain at the oldest kept operation rather than reporting a pruned parent as corruption.

Options:

- `-n`, `--max-count <n>`: limit the number of *matching* entries (newest first); `0` prints nothing.
- `--kind <kind>`: match the rendered kind exactly after stripping an optional `git2:` prefix, so `--kind undo` equals `--kind git2:undo` and `--kind 'reset --hard HEAD'` matches that full command; `--kind reset` does not match `git2:reset --hard HEAD`.
- `--since <time>`: inclusive lower bound as Unix seconds (including negative values), `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM:SSZ` (UTC). Invalid dates and overflowing numbers are refused.
- `--oneline`: print `<12-hex-id> <unix-seconds> <kind> <summary>` for scripting.

Default output keeps the immutable record line and adds exactly one summary line after it:

```text
<64-char-operation-id> <unix-seconds> <kind> <64-char-before-view> -> <64-char-after-view>
  summary: files +A added (...), ~M modified (...), -R removed (...); index changed|unchanged; refs +A added (...), ~U updated (...), -D deleted (...); HEAD moved|unchanged
```

Path lists are byte-sorted, escaped with Git C-style quoting, and truncated to the first five names followed by `... and N more`. The compact `--oneline` summary is `files+A/~M/-R,index:changed|same,refs+A/~U/-D,head:moved|same`; kinds containing spaces still occupy more than four whitespace fields. Summaries read each entry's before/after views, so a missing or corrupt referenced view now refuses the command.

Kinds currently include:

- `adopt`;
- `external-git`;
- `git2:checkpoint`, emitted by `git2 checkpoint`;
- `git2:restore --view <id>` and `git2:restore ...` for path restores;
- `git2:reset --<mode> <rev>`, emitted by `git2 reset`;
- `git2:add ...`, emitted by `git2 add`;
- `git2:clean`, emitted when `clean -f` removes files;
- `git2:commit`, emitted by `git2 commit`; `git2:commit --amend` for amends;
- `git2:branch ...`, `git2:switch ...`, `git2:tag ...`, emitted by branch, switch, and tag mutations (all undoable via `git2 undo`);
- `git2:merge ...`, `git2:rebase ...`, `git2:cherry-pick ...`, `git2:revert ...`, emitted by delegated history commands;
- `git2:fetch ...`, `git2:pull ...`, `git2:remote remove|rename ...` (undoable via `git2 undo`), with any embedded URL credentials (`scheme://user:pass@host`) redacted as `***`;
- `git2:push ...`, emitted when local tracking refs move during `git2 push` (explicitly refused by `git2 undo`);
- `git2:undo` and `git2:redo`;
- `git2:pre-hook` / `git2:hooks` snapshots taken when opt-in hooks run;
- other `git2:<command>` values in the format, reserved for future mutating commands.

An unchanged `checkpoint` does not append a new operation, so repeated identical saves leave `oplog` unchanged. Default output is not yet declared a stable porcelain format; `--porcelain` formats exist only for `storage` and `gc`.

## `git2 add`

```text
git2 add [--all] [--] [<path>...]
```

Requires an adopted repository and stages changes to `.git/index` transactionally (writing newly staged loose blobs before updating `index` via `.git/index.lock` and appending one `git2:add` operation).

Behavior:

- treats every `<path>` argument literally relative to the current directory (use `--` for leading `-` names; brackets, `*`, newlines, and non-UTF-8 bytes match verbatim with no pathspec globs);
- stages new, modified, and deleted entries (including directory trees and directory deletions), or pass `-A` / `--all` across the repository;
- applies built-in `.gitattributes` / `core.autocrlf` / `core.eol` text-to-Git conversions via `gix`, preserves executable bits and raw symlink targets without filtering;
- refuses active external `filter=` clean/process drivers, non-UTF-8 `working-tree-encoding`, ignored explicit targets (no `--force` in v0.1), nested `.git` directories, special entries, and pre-existing foreign `.git/index.lock` files without touching Git state.

## `git2 clean`

```text
git2 clean [-n|--dry-run] [-f] [-d] [--] [<path>...]
```

Requires an adopted repository and removes present non-ignored untracked worktree entries. Without `-f` (and with `-n` even together with `-f`) it is a read-only preview printing `Would remove <path>` / `Would remove <dir>/` and writes nothing; with `-f` it prints `Removing <path>` / `Removing <dir>/` and appends one undoable `git2:clean` operation after capturing every removed file in the pre-operation view.

Paths are literal and relative to the current directory (use `--` for leading `-`). Without `-d`, files inside wholly-untracked directories are left alone; with `-d` those directories are removed recursively and reported as one line. Ignored files are never removed and `-x`/`-X` are rejected. Output uses Git's default quoted, CWD-relative paths with no summary line. `git2 undo` restores removed file bytes, executable bits, and symlinks; empty untracked directories removed by `-d` are not recreated.

Refusals before any mutation include unadopted repositories, pending transactions, foreign locks, nested Git repositories, special files, eligible files above the capture limit, and an attempt to remove the current working directory with `-d`.

## `git2 commit`

```text
git2 commit -m <message> [-S[<keyid>]] [--no-gpg-sign] [--run-hooks] [--no-verify]
git2 commit --amend (-m <message> | --no-edit) [-S[<keyid>]] [--no-gpg-sign] [--run-hooks] [--no-verify]
```

Requires an adopted repository and creates a root or single-parent commit from the stage-zero index snapshot on detached `HEAD` or the leaf branch referenced by `HEAD`. A successful native commit appends Git-compatible reflog entries for `HEAD` and the checked-out branch (`commit: <subject>` or `commit (initial): <subject>`) as part of the same pending transaction.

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
- A failing `pre-commit`, `prepare-commit-msg`, or `commit-msg` aborts without committing and leaves hook mutations recoverable via `git2 undo` or `git2 restore --view`. `post-commit` runs after success and only warns on failure (`warning: \`<hook>\` hook failed with exit status <n>` on standard error).
- Hooks resolve from `core.hooksPath` or `.git/hooks/`, run only when executable, and receive Git's hook environment with stdout/stderr streamed through.

`commit --amend`:

- Requires a non-unborn `HEAD`; exactly one of `-m <message>` or `--no-edit` is required (no editor is available). `--no-edit` without `--amend` is an error.
- The new commit takes its tree from the current index, keeps the original parent list (root stays root, merge keeps all parents) and the original author line byte-for-byte, and gets a freshly resolved committer. `-m` normalizes the message like plain `commit` and drops an obsolete `encoding` header; `--no-edit` preserves the original raw message bytes and all extra headers including `encoding`. Stale `gpgsig` / `gpgsig-sha256` headers are always dropped and a fresh signature is added only when signing is requested (signed commits can be amended).
- Refuses an unborn `HEAD`, a tree equal to the first parent's tree, blank/NUL messages, ITA/REUC entries, in-progress Git operations, and foreign locks. It appends a `commit (amend): <subject>` reflog line and records a `git2:commit --amend` operation; the pre-amend commit and tree remain retained so `git2 undo` restores the old tip, index, and worktree even after Git object pruning.
- Output: `amended <commit> (tree <tree>) at view <view> as operation <operation>` (plain commit prints `committed …`).

## `git2 log`

```text
git2 log [-n|--max-count <n>]
```

Reads bounded first-parent commit history starting from `HEAD` (default `50`, maximum `10000`).

Behavior:

- prints commit ID, author, formatted date/offset, and indented message payload byte-safely to standard output;
- refuses pending transactions, counts above `10000`, unborn `HEAD`, parent cycles, or missing/corrupt parent commits rather than silently truncating history.

## `git2 branch`

```text
git2 branch [-v|--verbose]
git2 branch <name> [<start-point>]
git2 branch (-d|--delete | -D) <branch-name>
git2 branch (-m|--move) [<old-branch>] <new-branch>
```

Requires an adopted repository for mutating operations (listing is read-only) and runs every branch creation, rename, and deletion inside the 4-phase pending-transaction journal (`git2 undo`-capable).

Behavior:

- listing reads both loose `refs/heads/` and `.git/packed-refs`, marking the active branch (or `(HEAD detached at <short-id>)`) with `*`, and `-v` appends the 7-character OID and commit subject;
- create resolves `<start-point>` (default `HEAD`, supporting branches, tags with annotated tag peeling, 40-hex commit IDs, and `~N`) and refuses invalid names, duplicates, D/F ref collisions, and foreign ref locks;
- delete handles both loose and packed branches (refusing to delete the branch checked out at `HEAD` or targeted by another symbolic ref; `-d` verifies full ancestry reachability from `HEAD` across merge commits while `-D` deletes unmerged branches cleanly with full object rehydration on `git2 undo`);
- rename updates loose/packed refs, D/F swaps (`a` ↔ `a/b`), and `HEAD` when renaming the current branch;
- creation writes `branch: Created from <start-point as typed>`, rename moves the log to the new path and appends `Branch: renamed <old-ref> to <new-ref>`, and deletion removes the branch reflog (subject to `core.logAllRefUpdates`).

## `git2 switch`

```text
git2 switch [--run-hooks] <branch>
git2 switch [--run-hooks] (-c <new-branch> | -C <new-branch>) [<start-point>]
git2 switch [--run-hooks] (-d|--detach) [<commit>]
```

Requires an adopted repository and switches branches or detaches `HEAD` transactionally via 2-tree checkout (`source_tree` → `target_tree`) with dirty-worktree overwrite protection.

Behavior:

- preserves staged changes, unstaged edits, and untracked files on paths unchanged between `HEAD` and the target commit;
- refuses cleanly without touching `HEAD`, `.git/index`, or files if any staged modification, unstaged edit, mode change, untracked file, ignored file, or D/F shape collision would be overwritten;
- handles executables, symlinks, non-UTF-8 paths, file↔directory swaps, `.gitignore` transitions, and built-in EOL conversions, recording `git2:switch ...` operations reversible via `git2 undo`;
- appends `checkout: moving from <old> to <new>` to `logs/HEAD`; `-c` also writes `branch: Created from <start-point as typed>` and `-C` writes `branch: Reset to <start-point as typed>`. A no-op switch appends nothing.
- with `git2.runHooks = true` or `--run-hooks`, a successful switch runs `post-checkout <old-oid> <new-oid> 1` from the worktree root; failure produces a stderr warning and does not undo the switch. `reset`, `add`, and other local commands run no hooks.

## `git2 tag`

```text
git2 tag [-l|--list]
git2 tag <tag-name> [<target>]
git2 tag (-a -m <message> | -s -m <message> | -u <keyid> -m <message>) <tag-name> [<target>]
git2 tag -d <tag-name>
```

Lists tags across `refs/tags/` and `packed-refs` or performs undoable lightweight/annotated tag creation and deletion.

Behavior:

- lightweight tags create `refs/tags/<name>` pointing directly at the resolved commit/object OID;
- `-a -m <message>` creates an unsigned canonical Git tag object (reusing `GIT_COMMITTER_*` / `user.*` identity, refusing non-UTF-8 `i18n.commitEncoding`, blank messages, or foreign locks) and retains the tag object privately so `git2 undo` restores deleted tags even after Git object pruning;
- `-s` / `--sign` creates a signed annotated tag (implies `-a`) and `-u <keyid>` / `--local-user <keyid>` signs with an explicit key; both require `-m <message>` because there is no editor flow. Annotated tags also sign when `tag.gpgSign` or `tag.forceSignAnnotated` is set. Signing follows the same `gpg.format` / signer policy as `commit`, appends the signature armor to the tag payload, and verifies with `git verify-tag`; unsupported formats and signer failures are refused before mutation.
- With `core.logAllRefUpdates=always`, tag creation writes `tag: tagging <7-hex> (<commit subject>, <YYYY-MM-DD UTC date>)` to `logs/refs/tags/<name>`; `-d` removes that log. The default `true` policy does not create tag reflogs.
- `-d <tag-name>` removes loose or packed tags cleanly (stripping any peeled `^<oid>` line in `packed-refs`).

## `git2 reset`

```text
git2 reset [--soft | --mixed | --hard] [<commit>]
```

Requires an adopted repository and moves `HEAD` (or its current local branch ref when symbolic) to `<commit>`, leaving `ORIG_HEAD` unchanged. It appends `reset: moving to <rev as typed>` to `logs/HEAD` on every invocation (even a no-op) and to the current branch's reflog when its OID actually moves.

Modes:

- `--soft`: moves only `HEAD` or its target branch ref; leaves the index and working tree untouched;
- `--mixed` (default): moves `HEAD` or its branch and rebuilds `.git/index` from the target commit tree; leaves the working tree untouched;
- `--hard`: moves `HEAD` or its branch, rebuilds `.git/index`, and resets tracked working tree paths (overwriting colliding non-ignored untracked files cleanly so `undo` can recover them, preserving unrelated non-ignored untracked and ignored paths, and refusing ignored obstructions or nested repositories before mutation).

Target revisions:

- defaults to `HEAD` when `<commit>` is omitted;
- accepts `HEAD`, full 40-character SHA-1 commit IDs, unique abbreviated IDs of at least four hex digits (loose and packed; ambiguous prefixes are refused), local branch names (`refs/heads/<name>`), tag names (`refs/tags/<name>`, peeling annotated tags to commits and refusing ambiguous branch+tag names), and optional `<target>~N` suffixes up to `10,000` first-parent steps;
- refuses unborn targets, `^` / `@{...}` / `..` syntax, non-commit objects, and trees containing submodule gitlinks before mutating state.

## `git2 undo`

```text
git2 undo [--dry-run]
```

Non-destructively undoes the latest eligible completed `git2` mutation (`reset`, `restore`, path restore, `add`, `commit`, `commit --amend`, `clean`, branch/switch/tag mutations, delegated history operations, hook snapshots, `undo`, and `redo`) by restoring its durable `before` view through the 4-phase pending journal and appending one `git2:undo` operation. Running `git2 undo` again undoes that undo, keeping the full history intact; `git2 redo` is the explicit counterpart.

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
git2 storage [--porcelain]
```

Read-only report of the private `.git/git2/` footprint. Under the advisory lock it prints file counts and on-disk bytes for `cas/`, `views/`, `operations/`, pending files, top-level control files, and totals, plus the retained Git-object subset and reachable/unreachable byte split. Reachability starts at recovery `HEAD`, follows the horizon-aware operation chain, includes both views of every kept operation and all CAS payloads and retained objects they reference, and honors active pending records. Retained-object bytes are a documented subset of `cas_bytes`, not an addition to totals. It never modifies the sidecar.

Human output is one line per key (`cas:`, `views:`, `operations:`, `retained objects:`, `pending:`, `top-level:`, `total:`, `reachable:`, `unreachable:`). `--porcelain` emits stable `key value` lines in this order: `cas_count`, `cas_bytes`, `views_count`, `views_bytes`, `operations_count`, `operations_bytes`, `retained_objects_count`, `retained_objects_bytes`, `pending_count`, `pending_bytes`, `top_count`, `top_bytes`, `total_count`, `total_bytes`, `reachable_bytes`, `unreachable_bytes`.

## `git2 gc`

```text
git2 gc [--dry-run] [--keep-last <N> | --keep-days <days>] [--porcelain]
```

Explicitly removes unreachable recovery records; it never prunes silently. It verifies every `cas/`, `views/`, and `operations/` record (decode, digest, and compressed CAS verification) before the first write and refuses with zero deletions on any failure. It also refuses before writing if `pending/` is non-empty (including debris), the store is not format 3, a horizon flag is invalid, or a horizon pointer names an operation outside the current chain.

Without a keep flag it deletes only unreachable operations, views, and CAS payloads. `--keep-last N` keeps the N most recent operations (minimum 1); `--keep-days D` keeps the contiguous prefix from HEAD whose timestamps are within D days. The selected HEAD is always kept. The oldest kept operation is recorded durably in the additive `.git/git2/horizon` file before deletion, and `oplog`, `undo`, and `redo` stop at or refuse to cross it. `--dry-run` computes the identical plan without taking the advisory lock or touching a byte. Deletion order (horizon, operations oldest-first, views, then unreferenced content) makes interrupted runs safely resumable; `GIT2_GC_FAILPOINT=io:<after_horizon|before_delete:N|after_delete:N|after_complete>` injects errors in debug builds.

Human output reports removed counts and bytes saved, before/after totals matching `git2 storage`, and `horizon: <64-hex | ->`. Porcelain keys are `dry_run`, `operations_removed`, `views_removed`, `cas_removed`, `bytes_removed`, `before_files`, `before_bytes`, `after_files`, `after_bytes`, `horizon` (`-` when none).

## `git2 debug hash-object`

```text
git2 debug hash-object <path>
git2 debug hash-object --stdin
```

Hashes bytes as a Git blob and prints the full 40-character SHA-1 ID. This command is read-only: no repository is required and no object is written. `--stdin` conflicts with a path. Only blob hashing is exposed.

## `git2 debug cat-object`

```text
git2 debug cat-object <full-sha1>
git2 debug cat-object --type-only <full-sha1>
```

Reads a loose or packed object from the discovered repository. This command is read-only; by default it prints raw object payload bytes to standard output.

Options:

- `-t`, `--type-only`: print `blob`, `tree`, `commit`, or `tag` instead of payload bytes.

Only full 40-character object IDs are accepted.

## Delegated history commands (require installed `git`)

These commands validate preconditions locally, import external changes, write `pending/delegated` with redacted command text, then delegate the conflict-prone work to installed `git` with strict argv, `-c protocol.ext.allow=never`, and non-interactive editors (`GIT_EDITOR=true`, `GIT_SEQUENCE_EDITOR=true`, `GIT_MERGE_AUTOEDIT=no`). A clean result captures an after-view and appends one undoable `git2:<kind> ...` operation. A conflict leaves the pending record active, prints the unmerged paths as raw bytes on standard error with next steps, and **exits 1**:

```text
<kind> <detail> stopped with conflicts in:
  <unmerged path bytes>
Resolve them with `git add <path>`, then run `git2 <kind> --continue`; or run `git2 <kind> --abort` to restore view <64-hex>
```

Resolve with `git add` and run `--continue`, or discard with `--abort`. `--continue` reuses the original pending record so the finished operation keeps the original `before_view`; `--abort` restores that view byte-for-byte (including dirty untracked files) without calling the matching `git ... --abort`. `git2 recover --status` shows `phase: delegated` and `conflict state: present`; `git2 recover` finalizes a Git-resolved conflict as one operation and `git2 recover --rollback` restores the pre-command view.

All four require an adopted repository with no active git2 pending record and no foreign in-progress Git merge/rebase/cherry-pick/revert/sequencer state. Empty, NUL-containing, leading-dash, `ext::`, and private `refs/git2/` / `.git/git2` arguments are refused before mutation. Missing `git` on `PATH` is an explicit error.

### `git2 merge`

```text
git2 merge [--ff-only | --no-ff] [-m <msg>] <commit>
git2 merge --continue
git2 merge --abort
```

Fast-forward or `--no-ff` merge commits are recorded as one undoable operation. `--ff-only` refuses a divergence without mutating anything. Clean output is `merge <commit> at view <view> as operation <op>`, or `merge <commit>: already up to date at view <view>`.

### `git2 rebase`

```text
git2 rebase <upstream>
git2 rebase --onto <newbase> <upstream>
git2 rebase --continue
git2 rebase --abort
```

Runs a non-interactive rebase. Each `--continue` may stop again at a later commit; the record stays pending until Git finishes, then one operation is appended with the original pre-rebase view. `--onto` replays onto `<newbase>`.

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

Reverts commits in the same delegated transaction. Conflicts offer `git add` / `git rm` followed by `--continue`, or `--abort`.

## Remote & network commands (delegated to `git`)

All remote/network commands invoke installed `git` using strict argument vectors (`-c protocol.ext.allow=never` and `--` argument barriers), never a shell, while rejecting `-`-prefixed values, `ext::` URLs, and `refs/git2/` refspecs. Unlike local commands, these commands require `git` on `PATH`.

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
