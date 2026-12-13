# Operations, Limitations, and Recovery Runbook

> [!WARNING]
> `git2` is experimental v0.1 software and is **not safe for important repositories**. Always evaluate in disposable clones and keep an independent backup before testing recovery flows.

## 1. What `git2` protects (and what it refuses)

`git2` manages non-bare SHA-1 and SHA-256 Git repositories on Linux. Linked worktrees and `git init --separate-git-dir` layouts are supported: each worktree keeps its own sidecar at `<git_dir>/git2/` (`.git/worktrees/<id>/git2/` for a linked one) while shared refs and objects resolve through the common dir. **Plain `git worktree remove` deletes that worktree's sidecar** — use `git2 worktree remove` / `git2 worktree prune` to archive it automatically, or export it first with `git2 sidecar export <archive>` (and restore later with `git2 sidecar import <archive>`) if its local operation history is still needed.

Before any mutation, `git2` validates supported repository invariants and **refuses before touching Git state or creating pending records** when it sees:

- bare repositories, symlinked or unrecognized `.git` entries, partial/promisor clones, alternate object stores, or mixed-hash repositories (`extensions.compatObjectFormat`);
- split indexes, non-cone sparse indexes, resolve-undo (`REUC`) index extensions, unresolved merge conflicts, or in-progress `MERGE_HEAD` / `rebase-*` / `CHERRY_PICK_HEAD` / `REVERT_HEAD` / `sequencer`. A `BISECT_*` session is supported: `git2 bisect` snapshots it and native commands keep running;
- a branch checked out in another worktree that the planned mutation would move or delete;
- nested or uninitialized submodules under the worktree; index/tree gitlinks themselves are supported as opaque pinned pointers, and sparse checkouts with a regular index work in cone and non-cone mode. `git2 submodule add`/`update` additionally refuse an existing worktree target or module directory (`--force` reuses the module directory), `ext::` URLs (in CLI args, `.gitmodules`, or `.git/config`), NUL bytes, symlinked submodule paths, and dirty targeted submodules (recursively) before mutating;
- repository-local external `filter=` clean/smudge/process drivers under default `git2.runFilters = auto` (pass `--run-filters` or set `git config --global git2.runFilters true`), or non-UTF-8 `working-tree-encoding`;
- active executable commit hooks **unless** you opt in with `git2.runHooks = true` / `--run-hooks`, or pass `--no-verify` to skip them; unsupported signing formats (`gpg.format=x509`, literal SSH `key::` keys), a non-UTF-8 `i18n.commitEncoding`, or `INTENT_TO_ADD` (`git add -N`) index entries during `git2 commit` / annotated `git2 tag -a`;
- pre-existing foreign `.git/*.lock` files (`index.lock`, `HEAD.lock`, `packed-refs.lock`, `shallow.lock`, or target ref `.lock`);
- nested repositories, special files, and over-limit files during `git2 clean` (refused wholesale rather than skipped);
- Format `4` recovery stores (upgrade explicitly with `git2 sidecar migrate [--pack]`, preserving all views and operations) and legacy format `1`, `2`, or `3` `.git/git2/` recovery stores (which are left untouched on disk), and any non-empty `pending/` during `git2 gc`. Use `git2 repack` / `git2 maintenance` instead of `git gc` when you want immediate `git2 undo` to stay available (`packed-refs` untouched).

Ignored files, Git config files, reflogs, file ownership/ACLs/timestamps, and empty directories are outside the recovery guarantee; ignored directories, including populated ones, are never removed by restore, undo, reset, switch, or clean. Native ref mutations **write** Git reflogs; those lines are append-only and are not captured in views. The one exception is `.git/logs/refs/stash`, captured verbatim in views so stash drops are undoable.

## 2. Recovering from an interrupted `git2` command

Every native 4-phase mutating `git2` command (`restore` (view and path forms, including `-p`), `clean -f`, `stash push`/`apply`/`pop`/`drop`, `reset`, `undo`, `redo`, `add` (including `-p`), `rm`, `mv`, `commit`, `commit --amend`, `branch`, `switch`, `tag`, clean `apply`, and single-step `bisect` `start`/marks/`skip`/`reset`/`replay`) writes an immutable plan and pending state into `.git/git2/pending/active` + `pending/plan` **before** touching Git's index, refs, `HEAD`, or working tree. Delegated network/history mutations and conflict- or child-process-capable workflows (`fetch`, `pull`, `push`, `remote remove`/`rename`, `merge`, `rebase` including `-i`, `cherry-pick`, `revert`, `apply --3way`, `am`, `bisect run`, `worktree add`/`remove`/`prune`, `submodule add`/`update`) write `.git/git2/pending/delegated`. `git2 init` is a repository-creation flow (create-new/fsync/rename plus optional adoption), not a pending transaction. Opt-in hooks add `git2:pre-hook` / `git2:hooks` snapshots so hook-only mutations remain undoable.

If a process crashes or is killed mid-command, other `git2` commands stop and instruct you to inspect `.git/git2/pending/`:

### Step 1: Inspect pending state (read-only)

```sh
git2 recover --status
```

This prints the transaction ID, phase (`prepared`, `applying`, `finalizing`, `committed`), command, `before` and `target` view IDs, action progress, and deterministic operation ID without altering anything.

### Step 2: Reconcile or roll back

- **To complete and clean up cleanly** (the normal choice):
  ```sh
  git2 recover
  ```
  - If the transaction died in `prepared` (before any Git mutation started), `git2 recover` removes the pending state and leaves the repository untouched at `before_view`.
  - If it died in `applying` or `finalizing`, `git2 recover` verifies locks/live state and finishes the remaining actions, selects the operation ID in `.git/git2/HEAD`, and cleans `pending/`.
  - If it died in `committed` (after `.git/git2/HEAD` moved), `git2 recover` simply finishes cleaning `pending/` without duplicating history.
- **To undo an unfinished transaction back to `before_view`** (allowed for un-selected native `prepared`/`applying`/`finalizing` states or `delegated` pull/fetch states, including unresolved merge or rebase conflicts):
  ```sh
  git2 recover --rollback
  ```
- **To verify ordinary Git integrity afterwards**:
  ```sh
  git fsck --full --strict
  ```

### Recovering conflicted `git2 pull --merge` or `--rebase`

If `git2 pull --merge` or `git2 pull --rebase` hits a merge/rebase conflict, `.git/git2/pending/delegated` remains active (`git2 recover --status` shows `phase: delegated` and `conflict state: present`):

- **Option A — Abort the conflicted merge/rebase and restore exact pre-pull files, index, and `HEAD`:**
  ```sh
  git2 recover --rollback
  ```
- **Option B — Resolve the conflict and record the result:**
  1. Resolve the conflict markers and run `git2 add <files>`.
  2. Run `git2 merge --continue` (or `git2 commit`) after `pull --merge`, or `git2 rebase --continue` after `pull --rebase`. If you finished with ordinary Git instead, run `git2 recover`. Note: Git may add an optional `REUC` (resolve-undo) index extension when committing conflict resolutions; `git2 recover` strips `REUC` cleanly while preserving all stage-0 entries so the resulting view stays self-contained and undoable via `git2 undo`.

### Conflicted `git2 merge` / `rebase` / `cherry-pick` / `revert` / `restack`

These commands run natively in Rust (`PATH=""` verified) using Git's standard conflict markers, `.git/rr-cache/` (`git2 rerere`), and the conflict-recoverable pending journal. A conflict prints the unmerged paths (raw bytes) on standard error with the next steps and **exits 1**; this is an expected intermediate state, not data loss. `git2 recover --status` shows `phase: delegated` and `conflict state: present`.

- **Resolve and record one undoable operation:** resolve the files, stage them with `git2 add <path>`, then run `git2 <kind> --continue`. Multiple `--continue` calls are normal for a multi-commit rebase or cherry-pick range; the original pending record stays active until Git finishes, and the single appended operation keeps the original pre-command `before_view`.
- **Discard everything:** run `git2 <kind> --abort` (restores the exact pre-command view byte-for-byte without calling `git ... --abort`), or `git2 recover --rollback` if the process died. If you staged a conflict resolution with `git add`, the `REUC` index extension is normalized back to the captured raw index *before* any in-progress file is removed, so the abort cannot get stuck. `REBASE_HEAD`, `MERGE_AUTOSTASH`, `SQUASH_MSG`, `MERGE_RR`, and rebase directories are cleaned; rerere data under `rr-cache/` is preserved; pre-existing `ORIG_HEAD` / `FETCH_HEAD` bytes are restored and Git-created ones removed. `git2 recover` after manual resolution strips an optional `REUC` index extension and finalizes one operation.
- Verify afterwards with `git fsck --full --strict` and `git2 oplog`.

### Interactive `git2 rebase -i`

`rebase -i` uses the same delegated record but keeps your normal `GIT_SEQUENCE_EDITOR` and `GIT_EDITOR` so you can edit the todo list:

- a conflict prints raw paths and exits 1; resolve with `git2 add`, then `git2 rebase --continue`, or discard with `git2 rebase --abort`;
- an `edit`/`break` stop exits 0 and leaves `.git/git2/pending/delegated` and `.git/rebase-merge/` active. amend with `git2 commit --amend`, then run `git2 rebase --continue`;
- a failed `--exec` command stops like Git; `git2 rebase --edit-todo` opens the sequence editor without finalizing, then `--continue` resumes;
- `--skip` drops the current patch and continues; `--abort` restores the exact pre-rebase view, including untracked files, without running `git rebase --abort`;
- `--quit` is refused because it would orphan the pending record. If you really want Git's quit behavior, run `git rebase --quit` and then reconcile the leftover `pending/delegated` explicitly.

A finished interactive rebase is one undoable `git2:rebase -i ...` operation with the original `before_view`; `git2 undo --dry-run` then `git2 undo` restores the pre-rebase tip and files.

### Conflicted `git2 apply` / `git2 am`

`git2 apply` with `--3way` and a conflicting mailbox in `git2 am` use the same delegated pending record. A conflict exits 1 with raw conflict paths and keeps `.git/git2/pending/delegated` active:

- **Resolve and record:** resolve the files, stage them with `git2 add`, then run `git2 recover` (for `apply`) or `git2 am --continue` (for an `am` series). `git2 am --skip` drops the current patch and continues with the next one.
- **Discard:** run `git2 recover --rollback` (or `git2 am --abort`) to restore the exact pre-command view. `git2 am --abort` uses git2 rollback and never runs `git am --abort`; `--quit` is refused because it would orphan the pending record.
- `git2 format-patch` is read-only; patch files it writes are ordinary untracked files and are not journaled.

### Interrupted `git2 bisect`

Single-step bisect operations (`start`, `good`/`bad`/`old`/`new`, `skip`, `reset`, `replay`) execute natively inside the 4-phase journal (`pending/active` + `Action::WritePseudoFile` tag `15`, skipping raw `BISECT_HEAD` on reftable because reftable stores it in the ref stack) and snapshot `BISECT_*` pseudo-state for undo/redo; `git2 bisect run` executes inside `pending/delegated` and spawns only the caller's test command:

- a normal wrong guess or session step can be undone with `git2 undo` (restores the previous checkout, `refs/bisect/*`, and `BISECT_*` pseudo-state);
- a killed step leaves `pending/active` or `pending/delegated`; run `git2 recover --rollback` to return to the pre-step view and pseudo-state, or `git2 recover` if the step actually finished;
- `git2 bisect log`, `terms`, `visualize`, and `view` are native read-only queries (`PATH=""`) that do not touch the journal;
- `git2 bisect run` inherits stdio for the caller's test command; Ctrl-C/kill during the run follows the same `pending/delegated` rollback path.

### Interrupted `submodule add` / `worktree add`

Both commands write `pending/delegated` with the paths they are about to create before executing (native local `worktree add`, local-path `submodule add`, or remote-URL `submodule add`), so a crash or conflict can be rolled back without guessing:

- `git2 recover --status` shows the pending record; `git2 recover --rollback` first checks that each created path is still a disposable absorbed worktree (its `.git` file points inside the right module/admin directory, it is unlocked, and it holds no unique commits or local changes), then removes the worktree the command created. The nested `.git/modules/<name>` directory and a linked worktree's admin directory are kept, so nested history is never destroyed. A refusal names the obstacle; save or remove it manually and retry.
- `git2 recover` after the command finished records the result instead of rolling back.
- `git2 submodule add`'s undo/rollback keeps `.git/modules/<name>` and prints a note; re-adding needs `--force` or manual removal of that module directory.
- If automatic adoption of a newly created worktree fails after creation succeeded, the worktree exists but is unadopted. The error names the path; run `git2 adopt` inside it (or `git2 sidecar import` from an archive) rather than expecting rollback to remove it.

### Rescue views and refused rollbacks

A delegated crash rollback is itself non-destructive. Before reversing any action, `git2 recover --rollback` captures the live pre-rollback state and, when it differs from the recorded `before` view, pins it with a `rollback-<16-hex-txid>` tag. The command prints:

```text
saved the pre-rollback live state as view <64-hex>; restore it with `git2 restore --view <64-hex>`
```

Use that view to recover work that existed only in the interrupted state (for example a half-resolved conflict or files Git created). Explicit `git2 <kind> --abort` is different: it preserves untracked files you created while resolving conflicts and does not write a rescue tag.

Rollback refuses before writing when it cannot prove safety. Do not delete locks or bypass the refusal; address the named obstacle:

- **Foreign Git lock (`*.lock`):** stop the other Git/editor process, confirm it is gone, and retry. git2 never removes an unattributed lock.
- **Recovery `HEAD` moved:** the pending record is not the selected history anymore. Run `git2 recover --status`, inspect `git2 oplog`, and use `git2 restore --view <id>` deliberately instead of forcing rollback.
- **Branch checked out in another worktree:** finish or abort the operation from that worktree, or use ordinary Git; git2 will not rewind a branch another worktree has checked out.
- **Created worktree/submodule holds local work:** commit, stash, or move the work aside, then remove the worktree with `git worktree remove --force` if appropriate and retry the rollback. The nested module/admin directory is kept either way.
- **Missing/corrupt `before` view or CAS:** restore the sidecar from `git2 sidecar export`/a backup; do not edit `.git/git2/` by hand.

### Stash recovery

`git2 stash push`, `apply`, `pop`, and `drop` are journaled as `git2:stash-*` operations. The stash list in `.git/logs/refs/stash` is captured verbatim in the pre-operation view and restored byte-for-byte by `git2 undo`, including after a drop (the dropped commit is retained as a root and survives `git reflog expire --expire=now --all` plus `git gc --prune=now`).

- To undo a drop or pop: `git2 undo --dry-run`, then `git2 undo`. The stash entry, `refs/stash`, and the reflog text return exactly as captured.
- If a stash command was interrupted: `git2 recover --status`, then `git2 recover` to finish or `git2 recover --rollback` to restore the pre-command view. Push and drop have dedicated failpoint coverage; a replayed reflog append is not duplicated and a short torn line is repaired.
- A malformed stash reflog (incomplete line, missing message tab, malformed OID/identity/timestamp/timezone, multi-line message, or NUL byte) is refused before any mutation. Repair it with ordinary Git first, then retry.
- `stash apply` refuses before mutation when a local change would be overwritten, a three-way merge would conflict, or an untracked file from the stash's `U` parent would be overwritten. Resolve or stash those changes and retry.
- In linked worktrees the stash list and `refs/stash` are shared through the common dir. A concurrent ordinary Git edit to the stash reflog is detected as view divergence and refused rather than merged.

### Concurrency and foreign-lock errors

Captures use the rebuildable `.git/git2/statcache` and compare HEAD, refs, index, and file metadata before and after the scan, retrying up to three times. Messages you may see:

- `repository changed during capture; retry` — repository state kept changing during the scan or diverged before `Applying`. Re-run when the other writer is idle; under sustained writes a command may refuse rather than succeed.
- `unknown Git lock <path> is present; wait for the other Git process to finish` — an ordinary Git `index.lock`, `HEAD.lock`, `packed-refs.lock`, or ref `.lock` existed at capture start. Wait for that process; do not delete an unattributed lock.
- `eligible file "<path>" changed while being captured` — a file changed size, inode, or mtime mid-stream; nothing torn was recorded.
- Corrupt or unknown-version stat caches are silently ignored and rebuilt; `git2.statCache=false` disables cache reads if you want every file re-hashed.

### Remote `git2 push` notice

`git2 push` cannot undo changes already published to a remote repository; `git2 undo` explicitly refuses `git2:push` operations. Use `git2 restore --view <id>` only when you intentionally want to revert local state independently of the remote.

### Step 3: Resolve foreign locks or manual divergence

If ordinary `git` left a stale `.git/index.lock` or ref `.lock`, or edited files concurrently while `pending/` existed:

1. Confirm no other `git` or `git2` process is running.
2. Remove stale foreign lock files or decide whether Git's state should win.
3. If `git2 recover` refuses because live files/refs diverged during the crash, save an external copy of your working tree before reconciling manually.

## 3. Restoring an earlier state manually

1. List immutable operations newest-first (optionally filtering by path):
   ```sh
   git2 oplog
   git2 oplog -n 20 --oneline
   git2 oplog --kind undo --since 2026-11-01
   git2 oplog --path src/main.rs
   ```
   Each record has `<operation-id> <unix-seconds> <kind> <before-view-id> -> <after-view-id>` followed by a `  summary:` line (and `  message:` when labeled via `git2 checkpoint -m <label>`). `--oneline` prints a 12-hex ID plus a compact summary (plus ` # <label>` when present). `--kind` matches exactly with or without the `git2:` prefix; `--since` accepts Unix seconds, `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM:SSZ`.
2. Inspect a saved view or compare views before restoring:
   ```sh
   git2 show --view <id|prefix>
   git2 show --view <id|prefix> path/to/file
   git2 diff --view <id|prefix> [<other-id|prefix>] [--stat] [-- <path>...]
   ```
3. Preview changes without modifying anything (`--view` accepts a unique prefix of at least 8 hex characters):
   ```sh
   git2 restore --view <id|prefix> --dry-run
   git2 restore --view <id|prefix> --dry-run -- path/to/file
   ```
4. Apply either a whole-view restore or a surgical path-scoped restore (which recovers deleted/overwritten untracked or uncommitted files without touching other edits, `.git/index`, `HEAD`, or refs):
   ```sh
   git2 restore --view <id|prefix>
   git2 restore --view <id|prefix> -- path/to/file
   ```
   Or undo/redo the latest eligible `git2` mutation directly:
   ```sh
   git2 undo --dry-run
   git2 undo
   git2 redo --dry-run
   git2 redo
   ```
   `undo`/`redo` are strict: they refuse on divergence, name the scopes, and print an exact `git2 restore --view <12-hex>` hint for the intended target view. They also refuse to cross a `git2 gc` horizon. Ref moves append `git2: undo`/`git2: redo`/`git2: restore` reflog lines rather than rewinding reflogs.
5. If a crash rollback printed a `rollback-<txid>` rescue view, recover work from the interrupted state with:
   ```sh
   git2 show --view <rescue-view-id>
   git2 restore --view <rescue-view-id> -- path/to/file
   ```
   Explicit `--abort` keeps untracked conflict-resolution files instead of writing a rescue view.
6. For partial line-level recovery before committing, use interactive patch mode:
   ```sh
   git2 restore -p -- path/to/file      # discard selected worktree hunks
   git2 restore -p --staged -- path     # unstage selected hunks
   git2 add -p -- path/to/file          # stage selected hunks
   ```
   Each completed session is one journaled operation, so `git2 undo` reverts the whole selection.

## 4. Inspecting and managing `.git/git2/` disk usage

`git2` deduplicates unchanged content via SHA-256 zlib-compressed CAS files under `.git/git2/cas/`, but **never prunes historical views or objects silently**. Capture and restore of eligible regular files stream through bounded memory; Git-object retention during capture still buffers individual objects up to 128 MiB.

- Inspect sidecar disk usage and reachability:
  ```sh
  git2 storage
  git2 storage --porcelain        # stable key value lines for scripts
  du -sh .git/git2/ .git/git2/cas/ .git/git2/views/ .git/git2/operations/
  ```
  `retained objects` bytes are a subset of `cas_bytes`; `reachable` / `unreachable` split the total by what the horizon-aware chain and pending state still reference.
- Preview collection exactly (no lock, no writes):
  ```sh
  git2 gc --dry-run
  git2 gc --dry-run --porcelain
  ```
- Prune explicitly, optionally with a keep policy:
  ```sh
  git2 gc
  git2 gc --keep-last 20
  git2 gc --keep-days 30
  ```
  `--keep-last` and `--keep-days` cannot be combined; `--keep-last` must be at least 1. The command verifies every record before deleting anything, refuses if `pending/` contains anything (including debris), and publishes the oldest kept operation in `.git/git2/horizon` before deletion. `oplog` then stops at that horizon and `undo`/`redo` refuse to cross it — use `git2 restore --view <view>` for an older kept view. In debug builds `GIT2_GC_FAILPOINT=io:after_horizon` (or `before_delete:N`, `after_delete:N`, `after_complete`) injects an error; re-running `git2 gc` finishes the interrupted job. Never hand-edit the `horizon` file.
- Audit sidecar integrity read-only (never acquires `lock` or modifies records; exits `5` on corruption):
  ```sh
  git2 verify
  git2 verify --json
  ```
- Verify the formal TLA+ protocol safety models (`PendingTransaction`, `DelegatedHistory`, `GcHorizon`, `LockConcurrency`) and runtime failpoint/recovery trace validation locally (requires Java 21+ and pinned `tla2tools.jar` `v1.7.4`):
  ```sh
  TLA2TOOLS_JAR=/tmp/tla2tools.jar bash scripts/verify-tla.sh
  ```
  See [spec/tla/README.md](../spec/tla/README.md) for the pinned checksum, state invariants, and trace schema.
- Export or import a verified sidecar archive (for example, before removing a linked worktree):
  ```sh
  git2 sidecar export ../worktree-sidecar.g2s
  git2 sidecar import ../worktree-sidecar.g2s
  ```
- Add, inspect, move, or remove linked worktrees with recovery-safe delegation:
  ```sh
  git2 worktree add -b topic ../topic
  git2 worktree list
  git2 worktree lock ../topic
  git2 worktree move ../topic ../moved-topic
  git2 worktree remove ../moved-topic
  git2 worktree prune
  ```
  `add` delegates to Git, then adopts each new worktree (unless `--no-adopt`) and prints its baseline view. The current worktree's before/after views are journaled, so a branch created with `-b`/`-B` is undoable from the invoking worktree afterwards. `list`, `lock`, `unlock`, and `move` are direct Git passthroughs; `move` leaves the sidecar in place because it lives in the admin directory `<common>/worktrees/<id>/`.

  Before `remove` (the named worktree) or `prune` (the ids Git reports with `git worktree prune --dry-run -v`) deletes an admin directory, `git2` exports that worktree's sidecar with the verified `git2 sidecar export` format to:

  ```text
  <common>/git2-archives/worktree-<id>-<unix-seconds>.git2a
  ```

  The `git2-archives` directory is created with mode `0700`. `<id>` is the admin directory name; bytes that are not ASCII alphanumeric, `-`, `_`, `.`, or space are percent-encoded in the archive filename (the printed path is authoritative). The command prints the archive path and the exact restore command, for example:

  ```text
  archived recovery sidecar to /repo/.git/git2-archives/worktree-topic-1760000000.git2a
  restore with: git2 sidecar import /repo/.git/git2-archives/worktree-topic-1760000000.git2a
  ```

  To restore, re-add the worktree (for example `git2 worktree add --no-adopt ../topic topic`), `cd` into it, and run the printed `git2 sidecar import <archive>`. `git2 verify` and `git2 oplog` then show the archived history. `--discard-recovery` skips archiving explicitly. Removal refuses before changing anything when the target is the current worktree, its sidecar contains a pending transaction, or archiving fails.
- Scripted / agent checkpoints & `--json` automation (`schema_version: 1`, lossless `{"utf8": ..., "hex": ...}` paths, exit codes `0`–`6`):
  ```sh
  git2 checkpoint -m "before agent pass" --tag agent-base --json
  git2 status --json
  git2 diff --view agent-base --stat --json
  git2 restore --view agent-base -- path/to/file --json
  git2 checkpoint --delete-tag agent-base --json
  ```
- Opt-in filesystem monitor & idle auto-checkpointing (`git2 watch`):
  ```sh
  git2 watch --debounce-ms 500 --max-checkpoints-per-min 12
  git2 watch --status [--json]
  git2 watch --stop [--json]
  ```
  `git2 watch` runs in the foreground, exposes `.git/git2/watch.sock` (`0600`, `SO_PEERCRED`-verified) for fast `fsmonitor` captures/`status`, records undoable `git2:watch` checkpoints during idle gaps (`git2 oplog --kind watch`), and yields cleanly to interactive `git2` commands via non-blocking `try_lock_optional` and `watch.lock` handshaking. Disable `fsmonitor` backends per repo with `git config git2.fsmonitor false`.
- Retire `git2` cleanly from a repository (first stop any `git2 watch` daemon with `git2 watch --stop`, and export or archive `.git/git2/` if you might still want past local views):
  ```sh
  tar -czf git2-sidecar-backup.tar.gz -C .git git2
  rm -rf .git/git2
  ```
  Removing `.git/git2/` does not affect ordinary Git commits, branches, objects, or remotes.

## 5. Color and pager

Native `diff`, `log`, `show`, `status`, `oplog`, and interactive patch output can be colored. Color is off when stdout is not a terminal unless you pass `--color=always`; `--no-color` wins over configuration. Configure it with `color.ui`, `color.diff.*`, `color.status.*`, `color.interactive.*`, `color.decorate.*`, `log.graphColors`, or git2's `git2.oplog.color.*`. `--word-diff=color` implies color. `-z`, `--json`, and other structured output are never colored.

Long output in `diff`, `log`, `show`, and `oplog` pages automatically on a terminal; `status` pages only when `pager.status` is set. The pager order is `pager.<command>`, `GIT_PAGER`, `core.pager`, `PAGER`, then `less` (with `LESS=FRX`/`LV=-c` supplied when unset). Use `--no-pager` to disable it for one command or `git config --global core.pager cat` to disable it persistently. `-p`/`--paginate` forces paging even when stdout is redirected. Quitting the pager early or closing the pipe is quiet (`0` with a pager, `141` otherwise), so `git2 log | head` never prints a panic.

## 6. Working with opt-in hooks and signing

- Client hooks are off by default. An active `pre-commit`, `prepare-commit-msg`, `commit-msg`, or `post-commit` hook is refused with an opt-in hint. To run them, set `git2.runHooks = true` or pass `--run-hooks` to `git2 commit` / `git2 commit --amend` / `git2 switch`. `--no-verify` skips all commit hooks without an opt-in.
- With hooks enabled, commit writes `.git/COMMIT_EDITMSG`, snapshots the pre-hook state as a `git2:pre-hook` operation, runs the hooks, re-reads the message and index, and appends `git2:hooks`. A failing `pre-commit`/`prepare-commit-msg`/`commit-msg` leaves no commit but leaves hook mutations undoable with `git2 undo`. `post-commit` and `post-checkout` failures only print `warning: \`<hook>\` hook failed with exit status <n>` on standard error; the commit/switch still succeeds. A state-changing `post-commit` or `post-checkout` hook is snapshotted as another `git2:hooks` operation after the transaction completes, so the first `git2 undo` removes the hook's edits before undoing the commit/switch; a silent hook appends nothing. Use `git2 restore --view <id>` to jump directly to an earlier snapshot. Hooks stream their own output and have no timeout, so a hanging hook will block the command.
- Signing is governed by `commit.gpgSign`, `tag.gpgSign`, `tag.forceSignAnnotated`, and `gpg.format`. Use `commit -S[<keyid>]` / `--gpg-sign[=<keyid>]` or `--no-gpg-sign`, and `tag -s` / `tag -u <keyid>` (with `-m`/`-F` or an editor for the message). OpenPGP uses `gpg.program` (default `gpg`) and SSH uses `gpg.ssh.program` (default `ssh-keygen`) with `user.signingKey` naming a private-key file. `gpg.format=x509`, literal `key::` keys, and `gpg.ssh.defaultKeyCommand` are refused. A failed signer changes nothing because signing happens before the journal starts; verify results with `git verify-commit` / `git verify-tag`.
- `commit --amend` drops an old `gpgsig` / `gpgsig-sha256` header and adds a fresh signature only when signing is requested.
