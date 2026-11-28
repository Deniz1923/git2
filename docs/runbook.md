# Operations, Limitations, and Recovery Runbook

> [!WARNING]
> `git2` is experimental v0.1 software and is **not safe for important repositories**. Always evaluate in disposable clones and keep an independent backup before testing recovery flows.

## 1. What `git2` protects (and what it refuses)

`git2` only manages local, single-worktree, non-bare SHA-1 Git repositories on Linux whose Git metadata lives directly in the worktree's own `.git/` directory.

Before any mutation, `git2` validates supported repository invariants and **refuses before touching Git state or creating pending records** when it sees:

- linked worktrees, separate `GIT_DIR` / `core.worktree`, bare repositories, shallow clones, partial/promisor clones, reftable refs, or alternate object stores;
- SHA-256 object format;
- submodules / gitlinks in index or retained trees, split indexes, sparse indexes (`SKIP_WORKTREE` / `core.sparseCheckout`), resolve-undo (`REUC`) index extensions, unresolved merge conflicts, or in-progress `MERGE_HEAD` / `rebase-*` / `CHERRY_PICK_HEAD` / `REVERT_HEAD` / `BISECT_LOG` / `sequencer`;
- active external `filter=` clean/smudge/process drivers (`git2 add`, `git2 reset --hard`) or non-UTF-8 `working-tree-encoding`;
- active executable commit hooks **unless** you opt in with `git2.runHooks = true` / `--run-hooks`, or pass `--no-verify` to skip them; unsupported signing formats (`gpg.format=x509`, literal SSH `key::` keys), a non-UTF-8 `i18n.commitEncoding`, or `INTENT_TO_ADD` (`git add -N`) index entries during `git2 commit` / annotated `git2 tag -a`;
- pre-existing foreign `.git/*.lock` files (`index.lock`, `HEAD.lock`, `packed-refs.lock`, or target ref `.lock`);
- nested repositories, special files, and over-limit files during `git2 clean` (refused wholesale rather than skipped);
- legacy format `1` or format `2` `.git/git2/` recovery stores (which are left untouched on disk), and any non-empty `pending/` during `git2 gc`.

Ignored files, Git config files, reflogs, file ownership/ACLs/timestamps, and empty directories are outside the v0.1 recovery guarantee. Native ref mutations now **write** Git reflogs; those lines are append-only and are not captured in views.

## 2. Recovering from an interrupted `git2` command

Every native mutating `git2` command (`restore` (view and path forms), `clean -f`, `reset`, `undo`, `redo`, `add`, `commit`, `commit --amend`, `branch`, `switch`, `tag`) writes an immutable plan and pending state into `.git/git2/pending/` **before** touching Git's index, refs, `HEAD`, or working tree. Delegated network and history mutations (`fetch`, `pull`, `push`, `remote remove`/`rename`, `merge`, `rebase`, `cherry-pick`, `revert`) write `.git/git2/pending/delegated`. Opt-in hooks add `git2:pre-hook` / `git2:hooks` snapshots so hook-only mutations remain undoable.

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
- **Option B — Finish resolving conflicts manually in Git and record the result:**
  1. Resolve conflict markers, run `git add <files>`, and complete the merge (`git commit`) or rebase (`git rebase --continue`).
  2. Run `git2 recover`. Note: Git may add an optional `REUC` (resolve-undo) index extension when committing conflict resolutions; `git2 recover` strips `REUC` cleanly while preserving all stage-0 entries so the resulting view stays self-contained and undoable via `git2 undo`.

### Conflicted `git2 merge` / `rebase` / `cherry-pick` / `revert`

These commands delegate the conflict-prone step to installed Git. A conflict prints the unmerged paths (raw bytes) on standard error with the next steps and **exits 1**; this is an expected intermediate state, not data loss. `git2 recover --status` shows `phase: delegated` and `conflict state: present`.

- **Resolve and record one undoable operation:** resolve conflicts in Git (`git add <path>`, then finish the operation), then run `git2 <kind> --continue`. Multiple `--continue` calls are normal for a multi-commit rebase or cherry-pick range; the original pending record stays active until Git finishes, and the single appended operation keeps the original pre-command `before_view`.
- **Discard everything:** run `git2 <kind> --abort` (restores the exact pre-command view byte-for-byte without calling `git ... --abort`), or `git2 recover --rollback` if the process died. `git2 recover` after manual resolution strips an optional `REUC` index extension and finalizes one operation.
- Verify afterwards with `git fsck --full --strict` and `git2 oplog`.

### Remote `git2 push` notice

`git2 push` cannot undo changes already published to a remote repository; `git2 undo` explicitly refuses `git2:push` operations. Use `git2 restore --view <id>` only when you intentionally want to revert local state independently of the remote.

### Step 3: Resolve foreign locks or manual divergence

If ordinary `git` left a stale `.git/index.lock` or ref `.lock`, or edited files concurrently while `pending/` existed:

1. Confirm no other `git` or `git2` process is running.
2. Remove stale foreign lock files or decide whether Git's state should win.
3. If `git2 recover` refuses because live files/refs diverged during the crash, save an external copy of your working tree before reconciling manually.

## 3. Restoring an earlier state manually

1. List immutable operations newest-first:
   ```sh
   git2 oplog
   git2 oplog -n 20 --oneline
   git2 oplog --kind undo --since 2026-11-01
   ```
   Each record has `<operation-id> <unix-seconds> <kind> <before-view-id> -> <after-view-id>` followed by a `  summary:` line describing added/modified/removed files, index changes, ref changes, and HEAD movement. `--oneline` prints a 12-hex ID plus a compact summary. `--kind` matches exactly with or without the `git2:` prefix; `--since` accepts Unix seconds, `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM:SSZ`.
2. Preview changes without modifying anything (`--view` accepts a unique prefix of at least 8 hex characters):
   ```sh
   git2 restore --view <id|prefix> --dry-run
   ```
3. Apply the restore:
   ```sh
   git2 restore --view <id|prefix>
   ```
   Or undo/redo the latest eligible `git2` mutation directly:
   ```sh
   git2 undo --dry-run
   git2 undo
   git2 redo --dry-run
   git2 redo
   ```
   `undo`/`redo` are strict: they refuse on divergence, name the scopes, and print an exact `git2 restore --view <12-hex>` hint for the intended target view. They also refuse to cross a `git2 gc` horizon. Ref moves append `git2: undo`/`git2: redo`/`git2: restore` reflog lines rather than rewinding reflogs.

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
- Retire `git2` cleanly from a repository (first archive `.git/git2/` if you might still want past local views):
  ```sh
  tar -czf git2-sidecar-backup.tar.gz -C .git git2
  rm -rf .git/git2
  ```
  Removing `.git/git2/` does not affect ordinary Git commits, branches, objects, or remotes.

## 5. Working with opt-in hooks and signing

- Client hooks are off by default. An active `pre-commit`, `prepare-commit-msg`, `commit-msg`, or `post-commit` hook is refused with an opt-in hint. To run them, set `git2.runHooks = true` or pass `--run-hooks` to `git2 commit` / `git2 commit --amend` / `git2 switch`. `--no-verify` skips all commit hooks without an opt-in.
- With hooks enabled, commit writes `.git/COMMIT_EDITMSG`, snapshots the pre-hook state as a `git2:pre-hook` operation, runs the hooks, re-reads the message and index, and appends `git2:hooks`. A failing `pre-commit`/`prepare-commit-msg`/`commit-msg` leaves no commit but leaves hook mutations undoable with `git2 undo`. `post-commit` and `post-checkout` failures only print `warning: \`<hook>\` hook failed with exit status <n>` on standard error; the commit/switch still succeeds. Hooks stream their own output and have no timeout, so a hanging hook will block the command.
- Signing is governed by `commit.gpgSign`, `tag.gpgSign`, `tag.forceSignAnnotated`, and `gpg.format`. Use `commit -S[<keyid>]` / `--gpg-sign[=<keyid>]` or `--no-gpg-sign`, and `tag -s` / `tag -u <keyid>` (signed tags require `-m`). OpenPGP uses `gpg.program` (default `gpg`) and SSH uses `gpg.ssh.program` (default `ssh-keygen`) with `user.signingKey` naming a private-key file. `gpg.format=x509`, literal `key::` keys, and `gpg.ssh.defaultKeyCommand` are refused. A failed signer changes nothing because signing happens before the journal starts; verify results with `git verify-commit` / `git verify-tag`.
- `commit --amend` drops an old `gpgsig` / `gpgsig-sha256` header and adds a fresh signature only when signing is requested.
