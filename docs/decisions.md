# Architecture decisions

This is a lightweight decision log. Entries describe durable choices that shape implementation and roadmap work. A changed decision should be amended with a new entry rather than silently rewriting history after the project has releases.

## Decision index

| ID | Decision | Status |
| --- | --- | --- |
| D001 | Stay compatible with ordinary Git repositories | Accepted |
| D002 | Make local recoverability the first differentiator | Accepted |
| D003 | Store recovery data below `.git/git2/`, never refs | Accepted |
| D004 | Use immutable SHA-256 CAS/views/operations | Accepted |
| D005 | Begin with core + CLI only | Accepted |
| D006 | Own local semantics and use `gix` for narrow plumbing | Accepted |
| D007 | Target Linux, SHA-1, single-worktree repositories first | Accepted |
| D008 | Preserve Git-style staging | Accepted |
| D009 | Capture non-ignored untracked files | Accepted |
| D010 | Import ordinary Git changes into the operation log | Accepted |
| D011 | Undo appends history; it never deletes history | Accepted |
| D012 | Refuse unsupported states rather than degrade silently | Accepted |
| D013 | Defer networking and initially delegate it to Git | Accepted |
| D014 | Do not silently prune recovery data | Accepted |
| D015 | Refuse legacy recovery stores and enforce private v2 storage | Accepted |
| D016 | Compress recovery CAS payloads with zlib in format 3 | Accepted |
| D017 | Sequence recovery proof before native add/commit, constrain journal, and check semantic index for undo | Accepted |
| D018 | Track delegated remote/network commands with `pending/delegated`, conflict-safe rollback, and non-undoable push | Accepted |
| D019 | Separate `switch` for branch/HEAD checkout from `restore` without an overloaded `checkout` command | Accepted |
| D020 | Explicit, verified `gc` with a durable retention horizon | Accepted |
| D021 | Delegate multi-step history commands over `pending/delegated` (amended by D053) | Amended |
| D022 | Explicit `redo`, short ID prefixes, and strict non-HEAD divergence policy | Accepted |
| D023 | Native reflogs are append-only and outside recovery views | Accepted |
| D024 | Sign commits and tags with external `gpg` / `ssh-keygen` programs | Accepted |
| D025 | Opt-in client hooks with durable pre-hook snapshots | Accepted |
| D026 | Stream CAS capture and restore with bounded memory | Accepted |
| D027 | Capture the stash reflog verbatim as a view ref entry | Accepted |
| D028 | Give each linked worktree its own recovery sidecar | Accepted |
| D029 | Treat gitlinks as opaque pointers and support sparse checkouts with a regular index | Accepted |
| D030 | Version recovery records by Git object format for SHA-256 repositories | Accepted |
| D031 | Rebuildable stat cache with bounded-retry consistency checks | Accepted |
| D032 | Amendment to D007: expanded repository support | Accepted |
| D033 | Additive operation labels, surgical view-path restore, read-only `verify`, and SHA-256 sidecar archives | Accepted |
| D034 | Canonical byte-safe `--json`, checkpoint tags, and structured exit codes | Accepted |
| D035 | TLA+ protocol specifications, runtime trace validation, and codec fuzzing | Accepted |
| D036 | Format 4 isolates linked-worktree private refs and refuses formats 1–3 | Accepted |
| D037 | Strict `checkout` shim over `switch`/`restore`, amending D019 | Accepted |
| D038 | Process-wide global options/context and `[alias]` expansion policy | Accepted |
| D039 | Shared revision and pathspec parsing on gix | Accepted |
| D040 | Generic delegation framework, delegated record v4 pseudo-state, and read-only plumbing policy | Accepted |
| D041 | Worktree sidecar archiving and bisect session handling | Accepted |
| D042 | Native color and automatic pager policy | Accepted |
| D043 | Interactive patch selection inside one journaled operation | Accepted |
| D044 | Submodule and interactive-rebase recovery boundaries | Accepted |
| D045 | Recorded created paths, rescue views, and refusal-first rollback | Accepted |
| D046 | Reftable through files-shaped views; sparse indexes expanded on read and collapsed on write | Accepted |
| D047 | Shallow boundary capture, graft-bounded retention, and `WriteShallow` journaling | Accepted |
| D048 | Trust policy for external filters (`git2.runFilters = auto`) and raw-byte offline recovery | Accepted |
| D049 | Format 5 FastCDC+zstd packed CAS, crash-safe `sidecar migrate`, and undo-safe native `repack` | Accepted |
| D050 | `statcache` v2 `fsmonitor` acceleration (trust-gated hooks) and opt-in `git2 watch` daemon | Accepted |
| D051 | Native local read-only plumbing and `range-diff` (M30) | Accepted |
| D052 | `Action::WritePseudoFile` (tag 15), native `config` writes, patches, `worktree`, `bisect`, and local `submodule` plumbing (M31) | Accepted |
| D053 | Native ORT merge/rebase/cherry-pick/revert sequencer, `git2-view\0\x06` conflict views, and native `rerere`, amending D021 (M32) | Accepted |
| D054 | Native zero-custom-ref `absorb`, `restack`, `split`, and `squash` workflows over the M32 sequencer (M33) | Accepted |

## D001 — ordinary Git remains the repository format

**Context:** A new VCS format would turn interoperability, hosting, migration, and tooling into the primary project instead of local recovery.

**Decision:** git2 reads and writes standard Git objects, refs, and index data. Git is the compatibility oracle.

**Consequences:** Git tooling and hosting remain usable. git2 must match subtle Git semantics and cannot simplify them by changing the public format.

## D002 — recoverability is the first differentiator

**Context:** Reimplementing Git commands alone has learning value but weak product value. Branching-model innovation would overlap mature systems and dramatically increase scope.

**Decision:** The first product proof is a complete, non-destructive local undo of a supported destructive operation.

**Consequences:** Pending transactions, view restoration, and failure injection outrank networking and broad command coverage.

## D003 — recovery metadata is a private sidecar

**Context:** Storing operation history under `refs/` risks accidental publication, especially through mirror pushes.

**Decision:** Store recovery data only below `.git/git2/`. Never create custom recovery refs.

**Consequences:** Recovery history is clone-local and not transferred by ordinary push/clone. Copying only the worktree or cloning elsewhere loses it. Backing it up requires including the Git directory.

## D004 — immutable SHA-256 recovery graph

**Context:** Recovery data needs deduplication, corruption detection, and stable references independent of Git’s SHA-1 object identity.

**Decision:** Hash raw CAS payloads, encoded views, and encoded operations with SHA-256. Keep those records immutable and select history through one mutable recovery HEAD.

**Consequences:** Unchanged bytes deduplicate and corruption is detectable. Garbage collection must be reachability-based. SHA-256 does not provide authentication.

## D005 — two crates until a real boundary appears

**Context:** The original scaffold split layers into crates before useful interfaces existed.

**Decision:** Keep a private core library and one CLI crate. Add crates only for independently useful, replaceable, or security-sensitive boundaries.

**Consequences:** Refactoring is cheaper and architectural claims follow working code. The core may contain several modules without artificial package boundaries.

## D006 — hybrid implementation boundary

**Context:** Implementing every pack, index, ignore, status, worktree, and network detail would delay the product proof. Delegating all semantics would reduce learning value and control over safety.

**Decision:** git2 owns object encoding, recovery semantics, product refusal policy, and transaction behavior. `gix` provides difficult local plumbing such as packed object lookup, index parsing, ignores, and status traversal.

**Consequences:** Dependency APIs influence implementation, but product invariants remain local and testable. Dependency behavior must still be differentially verified.

## D007 — narrow first compatibility target

**Context:** Linked worktrees, sparse/partial clones, submodules, SHA-256 repositories, and cross-platform filesystems each change what a complete view means.

**Decision:** v0.1 targets ordinary non-bare, single-worktree SHA-1 repositories on Linux and refuses known unsupported features.

**Consequences:** The product can prove one complete guarantee. Broader support requires its own restore/failure tests instead of removing checks.

## D008 — preserve Git-style staging

**Context:** Replacing the index with a new mental model would make interoperability and user expectations harder.

**Decision:** `git2 add`, status columns, commit input, and reset modes will preserve Git’s staging-area semantics.

**Consequences:** Index filters, pathspecs, modes, lockfiles, and conflict stages must be understood and tested. Simpler snapshot-only staging is rejected.

## D009 — include non-ignored untracked content

**Context:** A destructive worktree operation can remove valuable files that are not tracked. Capturing only refs/index/tracked files would make the undo claim incomplete.

**Decision:** Complete supported views include present non-ignored untracked files. Ignored files remain outside v0.1.

**Consequences:** Capture may be storage-heavy and needs file-size limits. Restore must remove/restore untracked paths carefully while preserving ignored files.

## D010 — external Git changes become operations

**Context:** Users will continue using ordinary Git. If git2 ignores those changes, its selected view becomes stale and the operation history is misleading.

**Decision:** Before relevant git2 commands, compare the current supported state with the selected view and append one `external-git` operation when it differs.

**Consequences:** The log remains coherent without replacing Git. There is no background monitoring, so multiple external actions between git2 commands collapse into one imported transition.

## D011 — undo is append-only

**Context:** Moving an operation pointer backward or deleting history makes redo and auditability fragile.

**Decision:** Undo restores an earlier view and appends a new operation with current state as `before` and target state as `after`.

**Consequences:** Undo can itself be undone. History grows until explicit garbage-collection policy exists.

## D012 — refusal beats partial safety

**Context:** A tool centered on recovery cannot silently skip state it does not understand.

**Decision:** Reject unsupported repository states, unsafe paths, corrupt records, special files, and oversized eligible files before mutation where possible.

**Consequences:** Early versions support fewer repositories. Errors and compatibility docs become part of the product interface.

## D013 — networking follows local safety

**Context:** Native Git transport, authentication, negotiation, and hosting compatibility are large independent projects and do not prove local undo.

**Decision:** Defer networking until after v0.1. The first implementation will invoke installed Git using argument vectors and verify that recovery metadata remains private.

**Consequences:** Git is a runtime dependency for future networking. Native protocol work may happen later only with a clear benefit.

## D014 — no silent recovery pruning

**Context:** Automatic pruning could destroy the exact state users expect a recovery tool to retain.

**Decision:** Never silently prune recovery data. Warn about size and later provide explicit reporting/garbage collection.

**Consequences:** Sidecars can grow until the user opts in. D020 defines the explicit, verified `git2 gc` that shows policy, publishes a horizon before deleting, and preserves everything reachable from operation history and pending state.

## D015 — owner-private recovery format 2

**Context:** The alpha sidecar did not persist capture limits, could encode data its own reader would reject, and depended on umask alone for privacy.

**Decision:** Use format 2 with an immutable capture policy, symmetric encoder/decoder limits, owner-private access, and strict sync errors. Reserve a versioned map for retained Git objects. Refuse v1 without rewriting it.

**Consequences:** Users of v1 must preserve their old store separately before adopting again. The object map is populated for new captures; views written before retention was implemented remain unchanged. The format 2 capture alpha is still not a restore or backup tool.

## D016 — format 3 zlib-compressed CAS storage

**Context:** Retaining complete Git object closures alongside worktree bytes in uncompressed CAS records inflates `.git/git2/` far beyond Git's compressed loose and packed object storage.

**Decision:** Bump the sidecar format marker to `3\n` and store `.git/git2/cas/` entries RFC 1950 zlib-compressed on disk while keeping `ContentId` as SHA-256 over the uncompressed payload bytes. Enforce bounded decompression, stream-end/trailing-byte checks, and uncompressed SHA-256 verification. Refuse format 1 and format 2 stores byte-for-byte untouched with archive instructions.

**Consequences:** Sidecar disk usage drops substantially without adding a silent garbage collector or complicating `ContentId` deduplication. Pre-release format 2 stores must be archived separately before adopting under format 3.

## D017 — recovery-first build order, constrained journal, and semantic index check for `undo`

**Context:** Building staging and commits before proving crash-safe restore and undo delays validation of git2's core differentiator, an unconstrained transaction journal risks over-engineering, and strict raw-byte `.git/index` checks on `git2 undo` would cause plain read-only `git status` calls to block undo after `git2 reset --hard`.

**Decision:** Sequence v0.1 recovery-first: build the pending-transaction journal (constrained to 4 phases — `Prepared`, `Applying`, `Finalizing`, `Committed` — over a fixed set of primitive checked actions), restore/recover, native `reset`, and append-only `undo`/redo first, pause at an explicit review gate, then build native `add`, `commit`, and `log`. For `git2 undo` divergence checks, ignore stat-cache-only index refreshes while still requiring exact staged paths, stages, modes, OIDs, and flags, and still restoring exact captured raw index bytes.

**Consequences:** Crash-recovery guarantees remain complete with a small, auditable state machine, ordinary `git status` inspection does not break `git2 undo`, and staging/commit complexity stays gated behind the verified recovery proof.

## D018 — delegated pending transactions and conflict-safe network recovery

**Context:** Per D013, `clone`, `fetch`, `pull`, `push`, and `remote` delegate transport to installed `git` via strict argv. Unlike native local commands (`add`, `commit`, `reset`), `fetch` and `pull` cannot compute exact target views beforehand, and `pull --merge` / `pull --rebase` can halt midway with `MERGE_HEAD`, `rebase-merge/`, or multi-stage index conflicts. At the same time, pushing commits to a remote cannot be retracted locally.

**Decision:** Persist a separate format-3 `.git/git2/pending/delegated` record before delegating mutable remote operations (`fetch`, `pull`, `push`, `remote remove`, `remote rename`). Redact embedded URL credentials (`https://user:pass@host`) before persisting command text. Clean up failed `--ff-only` pulls that leave zero conflicts cleanly (recording any fetched tracking-ref changes as `external-git`). On conflicted `pull --merge`/`--rebase` or process kills, keep `pending/delegated` so `git2 recover --rollback` removes transient Git conflict state and restores `before_view`, while `git2 recover` (stripping optional `REUC` index extensions left by manual Git conflict resolution) finalizes resolved work as an undoable `oplog` entry. Refuse `git2 undo` on `git2:push` operations explicitly.

**Consequences:** Format `3\n` sidecar schemas remain backward-compatible, local commands keep zero runtime dependency on `git`, and users get conflict-safe `pull` recovery plus honest push warnings without reimplementing Git wire protocols.

## D019 — dedicated `switch` instead of an overloaded `checkout` command

**Context:** Git's legacy `git checkout` mixes branch switching, detaching `HEAD`, and path-level index/worktree restoration into one overloaded interface where small argument typos can silently discard uncommitted file edits. Meanwhile, `git2 restore --view <id>` already owns snapshot restoration and will expand in Milestone 12 to path-scoped `restore`.

**Decision:** Implement `git2 switch` (`<branch>`, `-c`/`-C <new-branch>`, `--detach`) cleanly for branch and `HEAD` transitions with strict dirty-worktree overwrite protection, rather than adding an overloaded `checkout` command.

**Consequences:** Command responsibilities stay unambiguous (`branch`/`switch`/`tag` for refs and active branch state, `restore` for snapshot and path restoration), reducing accidental user destruction while matching modern Git conventions.

## D020 — explicit, verified `gc` with a durable retention horizon

**Context:** D014 forbids silent pruning, but an append-only operation log grows without bound. Automatic pruning risks deleting exactly the state a recovery tool is expected to retain, and a collector cannot know which older operations are still meaningful to the user.

**Decision:** Keep pruning strictly explicit. `git2 storage` reports the private sidecar footprint and reachability split; `git2 gc` verifies every operation, view, and CAS record before writing anything, refuses if `pending/` is non-empty (including debris), computes reachability from recovery HEAD through both views of every kept operation plus active pending roots, and deletes only unreachable records. `--keep-last N` / `--keep-days D` are opt-in policies; when one is used, the oldest kept operation ID is durably published in the additive `.git/git2/horizon` file *before* deletion. `oplog` walks the horizon-aware chain; `undo`/`redo` refuse to cross the horizon and direct the user to `git2 restore --view <view>`.

**Consequences:** The format marker and view/operation layouts are unchanged; a collection creates one 65-byte top-level file. Collected parents may be gone, so readers that ignore `horizon` see a missing parent. Collection is O(sidecar size) because verification decompresses and digests every record. Interrupted runs are resumable by recomputing reachability, and deletion never touches a record reachable from the retained chain or pending state.

## D021 — delegate multi-step history commands over `pending/delegated`

**Context:** A native merge/rebase/cherry-pick/revert engine would duplicate large parts of Git and still need conflict-resolution UX. Ordinary `git` can stop mid-operation with unmerged stages and transient state files that a recovery client must not silently ignore.

**Decision:** Extend the D018 delegated wrapper to `merge`, `rebase`, `cherry-pick`, and `revert`. Validate repository/adoption/pending/argument preconditions locally, capture `before_view`, write `pending/delegated` with redacted command text, then invoke installed Git with strict argv, `-c protocol.ext.allow=never`, and non-interactive editors. A clean result appends one undoable `git2:<kind> ...` operation; a conflict keeps the pending record, reports raw conflict paths with `--continue`/`--abort` next steps, and exits 1. `--continue` reuses the original record so the finished operation keeps the original `before_view`; `--abort` rolls back byte-for-byte without calling `git ... --abort`.

**Consequences:** No native merge engine is required (consistent with D013/D018). Conflict state is auditable via `recover --status` and recoverable via `recover` or `recover --rollback`. Revision arguments are UTF-8 strings while conflicting file paths remain raw bytes. Local commands still need no installed `git`; delegated history commands do.

2026-12-04: A stopped operation is now inspectable and resolvable without leaving git2. Read-only commands use a separate `discover_read_only` handle that tolerates the in-progress markers and unmerged index stages; journaled mutations keep the strict handle. `add`, `rm`, and `commit` run inside the original `pending/delegated` record in the caller's directory, so `before_view` and `--abort` semantics are unchanged and no extra oplog operation is appended; a commit that clears the merge/cherry-pick/revert markers finalizes the record exactly like `--continue`. Foreign Git-started operations allow only `add`.

## D022 — explicit `redo`, short ID prefixes, and strict non-HEAD divergence policy

**Context:** Double `undo` was the only way to redo, full 64-hex IDs were awkward to type, and an `undo` that silently merged or discarded user changes after an external edit would violate the non-destructive guarantee. These were open M14 decisions.

**Decision:** Add `git2 redo [--dry-run]` as an explicit, append-only counterpart that re-applies the most recently undone view when the first eligible operation is `git2:undo`. The recovery store resolves both view and operation ID prefixes of 8–64 hex characters (uppercase normalized), looking only in the selected fanout directory and refusing unknown or ambiguous prefixes with the match count; the CLI exposes prefix input only through `restore --view <prefix>` and prints 12-hex operation prefixes in divergence messages. Keep `undo`/`redo` strict and non-destructive: restore only when live state semantically equals the selected operation's `after` view; ignore stat-cache-only index refreshes but refuse any HEAD, refs, index, or worktree divergence, naming the diverging scopes and printing an exact `git2 restore --view <prefix>` command (plus full ID). Substantive external Git changes receive the same actionable hint; no automatic merge, stash, or partial restore is attempted.

**Consequences:** Redo is itself undoable and recoverable through the same journal. Prefix resolution is additive with no schema change; full IDs keep their previous behavior. `restore --view` is the supported escape hatch for intentional divergence, keeping undo/redo auditable. This resolves the open M14 questions on prefix length/collisions, redo UX, and non-HEAD divergence.

## D023 — native reflogs are append-only and outside recovery views

**Context:** Native Git ref mutations should produce reflog entries that ordinary Git tooling can read, but reflogs are not part of the captured state and moving a reflog pointer backward would destroy audit history.

**Decision:** Honor `core.logAllRefUpdates` (`true` default, `always`, `false`) for `commit`, `commit --amend`, `reset`, `branch`, `switch`, `tag`, `undo`, `redo`, and `restore --view`, using Git-compatible line format and identity resolution. Implement appends as two new pending-plan actions (tags 12 `AppendReflog` and 13 `RemoveReflog`) executed immediately before the corresponding ref write, idempotently across failpoint recovery. Reflogs stay append-only: undo/redo append `git2: undo <12hex>` / `git2: redo <12hex>` / `git2: restore <12hex>` lines rather than rewinding; rollback keeps lines already appended. Reflogs are not captured in recovery views and are not restored byte-for-byte.

**Consequences:** Existing tags 1–11 and format 3 decode unchanged; history of a ref is preserved even across undo. `git reflog` shows git2 mutations. The known no-op-switch message mismatch and the fallback identity for non-commit mutations are documented deviations.

## D024 — sign commits and tags with external `gpg` / `ssh-keygen` programs

**Context:** Git-compatible signatures cannot be fabricated locally; embedding a fake signature would be worse than an explicit refusal. Earlier milestones refused signing entirely.

**Decision:** Resolve signing from `commit.gpgSign`, `tag.gpgSign`, `tag.forceSignAnnotated`, `gpg.format`, `user.signingKey`, `gpg.program`, and `gpg.ssh.program`, with CLI overrides (`commit -S/--gpg-sign/--no-gpg-sign`, `tag -s/-u`). Sign the unsigned payload by invoking a strict-argv external program: OpenPGP via `gpg --status-fd=2 -bsau <key>` (requiring `[GNUPG:] SIG_CREATED`) or SSH via `ssh-keygen -Y sign -n git -f <keyfile>`. Embed the result in Git-compatible multi-line `gpgsig` headers or tag payload armor. Signing happens before the pending journal starts; a failed signer cannot mutate refs, index, or objects. Amend drops old signatures and only adds a new one when requested. `x509`, literal `key::` keys, and `gpg.ssh.defaultKeyCommand` are refused.

**Consequences:** `git verify-commit` / `git verify-tag` accept the result, with byte-identical SSH signatures in differential tests. Unsigned local commands remain independent of installed `git`, but signed ones require an external signer. At the time of this decision no editor flow existed; M24 later added editor messages for annotated tags, so `-m` is no longer required when an editor supplies the message.

## D025 — opt-in client hooks with durable pre-hook snapshots

**Context:** Executing arbitrary user hooks from a recovery tool can mutate the index, message, or worktree before the main mutation begins. Those mutations must remain recoverable, and users who do not want hooks must not be surprised by them.

**Decision:** Keep hooks disabled by default and refuse active commit hooks with an opt-in hint. Opt in via `git2.runHooks = true` or `--run-hooks`; `--no-verify` skips all commit hooks without an opt-in. Resolve hooks from `core.hooksPath` or `.git/hooks/`, execute only executable files with strict argv and Git's hook environment, stream stdout/stderr, and apply no timeout. Before running commit hooks, write `.git/COMMIT_EDITMSG` and append a durable `git2:pre-hook` snapshot; after hooks mutate state but before the journaled commit, append `git2:hooks`. Re-read the hook-edited message and index so the commit uses the final bytes. A failing `pre-commit`/`prepare-commit-msg`/`commit-msg` aborts without committing; `post-commit` and `post-checkout` failures warn only.

**Consequences:** Hook-only mutations are recoverable with `git2 undo` or `git2 restore --view`; both snapshot operations are eligible for undo. A hook that produces an uncapturable or oversized file returns an explicit error. Hooks can block the command, and their output is streamed rather than embedded in error strings.

## D026 — stream CAS capture and restore with bounded memory

**Context:** Capturing multi-hundred-MiB worktree files into memory before compression made peak RSS proportional to file size and made the 512 MiB scale target impractical in debug builds.

**Decision:** Stream eligible regular-file capture, CAS reads/verification, worktree restore writes, and Git loose-object rehydration in fixed 64 KiB chunks through incremental SHA-256/SHA-1 and zlib, publishing via create-only temporaries and hash verification before rename. Streamed CAS writes use zlib level 1 while legacy writes used level 6; the on-disk format, SHA-256-over-uncompressed-bytes `ContentId`, and dedup semantics are unchanged. Classify a file by `(dev, ino, size, mtime)` before and after streaming and refuse torn captures. Rehydration and restore publish only after verification, so a corrupt CAS cannot leave a partial file.

**Consequences:** A 512 MiB file can be adopted, restored, and undone with resident memory under 128 MiB (asserted in CI). Retention of Git object payloads during capture still buffers individual objects up to 128 MiB, and same-size edits with restored mtimes are not detected a second time; the stat cache and concurrent-Git consistency protocol were open M16 work at the time of this decision and are delivered by D031.

## D027 — capture the stash reflog verbatim as a view ref entry

**Context:** `git stash` state lives in `refs/stash` plus `.git/logs/refs/stash`; each reflog line names a stash commit, and `git stash drop` rewrites the following line. Generic reflog append/remove during undo/redo would corrupt that list, and retention that ignores reflog OIDs would let dropped stash commits be pruned.

**Decision:** Capture `.git/logs/refs/stash` byte-for-byte as one extra view ref record named `logs/refs/stash`, sorted with other refs, refusing malformed lines at capture time. Write it through the same staged-inode/CAS discipline as refs (lock `.git/logs/refs/stash.lock`). Treat every new OID (the second field) as a retention root, and exclude `refs/stash` and `logs/refs/stash` from generic reflog append/remove so undo and redo restore the list exactly. `drop` uses Git's `--rewrite --updateref` semantics; complex rename/tree-level merges are refused before mutation.

**Consequences:** Dropped stashes survive `git reflog expire`/`git gc` and are restored byte-for-byte by undo. Stash reflogs are format-aware for SHA-1 and SHA-256. The stash list is shared through the common dir in linked worktrees, and concurrent ordinary Git edits to it are detected as view divergence and refused.

## D028 — per-worktree recovery sidecars

**Context:** Linked worktrees and `git init --separate-git-dir` split Git metadata into a worktree git dir and a common dir. A single global sidecar would mix independent `HEAD`/index histories and could let one worktree's restore rewind another worktree's checked-out branch.

**Decision:** Place the sidecar in the worktree's Git directory (`.git/git2/`, `.git/worktrees/<id>/git2/`, or the external Git dir), discover it through `.git` `gitdir:` files and `commondir`, and route shared refs/objects/hooks to the common dir while keeping `HEAD`, the index, per-worktree refs, and in-progress state local. Refuse any write that would move or delete a branch checked out in another worktree. Recovery record layouts are unchanged.

**Consequences:** Each worktree has an independent operation log and pending journal. `git worktree remove` deletes that worktree's sidecar, so it must be archived first if its views are still needed. Recovery metadata remains a private, non-ref namespace (D003).

## D029 — gitlinks as opaque pointers, sparse checkouts with a regular index

**Context:** Submodule worktrees live in separate repositories, and sparse checkouts deliberately omit tracked files from the worktree via skip-worktree bits. Capturing them as ordinary files or following gitlinks during retention would break the complete-local-view guarantee.

**Decision:** Capture gitlink (`160000`) index and tree entries as opaque pinned pointers that retain no submodule objects. Never create, read, copy, or delete submodule worktrees; stage a populated submodule's `HEAD` as a gitlink and render diffs as Git's `Subproject commit` pseudo-file. Support sparse checkouts with a regular (non-sparse) index in cone and non-cone modes, preserving skip-worktree flags and never materializing skipped paths. Continue to refuse sparse indexes, partial/promisor clones, and nested/uninitialized submodules.

**Consequences:** Restore pins a gitlink commit without checking out the submodule, matching Git without `--recurse-submodules`. Retention and GC do not require the submodule object store. Worktree-side dirty submodule decoration is not emulated, and paths outside the sparse cone are refused for `add`.

## D030 — version recovery records by Git object format

**Context:** A SHA-256 repository uses 32-byte Git OIDs, while format 3 view and pending records hard-code 20-byte retained OIDs and `RehydrateObject` IDs. Reinterpreting those bytes would break existing SHA-1 stores silently.

**Decision:** Keep SHA-1 records byte-for-byte unchanged (view `\x02`, pending/plan `\x01`, delegated `\x01`/`\x02`, operation `\x01`). For SHA-256, bump the record headers to view `\x03`, pending/plan `\x02`, and delegated `\x03`, each followed by an explicit format byte `0x02`, and widen retained-object and `RehydrateObject` Git OIDs to 32 bytes. Readers accept old versions, reject unknown versions or incompatible format bytes, and refuse a record whose format disagrees with the repository. Reject `extensions.compatObjectFormat` before any write.

**Consequences:** No migration of existing stores; mixed-hash repositories stay unsupported. Full IDs print as 64 hex and abbreviations remain 7 characters. GC/reachability semantics are unchanged because the format is decoded before following any root.

## D031 — rebuildable stat cache with bounded-retry consistency checks

**Context:** Re-hashing every worktree file on each capture is expensive, and ordinary Git can race a capture despite git2's advisory lock. A stale or torn view would silently violate the recovery guarantee.

**Decision:** Maintain an owner-private, versioned `.git/git2/statcache` of stat identity plus CAS content ID, reused only when all stat fields match, the CAS entry still exists, and the file's whole-second mtime is strictly older than the cache write time (coarse-timestamp racy-clean protection). Treat the cache as derived data that is never a view or reachability root and is safe to delete or rebuild; `git2.statCache = false` disables reads. Take cheap before/after fingerprints of HEAD, refs, index, and file stats, retrying up to three times, refuse on foreign Git locks at capture start, and re-capture the whole live view immediately before entering `Applying`. Mutations with a durable pending plan keep the journal's staged-inode lock attribution so rollback still works.

**Consequences:** Warm captures skip file reads; chmod/touch and same-second files force a re-hash. A sustained concurrent writer causes an explicit `repository changed during capture; retry` refusal rather than a torn view. The cache cannot hide corrupt payloads because every reuse is still CAS-digest-verified, but a privileged writer that preserves all stat fields remains a known limitation (D026's open M16 item is resolved here).

## D032 — amendment to D007: expanded repository support

**Context:** D007 fixed the initial v0.1 compatibility target (Linux, SHA-1, single worktree) with an explicit refusal policy. Subsequent milestones unlocked linked worktrees, `.git` files and separate Git dirs, sparse checkouts with a regular index, opaque submodule gitlinks, and SHA-256 repositories without changing the underlying refusal-before-degradation principle.

**Decision:** This entry amends D007 rather than rewriting it. The narrow target remains the foundation and its rule — broaden support only with restore/failure/privacy proofs, never by simply deleting a refusal — still holds. The supported set now includes the layouts delivered by D028, D029, and D030. Sparse indexes, partial/promisor clones, mixed-hash repositories, bare repositories, symlinked `.git` entries, and nested/uninitialized submodules remain refused.

**Consequences:** D007's historical statement is preserved as the v0.1 decision record; this entry is the current compatibility target. The compatibility matrix and CLI reference describe the supported layouts and the remaining refusals.

## D033 — additive operation labels, surgical view-path restore, read-only `verify`, and SHA-256 sidecar archives

**Context:** Milestone 20 needed optional human/script labels on checkpoints without invalidating existing format-3 operation IDs, surgical path recovery from saved views without disturbing unrelated live worktree/index/ref edits, a strictly lock-free integrity auditor, and a safe way to archive/restore per-worktree sidecars around `git worktree remove` without adding external archive dependencies.

**Decision:** Keep format `3\n` intact and introduce `git2-operation\0\x02` (`v2`) only when an operation carries a validated non-empty, NUL-free label (`<= 64 KiB`); unlabeled operations continue writing `v1` byte-for-byte, while labeled checkpoints always record an operation even when `before == after`. Scope `git2 restore --view <id|prefix> -- <path>...` non-destructively to worktree paths matching `<path>` in the source view (leaving unrelated modified files, newer sibling files under a directory pathspec, `.git/index`, `HEAD`, and refs untouched, while enforcing D/F, ignore-profile, gitlink, and skip-worktree guards and verifying only target CAS payloads). Keep `git2 verify` strictly read-only without creating `.git/git2/lock`. Ship `git2 sidecar export|import` using a self-contained, path-allowlisted, SHA-256-checksummed binary archive (`git2-sidecar-archive\0\x01`) verified in a private staging directory before `renameat_with(..., NOREPLACE)` publication.

**Consequences:** Existing `v1` operations and identifiers stay immutable; `undo` remains strict and continues refusing checkpoints; `verify` works safely even on read-only or damaged stores; and `sidecar export`/`import` require zero external compression/archive crates while guaranteeing atomic, format-checked, corruption-rejecting restoration.

## D034 — canonical byte-safe `--json` (`schema_version: 1`), checkpoint tags under `.git/git2/tags/`, and structured exit codes

**Context:** Scripts and coding agents need deterministic machine-readable inspection, conflict/divergence reporting, and stable symbolic names for checkpoint snapshots without scraping human output or losing non-UTF-8 Unix byte paths, and without pulling heavy serialization frameworks or breaking existing exit-1 conflict behavior.

**Decision:** Add a zero-dependency RFC 8259 JSON encoder and bounded parser (`git2-core::json`, `schema_version = 1`) representing byte-oriented fields losslessly as `{"utf8": string | null, "hex": "<lowercase hex>"}`. Expose `--json` across `status`, `oplog`, `storage`, `gc`, `recover`, `verify`, `diff --stat`, `show --view`, `checkpoint`, `undo`, `redo`, `restore`, and delegated history commands (capturing delegated `git` stdio when `--json` is active so stdout holds one clean JSON line). Store named checkpoint tags additively as owner-private `<64 hex>\n` pointer files in `.git/git2/tags/<name>`, rejecting 8–64 hex names to eliminate ID-prefix ambiguity, resolving tags anywhere `--view <id|prefix|tag>` is accepted, pinning tagged views as `gc` reachability roots, and archiving/auditing `tags/` in `verify` and `sidecar`. Map typed core refusals (`PendingTransaction`, `Diverged`, `HorizonReached`, `CorruptRecovery`) to distinct CLI exit codes (`0` ok, `1` conflict/general error, `2` usage, `3` pending transaction, `4` diverged, `5` corrupt/`verify` failure, `6` horizon boundary).

**Consequences:** Format `3\n` stays compatible; conflicts preserve their existing exit code `1`; automation tools never corrupt non-UTF-8 paths and receive exact `recovery_commands` arrays; and named checkpoints survive retention pruning until deleted.

## D035 — TLA+ formal protocol specifications, zero-overhead trace validation, and standalone codec fuzzing

**Context:** Before later milestones add reftables, packed sidecar storage, and native merge/conflict representations, the existing core recovery protocols (`PendingTransaction`, `Pending/Delegated`, `GC/Horizon`, and lock concurrency) and all binary/JSON codecs needed formal machine-checked invariants and continuous fuzz coverage without adding dependencies or runtime overhead to `git2-core` and `git2-cli`, and without breaking stable-Rust `1.98.0` workspace builds with nightly-only `cargo-fuzz` crates.

**Decision:** Place four TLA+ protocol specifications (`PendingTransaction.tla`, `DelegatedHistory.tla`, `GcHorizon.tla`, `LockConcurrency.tla`) plus runtime trace validator `PendingTransactionTrace.tla` under [`spec/tla/`](../spec/tla/README.md), checked against pinned `tla2tools.jar` `v1.7.4` (SHA-256 verified by `scripts/verify-tla.sh`). Add zero-overhead, thread-scoped runtime trace capture (`git2-core::trace`, gated on an `AtomicBool` + `thread_local!`) across transaction, delegated history, GC, and capture-lock boundaries so parallel integration tests (`protocol_traces.rs`) validate real failpoint/recovery traces directly with TLC. Keep all 9 `libfuzzer-sys` harnesses in an excluded standalone `fuzz/` crate (`exclude = ["fuzz"]` in workspace `Cargo.toml`) calling panic-free entrypoints in `git2-core::fuzz_targets`, paired with deterministic curated-corpus + mutation smoke tests (`codec_fuzz_smoke.rs`) and parallel `tla` and `fuzz-smoke` CI jobs.

**Consequences:** Stable `cargo check`/`test` builds remain completely isolated from `libfuzzer-sys`, runtime CLI execution pays zero trace allocations, every protocol transition and binary/JSON decoder is verified continuously on every PR and push to `main`, and new storage formats in later milestones extend existing TLA+ specs and fuzz targets incrementally.

## D036 — format 4 isolates linked-worktree private refs and refuses formats 1–3

**Context:** Format 3 captured shared refs from the common directory and per-worktree refs from the worktree Git directory. In a linked worktree, the common directory also contains the main worktree's per-worktree refs, so a format-3 view could include another worktree's `refs/worktree/*`, `refs/bisect/*`, or `refs/rewritten/*`. Restoring such a view could recreate those refs in the linked worktree. The project has no released users or compatibility obligation, so the safest choice is a clean break rather than a heuristic migration.

**Decision:** Bump the top-level recovery marker to `4\n`. Format 4 captures only the current worktree's own private refs (shared refs from the common directory exclude Git's per-worktree prefixes) and keeps the format-3 record layouts, zlib-compressed CAS, and additive metadata unchanged. Refuse formats 1, 2, and 3 byte-for-byte untouched with archive instructions; do not migrate automatically. This supersedes the format-3 compatibility assumption in D034/D035.

**Consequences:** Pre-format-4 sidecars and archives must be preserved separately and re-adopted; format 4 cannot silently restore a view containing another worktree's private refs. The planned packed-sidecar format in M28 becomes format `5\n`, and future format migrations still require an explicit verified `git2 sidecar migrate`.

## D037 — strict `checkout` shim over `switch`/`restore`

**Context:** `alias git=git2` needs `checkout` for muscle memory, but D019 deliberately avoided Git's overloaded branch-vs-path interface because a single ambiguous argument can silently discard uncommitted edits. Shell completions, scripts, and tutorials nevertheless invoke `checkout`.

**Decision:** Accept `checkout` only as a strict compatibility shim. Forward an existing local branch to `switch`, `-b`/`-B` to `switch -c`/`-C`, `-` to the previous branch (or `@{-1}` when detached), `--detach` to `switch --detach`, and `[<tree-ish>] -- <pathspec>...` to `restore` (worktree-only without a tree-ish, index+worktree with one). Never perform Git's DWIM remote-tracking branch creation. Refuse a single path-looking argument, a value that is both a path and a branch (both hints), and unsupported options (`-p`, `-m`, `--ours`, `--theirs`, `--orphan`, `-f`, `--conflict*`, `--overlay`) with exit 2 and an exact `switch`/`restore` hint. `-q` is accepted and ignored. This entry amends D019 rather than replacing it.

**Consequences:** Users get a safe `checkout` for the common forms while ambiguous commands fail without touching the repository. Exotic Git checkout behavior still requires ordinary `git`, and the shim does not hide which journaled command actually ran. Forwarded operations are undoable through their `switch`/`restore` operations.

## D038 — process-wide global options/context and `[alias]` policy

**Context:** Daily-driver compatibility needs `-C`, `-c`, `--git-dir`, `--work-tree`, pager flags, and Git aliases, but local commands, delegated `git` children, and hooks must all see the same repository and configuration choices. Shell aliases would execute arbitrary code outside recovery.

**Decision:** Install one process-wide `git2_core::context::Context` before dispatch. Command-line `--git-dir`/`--work-tree` win over `GIT_DIR`/`GIT_WORK_TREE`; both explicit paths must agree with the worktree's `.git` link; `-C` changes the process directory in order. `-c name=value` is applied to gix discovery, native identity/reflog/hook decisions, and delegated children; `-c name` means `true`, and an empty name is refused before writes. `-p`/`--paginate`/`--no-pager` are recorded but paging is not implemented. Resolve unknown subcommands through `[alias]` from `-c`, repository config, then global config; built-ins always win. Split values with Git's `split_cmdline` rules, recurse with a 100-expansion limit, and refuse shell aliases (`!`) and values whose first token is a global option.

**Consequences:** There is no background or cross-process state; each invocation is deterministic. Aliases cannot bypass the recovery journal, `-c` cannot silently change repository format, and pager flags remain honest no-ops until M24 lands terminal ergonomics. Global aliases work outside a repository when configuration supplies them.

**Amendment (2026-12-04):** M24 made `-p`/`--paginate` and `--no-pager` effective for `diff`, `log`, `show`, `oplog`, and `status` (the latter only with `pager.status`), with `GIT_PAGER`/`core.pager`/`pager.<command>`/`PAGER` selection (D042). They are no longer no-ops.

## D039 — shared revision and pathspec parsing on gix

**Context:** Commands had grown separate, partial revision and path parsers. `reset` accepted only a narrow subset; `add`, `clean`, and `restore` had their own glob rules; and missing `A..B`, `HEAD:path`, reflog, and upstream syntax blocked daily Git compatibility.

**Decision:** Centralize revision resolution in `git2-core::refs` on gix: `@`/`HEAD`, full/short refs, remote-tracking names, unique abbreviated OIDs (with explicit SHA-256 prefix expansion), `^`/`~` navigation, peel and message-search suffixes, `<rev>:<path>`, index lookups, reflog/date/upstream/push selectors, and revision sets (`A..B`, `A...B`, `^A`, `A^@`, `A^!`). Refuse branch/tag ambiguity instead of choosing one. Centralize pathspec parsing in `git2-core::pathspec`: CWD-relative bytes, default shell globs, `:(top)`, `:(exclude)`, `:(literal)`, `:(glob)`, `:(icase)`, combinations, `GIT_LITERAL_PATHSPECS`, per-pattern unmatched tracking, and refusals for escapes, `.git` metadata, empty/NUL arguments, and attribute magic. Use both from `add`, `rm`, `restore`, `clean`, `status`, `diff`, `show`, `reset`, `branch`, `tag`, `switch`, `oplog --path`, and `checkout`.

**Consequences:** Native commands parse revisions and pathspecs consistently, and ambiguous or unsafe forms fail before mutation. Single-object commands still refuse ranges, native revision arguments remain UTF-8, `git2 log` stays a bounded first-parent log without revision arguments, and delegated commands continue to let Git interpret their arguments.

**Amendment (2026-12-04):** M24 replaced the bounded log with the rich history walk. `git2 log` now accepts revision sets/ranges and pathspecs, follows every parent with Git's default TREESAME simplification, and supports the documented formatting, decoration, graph, stat/patch, and filter flags. Single-object commands still refuse ranges and native revision arguments must be UTF-8.

## D040 — generic delegation framework, delegated record v4 pseudo-state, and read-only plumbing policy

**Context:** M25 adds patch, worktree, bisect, and thirteen plumbing commands. Copying the per-command delegated wrapper would duplicate conflict/rollback logic, while pretending read-only plumbing and `config` writes participate in recovery would make `undo` promises false. Delegated records also needed a way to restore `ORIG_HEAD`, `FETCH_HEAD`, and bisect state that views deliberately do not capture.

**Decision:** Add `git2-core::delegate` with one `DelegateCommand` description (kind, exact argv, revisions to pre-verify, interactive flag, conflict capability, quiet capture). Start, continue, skip, and abort all reuse the original delegated record and `before_view`. Bump the delegated record to `git2-delegated\0\x04` with an explicit object-format byte and a bounded pseudo-state section (max 16 names) for `ORIG_HEAD`, `FETCH_HEAD`, and the `BISECT_*` set. Route `apply`, `am`, `merge`, `rebase`, `cherry-pick`, `revert`, and `bisect` through it; `worktree add/remove/prune` use the same `pending/delegated` transaction wrapper directly so they can archive sidecars and adopt new worktrees between delegation and finalization. Implement the thirteen plumbing commands as strict passthroughs: they inherit stdio and Git's exit code, forward global context, do not open the pending journal, and require installed `git`. Allow `config` writes and `config -e`, `archive -o`, and `grep` pagers; refuse `reflog expire|delete|drop`, `ls-remote --upload-pack`/`-u`/`ext::`, `archive --remote`/`--exec`, and `fsck --lost-found` before Git starts.

**Consequences:** Delegated operations share one conflict/rollback path, and pseudo-state is restored byte-for-byte even though recovery views do not include it. `config` writes, archive output, and patch files are explicitly outside undo; the CLI says so. Read-only plumbing never creates a sidecar. Native replacements in M30–M32 can keep the same CLI and differential tests.

**Amendment (2026-12-04):** M25 added `submodule add`/`update` and `rebase -i` to the same wrapper, bumped the delegated record to `v5` with created paths (D045), added `--edit-todo`, and made the child run in the caller's directory where relative operands matter. `config` writes and `format-patch` output remain outside recovery.

## D041 — worktree sidecar archiving and bisect session handling

**Context:** Each linked worktree has its own sidecar, but Git deletes the worktree's admin directory on `worktree remove`/`prune`. A bisect session keeps `BISECT_*` files and `refs/bisect/*` outside ordinary views and repeatedly moves `HEAD`, so it needs both view capture and pseudo-state restoration.

**Decision:** Implement `worktree add` by delegating to Git and adopting every newly created worktree unless `--no-adopt`. Implement `remove` by locating the target admin directory, refusing the current worktree or a target with a pending sidecar, exporting the sidecar with the verified `sidecar export` format to `<common>/git2-archives/worktree-<id>-<unix-ts>.git2a` (mode `0700`, unsafe id bytes percent-encoded), and only then delegating `git worktree remove`; a failed archive refuses before Git runs. Implement `prune` from Git's `--dry-run -v` admin list with the same archiving, then delegate the real prune. `--discard-recovery` is the explicit opt-out. Keep `list`, `lock`, `unlock`, and `move` as passthroughs; the sidecar follows the admin directory on move. Record the invoking worktree's view changes through `pending/delegated`. Treat bisect as a supported ongoing state: mutating steps run through the generic delegated wrapper with pseudo-state snapshots, read-only `log`/`terms`/`visualize`/`view` pass through, and native commands remain usable mid-session.

**Consequences:** Worktree removal no longer silently loses recovery history, and archives can be re-imported after re-adding a worktree. `remove`/`prune` do not journal or restore the target worktree's files, and undo is limited to the invoking worktree's captured view. Bisect rollback restores the previous checkout and byte-identical session state; `refs/bisect/*` are restored through the normal view.

**Amendment (2026-12-04):** M25 records the new worktree path before `worktree add` runs, so a crash rollback can remove the worktree the command created after validating that its admin directory is disposable and its history survives (D045). `submodule add` uses the same created-path mechanism, and `rebase -i` keeps the delegated record across `edit`/`break`, conflict, and failed-`exec` stops (D044).

## D042 — native color and automatic pager policy

**Context:** Daily-driver ergonomics require terminal output that matches Git, but recovery guarantees and scripting must not depend on a terminal. Git's color and pager behavior is configuration-heavy and easy to get subtly wrong.

**Decision:** Parse Git color values and resolve per-command choices in `git2-core::color`, and resolve CLI overrides/terminal state in `git2-cli::color`. Native renderers emit ANSI only when the resolved choice is enabled; `--color[=auto|always|never]` and `--no-color` override `color.ui`, `color.diff.*`, `color.status.*`, `color.interactive.*`, `color.decorate.*`, `log.graphColors`, and `git2.oplog.color.*`. `--word-diff=color` implies color unless `--no-color` is given. Non-TTY output, `-z`, and `--json` never emit escapes. Start a pager only for commands Git pages (`diff`, `log`, `show`, `oplog`, and `status` when `pager.status` enables it), selecting `pager.<command>`, `GIT_PAGER`, `core.pager`, `PAGER`, then `less`, with empty/`cat` disabling. `-p`/`--paginate` forces a pager; `--no-pager` disables it. Treat a pager quitting early or a closed stdout pipe as success when a pager was used and `141` otherwise.

**Consequences:** Supported colored output matches `git --color=always` byte-for-byte, and pipelines remain clean. `NO_COLOR` is not special-cased. **Amendment (2026-12-05):** `git2 branch` is colored through `color.branch` and its slots. A configured pager is an external program like a configured editor; it runs only for terminal-oriented human output.

## D043 — interactive patch selection inside one journaled operation

**Context:** `add -p` and `restore -p` must let users select hunks without exposing a half-applied index or worktree to a crash. Rewriting the index after every answered prompt would multiply history entries and break the "one command, one undo" model.

**Decision:** Collect answers for the whole session first, then apply the selected hunks as one index/worktree change through the existing 4-phase pending journal. Reuse the shared diff/hunk collector, support `y`/`n`/`q`/`a`/`d`, `s` to split, `e` to edit the hunk with the configured editor, `p`/`P` to reprint, and `?` for help. A selection that produces no change writes nothing. Prompts and patches are colored only when stdout is a terminal; patch mode never starts a pager. Git's `j`/`J`/`k`/`K`/`g`/`/` navigation is deliberately omitted from the first implementation.

**Consequences:** The entire selection is one `git2:add ...` or `git2:restore ...` operation, so `git2 undo`, `git2 recover`, and failpoint recovery cover it. Splitting/editing follows Git's prompt semantics for the supported keys; **Amendment (2026-12-05):** `j`/`J`/`k`/`K`/`g`/`/` navigation was added with Git's prompts; `>`/`<` file navigation remains a gap.

## D044 — submodule and interactive-rebase recovery boundaries

**Context:** Submodule worktrees are separate repositories whose contents and module directories are not part of a recovery view. Interactive rebase can stop repeatedly at conflicts, `edit`, `break`, and failed `exec` commands while keeping Git's own todo/state files. Promising full recursive submodule recovery or native todo execution would be false.

**Decision:** Implement `submodule status`/`summary`/`init`/`sync`/`add`/`update` through the delegated wrapper. `add`/`update` journal only the superproject and record the created submodule path before Git runs; nested `.git/modules/...` and checked-out submodule files stay outside views. Refuse `ext::` URLs, existing `add` targets, an existing module directory without `--force`, and dirty targeted `update` submodules before any write. Undo/rollback may remove a created submodule worktree only when its absorbed `.git` file points inside `.git/modules` and it is disposable; the module directory is always kept. Refuse `foreach`, `deinit`, and `absorbgitdirs`.

Implement `rebase -i` as delegated Git with the user's normal sequence/editor programs inherited. Keep `pending/delegated` active across conflict stops (exit 1), `edit`/`break` stops (exit 0), and failed `exec`; support `--continue`, `--skip`, `--edit-todo`, and byte-for-byte `--abort` through git2 rollback. Refuse `--quit` because it would orphan the record, and refuse `--json` with interactive todo editing.

**Consequences:** Submodule history survives undo at the cost of excluding nested contents from the recovery promise, and the CLI states that clearly. Interactive rebase gets full Git todo semantics without a native sequencer, while the pending record, original `before_view`, and undo/rollback boundaries stay under git2's control.

## D045 — recorded created paths, rescue views, and refusal-first rollback

**Context:** Crash rollback for a delegated command that created a worktree or submodule must remove that artifact without deleting user work or nested history. Parsing the human-readable command text to infer paths is fragile, and rolling back live state can discard files that exist nowhere else.

**Decision:** Before invoking Git, delegated record `v5` stores up to 16 created paths with an absolute/worktree-relative marker and kind (`linked worktree` or `submodule worktree`). Rollback validates every entry first and refuses before removing any if a path is unsafe, still locked, not an absorbed worktree, or holds local changes/commits. Removal keeps `.git/modules/<name>` and the linked-worktree admin directory. For a crash rollback (not an explicit `--abort`), capture the live pre-rollback state as an ordinary view when it differs from `before_view` and pin it with a `rollback-<16-hex-txid>` checkpoint tag before reversing actions. Explicit `--abort` instead preserves untracked files created during conflict resolution, matching Git. Rollback refuses on a moved recovery `HEAD`, a foreign Git lock, a checked-out-elsewhere branch, or a missing/corrupt `before` view. **Amendment (2026-12-05):** delegated record `v6` also stores the worktree admin ids that existed before Git ran and the expected `HEAD` per created path, so rollback removes a linked worktree only when its admin is new, points both ways with the target, and the checkout holds no user data; it may remove an empty or partial checkout left by a killed command under the same proof. Explicit `--abort` follows Git's `reset --merge` outcomes for files that were untracked before the operation: unstaged edits are kept (or the abort refuses before mutation when it would overwrite them), staged-unchanged files are removed, and staged-then-deleted files stay deleted.

**Consequences:** A crash rollback is itself recoverable and no longer silently discards the interrupted state. Created-path removal cannot delete nested history, and the command prints the rescue view and restore command. Refusal errors name the obstacle so the operator can resolve it and retry rather than bypassing safety.

## D046 — reftable through files-shaped views; sparse indexes expanded on read and collapsed on write

**Context:** M26 removes two refusals. Every git2 component models refs as files (loose ref bytes, `packed-refs`, `logs/`) and works on captured views; `gix` cannot read reftable. Index-based commands expect one entry per file, but a sparse index stores whole directories as `sdir` entries.

**Decision:** Keep views files-shaped and translate only at the live boundaries. Capture synthesizes loose-ref records, HEAD, and the `logs/refs/stash` record from the reftable stack; journal metadata actions read and write the same logical bytes through the stack, so crash resume keeps its rule (logical value equals target: done; equals `expected_before`: apply; otherwise divergence). Each action appends one table under `tables.list.lock`; after a successful append git2 compacts the stack geometrically, skipping silently when Git holds the lock. A reftable view uses view record v4, which records the backend, and restoring across backends is refused. For sparse indexes, capture stores the raw index bytes; one shared helper expands `sdir` entries into skip-worktree file entries for commands, and writes collapse directories outside the cone back into `sdir` entries when `index.sparse = true` (mirroring Git's `ensure_full_index` / `convert_to_sparse`). Trees named by `sdir` entries are retained with the view.

**Consequences:** The rest of git2 is unchanged and both features share the existing proofs. Non-cone sparse indexes stay unsupported. **Amendment (2026-12-05):** linked worktrees of reftable repositories are supported: per-worktree refs (HEAD, `refs/worktree/*`, `refs/bisect/*`, `refs/rewritten/*`) live in `.git/worktrees/<id>/reftable/`, capture merges both stacks with the files-backend prefix rule, writes, locks, and compaction are per stack, and an action touching both stacks appends to the worktree stack first and converges through the journal on crash. Git's cache-tree extension is not written, so Git rebuilds it.

## D047 — shallow boundaries in view v5, graft-bounded retention, and `WriteShallow`

**Context:** M27 adds shallow clone support. In a shallow clone (`.git/shallow` in `$GIT_COMMON_DIR`), graft commits list historical parent OIDs whose ancestors are intentionally absent from the local object store. Unshallowing or deepening externally adds or removes `.git/shallow`, so `restore --view`, `undo`, and `redo` must manage shallow state atomically without breaking unshallow views or hash stability.

**Decision:** Keep v2/v3/v4 view encodings byte-identical when `shallow_oids` is empty, and add additive view version `b"git2-view\0\x05"` (v5) carrying strictly sorted canonical `shallow_oids` whenever `<common_dir>/shallow` is non-empty. Bound reachability traversal (`retention.rs`) at shallow grafts: graft commits themselves and their root trees remain required, while parent edges out of a graft commit are not traversed. Add shared metadata routing for `shallow`/`shallow.lock` in `paths.rs`, transactional `Action::WriteShallow` (plan tag `14`) with staged-inode locking on `<common_dir>/shallow.lock`, and model graft-bounded collection safety in `spec/tla/ShallowRetention.tla`.

**Consequences:** Shallow clones adopt, commit, switch, reset, gc, verify, and undo/redo across deepen/unshallow transitions without needing absent remote history, while existing non-shallow view IDs remain unchanged.

## D048 — `git2.runFilters = auto` trust policy and offline raw-byte recovery

**Context:** External `clean`/`smudge`/`filter.<name>.process` drivers (notably Git LFS) execute arbitrary shell commands configured via Git config. Allowing repository-local `.git/config` filter commands to execute silently on `git2 add` or `git2 checkout` risks code execution in untrusted clones (CVE-style config poisoning), whereas blocking globally configured user tools (such as `git lfs install` in `~/.gitconfig`) breaks normal workflows. Furthermore, `undo`, `redo`, and `restore --view` must remain 100% offline even when filter binaries are later removed.

**Decision:** Introduce `git2.runFilters = auto | true | false` (default `auto`) plus CLI `--run-filters` / `--no-filters` flags. Inspect config provenance via `gix_config` section sources: commands defined in global/system/env/CLI config run out of the box under `auto`; commands originating from `Source::Local` or `Source::Worktree` refuse before spawning any process unless explicitly opted in (`--run-filters` or global/system/CLI `git2.runFilters = true`; repo-local `git2.runFilters = true` is ignored for security). Support POSIX `%f`-quoted one-shot `clean`/`smudge` commands and persistent `pkt-line` v2 `process` filters (`git-filter-client` / `version=2`) with process-group timeouts and size caps. Never invoke external filters during recovery capture, `restore --view`, `undo`, or `redo` — capture and restore exact raw worktree bytes and index pointers offline.

**Consequences:** `git-lfs` workflows work out of the box for trusted user configs while blocking repo-local code execution by default, and offline recovery (`PATH=""`) continues to restore exact pre-filter worktree bytes even without the filter binary.

## D049 — Format 5 FastCDC+zstd packed CAS, `sidecar migrate`, and undo-safe native `repack`

**Date:** 2026-12-06  
**Status:** Accepted  

**Context:** Large binary edits across multiple checkpoints in Format 4 loose zlib CAS duplicated near-identical blocks on disk, while running upstream `git gc` triggered `git pack-refs` and caused `git2 undo` to stop at an inferred `external-git` ref change.

**Decision:** Increment the recovery store marker to `5\n` (`packs/*.g2p` + `.g2i` indexed `zstd` frames over deterministic FastCDC 16–256 KiB chunks, indexed by `recipes/<2>/<62>` `git2-recipe\0\x01`) while keeping loose zlib `cas/` files intact and readable alongside packs; refuse unmigrated Format `4\n` stores on normal opens with explicit `git2 sidecar migrate` guidance (`pending/migrate` keeps all loose copies intact until `format` flips atomically to `5\n`); add `--pack` compaction to `git2 gc`; and provide native `git2 repack` (`.pack` v2 + `.idx` v2 with `OFS_DELTA` for SHA-1 and SHA-256) and `git2 maintenance` that never rewrite `packed-refs` or loose refs.

**Consequences:** Multi-version large payloads deduplicate shared chunks cleanly, Format `4 -> 5` upgrades and GC pack compaction are crash-recoverable (modeled in `SidecarMigrate.tla` and `PackedCasGc.tla`), and `git2 undo` remains usable immediately after repository repacking.

## D050 — `statcache` v2 `fsmonitor` acceleration and opt-in `git2 watch` daemon

**Date:** 2026-12-06  
**Status:** Accepted  

**Context:** Large worktrees re-walked all directories on every capture and status call, and continuous coding/agent workflows benefit from optional debounced auto-checkpoints without ever imposing background processes by default, introducing lock contention, or running untrusted repo-local `core.fsmonitor` hook scripts.

**Decision:** Upgrade `.git/git2/statcache` to v2 (`git2-statcache\0\x02`) storing `fsmonitor_source`, `fsmonitor_token`, and `view_id` (silently rebuilding legacy v1 caches). Query monitors fail-closed in strict priority order: (1) owner-private `<git_dir>/git2/watch.sock` (`0600`, `SO_PEERCRED`), (2) Git `fsmonitor--daemon/ipc`, and (3) trusted non-local `core.fsmonitor` v2 hooks (refusing `Source::Local | Worktree` overrides cleanly without spawning). Always query the monitor **before** scanning and re-verify after accelerated capture; fall back to full scans on ignore/attr/submodule metadata edits, directory/symlink changes, overflow, or missing CAS. Keep background watching strictly opt-in (`git2 watch`), recording `OperationKind::Watch` (tag `4`, `git2:watch`) via non-blocking `try_lock_optional` and kernel `flock` `watch.lock` handshaking so interactive commands never experience spurious lock contention.

**Consequences:** 1,000+ file captures touch only changed paths with byte-for-byte identical `View` IDs, `status` fast paths preserve `git status --porcelain=v1 -z` parity, and foreground `git2 watch` integrates safely alongside interactive commands and `verify`/`gc`/`sidecar`.

## D051 — Native local read-only plumbing and `range-diff` (M30)

**Date:** 2026-12-07  
**Status:** Accepted  

**Context:** After M25 delivered differential test suites for `range-diff` and 13 plumbing commands via strict `git` passthroughs, every local inspection and scripting command still failed when `git` was absent from `PATH`.

**Decision:** Replace all 12 local read-only plumbing commands (`rev-parse`, `merge-base`, `describe`, `check-ignore`, `ls-files`, `grep`, `shortlog`, `blame`, `fsck`, `archive`, `reflog` show/exists, `config` reads) and `range-diff` with native Rust implementations inside `git2-core` (`plumbing/*.rs` and `range_diff.rs`), wire `grep`, `blame`, `shortlog`, `reflog`, and `range-diff` into `pager::start`, and keep only network `ls-remote` delegated to installed Git. Preserve every M25 safety refusal (`reflog expire|delete|drop`, `archive --remote|--exec`, `fsck --lost-found`, `ls-remote --upload-pack`/`ext::`).

**Consequences:** Every local read-only inspection and plumbing command passes the `PATH=""` smoke and M25 differential suites with zero runtime `git` dependency.

## D052 — `Action::WritePseudoFile` (tag 15), native `config` writes, patches, `worktree`, `bisect`, and local `submodule` plumbing (M31)

**Date:** 2026-12-09  
**Status:** Accepted  

**Context:** Moving M25's local mutating commands off `git` subprocesses requires (a) transactional 4-phase journal support for Git pseudo-files (`.git/rebase-apply/*`, `BISECT_*`, etc.) alongside existing worktree/ref/index/shallow primitives, (b) lossless native `.git/config` writes, (c) native unified/binary patch parsing, 3-way conflict staging, `format-patch` emission, and mbox application, and (d) native Rust implementations of `worktree`, `bisect`, and local `submodule` operations without sacrificing failpoint recovery, sidecar archiving, or M25 safety refusals.

**Decision:** Add additive `Action::WritePseudoFile { path, expected_before, target }` (plan tag `15`) and `ChangeScope::PseudoFile` to `transaction/codec.rs` and `PendingTransaction.tla` (guarded by `validate_pseudo_file_path` allowlist, parent recreation on rollback, empty-directory pruning, and `LocalRepository::discover_allowing_in_progress`). Replace `git config` writes with lossless `gix::config::File` edits under atomic `.lock` files (`plumbing/config_write.rs`), implement `patch_codec.rs` + `fuzz_patch_apply_and_mbox` for native `format-patch`, clean/`--3way` `apply`, and `am` (`--continue`/`--skip`/`--abort`/`--show-current-patch`), and replace `git` delegation in `worktree.rs` (`add`/`list`/`remove`/`move`/`prune`/`lock`/`unlock`, sidecar archiving, reftable stacks), `bisect.rs` (`start`/marks/`skip`/`reset`/`replay`/`run`/`log`/`terms`/`visualize`/`view`, spawning only the user's test command in `run`), and `submodule.rs` (`status`/`summary`/`init`/`sync`/cleanliness/local-path `add`/`update`) with native Rust. Only remote transport URLs in `submodule add`/`update` continue to delegate clone/fetch wire transport via `network.rs`.

**Consequences:** `config` writes, `format-patch`, `apply`, `am`, `worktree`, `bisect`, and local `submodule` plumbing run natively under `PATH=""` with full 4-phase/pending journal, undo/redo, and crash-recovery parity.

## D053 — Native ORT merge/rebase/cherry-pick/revert sequencer, `git2-view\0\x06` conflict views, and native `rerere`, amending D021 (M32)

**Date:** 2026-12-12  
**Status:** Accepted (amends D021)  

**Context:** D021 delegated `merge`, `rebase`, `cherry-pick`, `revert`, and conflict-resolution `add`/`rm`/`commit` to the installed `git` binary. Completing the zero-`git` local binary goal requires executing all local history-rewriting and conflict-resolution commands natively in Rust while preserving 100% bidirectional Git compatibility (`.git/MERGE_HEAD`, `.git/CHERRY_PICK_HEAD`, `.git/REVERT_HEAD`, `.git/sequencer/`, `.git/rebase-merge/`, `.git/rr-cache/`), single-step `undo`/`redo`, and crash recovery.

**Decision:** Add a pure in-memory ORT three-way merge engine (`merge_engine.rs`) backed by `gix::Repository::with_object_memory()` + `merge_trees`/`merge_commits` (handling `merge`/`diff3`/`zdiff3`, rename/modify/delete/rename-rename, D/F disambiguation, binary/symlink/mode conflicts, recursive criss-cross virtual merge bases, and SHA-1/SHA-256). Add additive `git2-view\0\x06` conflict views storing multi-stage index entries, stage 1/2/3 + `MERGE_HEAD`/`CHERRY_PICK_HEAD`/`REVERT_HEAD` retained objects, and allowlisted conflict pseudo-files (`Action::WritePseudoFile` restore/rollback). Replace all `git` subprocess calls in `history.rs` and owned conflict `add`/`rm`/`commit` with native `sequencer.rs` and `rebase.rs` (`--onto`, `--root`, `-i`, `--autosquash`, `-x`/`--exec`, `--update-refs`, `--rebase-merges`, `--edit-todo`, `--continue`, `--skip`, `--abort`), formally verified by `spec/tla/NativeMergeSequencer.tla` and fuzzed by `fuzz_view_v6_conflict` and `fuzz_rebase_todo_and_merge`. Add native `rerere.rs` operating on Git's standard `.git/rr-cache/` and `MERGE_RR` with Git-compatible normalized SHA-1/SHA-256 conflict-ID hashing, while guaranteeing `.git/rr-cache/` is never deleted or rewound by `undo` or `--abort`.

**Consequences:** 100% of local `git2` commands — including `merge`, `rebase`, `rebase -i`, `cherry-pick`, `revert`, `rerere`, and conflict-resolution `add`/`rm`/`commit` — pass under `PATH=""` with zero local `git` runtime dependency, while remaining bidirectionally compatible with ordinary Git and `git rerere`. Only remote wire transport (`clone`, `fetch`, `pull`, `push`, `ls-remote`, remote `submodule`) remains delegated to Git.

## D054 — Native zero-custom-ref `absorb`, `restack`, `split`, and `squash` workflows over the M32 sequencer (M33)

**Date:** 2026-12-13  
**Status:** Accepted  

**Context:** Stacked-branch and fixup-heavy workflows in ordinary Git require repetitive manual `rebase -i`, `commit --fixup`, and branch-by-branch `--onto` invocations, while existing third-party stack tools typically introduce custom ref namespaces or metadata files that break `git push --mirror` privacy or ordinary Git interoperability.

**Decision:** Implement `git2 absorb`, `git2 restack`, `git2 split`, and `git2 squash` natively in `git2-core` (`absorb.rs`, `restack.rs`, `split.rs`, `squash.rs`) directly on top of M32's native ORT merge engine, programmatic rebase sequencer, and `rerere`. Enforce strict safety invariants: (1) zero custom Git ref namespaces — `restack` derives exact `(old_base, new_base)` rewrite provenance from git2's private `.git/git2/` oplog and standard Git reflogs, tightening immediate-parent edges across multi-level DAGs; (2) `absorb` never guesses on ambiguous hunks touching 2+ stack commits or crossing the remote-tracking pushed boundary; (3) `restack` refuses before mutation if any target branch is checked out in another linked worktree; (4) `split` refuses degenerate 0%/100% splits before mutation; (5) every command supports `--dry-run`, `--json` (`schema_version: 1`), `PATH=""` execution, and single-step `git2 undo`.

**Consequences:** Daily stacked and history-editing ergonomics run 100% offline with zero local `git` dependency, pass `git fsck --full --strict` and `git push --mirror` privacy checks, and roll back atomically on conflict (`--abort`) or via `git2 undo`.

## D055 — Isolated verified `git2-kernel` subcrate (`Verus` & `Kani`) and full 6-protocol TLA+ trace validation, honoring D005 (M34)

**Date:** 2026-12-13  
**Status:** Accepted  

**Context:** ADR D005 kept the workspace at two crates (`git2-core` and `git2-cli`) until a separately testable security or verification boundary emerged. Deductively verifying `git2-core` directly with Verus or model-checking it with Kani is impractical because `git2-core` links `gix`, `flate2`, `zstd`, `sha2`, and POSIX syscalls, and Verus/Kani pin specific Rust toolchains that must not hold back the main workspace (`rust-toolchain.toml` stays on modern Rust). At the same time, formal proofs only protect production if they verify the *exact* production code executed by `git2-core` with zero duplicated logic.

**Decision:** Extract a third workspace crate `crates/git2-kernel` (`#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, `edition = "2021"`, **zero external dependencies**) owning the four pure safety domains:
1. `path_guard`: `is_unsafe_component`, `checked_split`, `validate_tag_bytes`/`validate_tag_name`, `validate_conflict_pseudo_path`, `is_lower_hex_bytes`, `is_pack_filename_bytes`, and `validate_archive_entry_path_bytes`.
2. `journal_fsm`: 4-phase pending-transaction transitions, crash-recovery/rollback reconciliation (`transition_phase`, `decide_recovery`, `decide_rollback`, `reconcile_journal_snapshot`), and the native merge/rebase sequencer state machine (`initial_sequencer_snapshot`, `sequencer_step`).
3. `gc_graph`: GC horizon selection (`select_horizon_index`), transitive reachability, and Format 5 pack liveness classification (`compute_gc_plan`, proving reachable records and surviving shared chunks are never deleted).
4. `codecs`: bounded binary framing (`add_sizes`, `checked_field`, `check_count`) and canonical binary codecs for `Policy`, `Operation` (v1/v2), `View` (v2–v6), `PendingRecord` (v1/v2), `PseudoState`, `DelegatedRecord` (v6), `MutationPlan` (tags 1–15), `ChunkRecipe`, and packed CAS headers/index bodies.

`git2-core` delegates all covered safety checks and binary record codecs directly to `git2-kernel` with zero duplicated logic. Deductive Verus specifications (`#[cfg_attr(verus_keep_ghost, verus_spec(...))]`) and Kani harnesses (`#[cfg(kani)]`) live directly on the production functions with zero Verus/Kani crates in `Cargo.toml`/`Cargo.lock`, verified via pinned `scripts/verify-kernel.sh` and a dedicated `.github/workflows/verify-kernel.yml` workflow. Extend `trace.rs`, `protocol_traces.rs`, and `scripts/verify-tla.sh` to export and TLC-validate runtime failpoint/recovery traces across all 6 protocols (`PendingTransaction`, `GcHorizon`, `SidecarMigrate`, `PackedCasGc`, `ReftableStack`, `NativeMergeSequencer`).

**Consequences:** Production `git2-core` safety invariants are proved directly on the compiled code by Verus and Kani without pinning back the workspace Rust toolchain, and all 10 TLA+ protocol specifications plus 6 end-to-end runtime trace validators pass cleanly under TLC.

## Open decisions

Resolved by D020 (explicit `gc`/`storage` retention), D021 (delegated history), D022 (redo UX, 8-hex minimum prefix with collision refusal, strict non-HEAD divergence), D027–D031 (stash reflog, per-worktree sidecars, gitlink/sparse policy, SHA-256 records, stat cache/concurrency), D032 (current compatibility target), D033 (operation labels, surgical view-path restore, `verify`, and sidecar archives), D034 (`--json` schema v1, `.git/git2/tags/`, and structured exit codes), D035 (TLA+ specs, runtime trace validation, and codec fuzzing), D036 (format 4 and linked-worktree private-ref isolation), D037–D041 (strict `checkout`, global options/aliases, shared revision/pathspec parsing, generic delegation/plumbing, and worktree/bisect handling), D042–D045 (color/pager, interactive patch mode, submodule/`rebase -i` boundaries, and created-path/rescue rollback), and D046 (reftable and sparse indexes). Remaining decisions for upcoming milestones:

- **Amendment (2026-12-06):** D047–D050 completed all `v0.7` decisions (shallow clones, external filter trust policy, Format 5 packed CAS + undo-safe repack, and `fsmonitor` / opt-in `git2 watch`).
- **Amendment (2026-12-13):** D053–D055 completed `v0.8` M32 (native ORT three-way merge engine, `git2-view\0\x06` multi-stage conflict views, native `merge`/`rebase`/`rebase -i`/`cherry-pick`/`revert`/conflict-`add`/`rm`/`commit`, `NativeMergeSequencer.tla`, `fuzz_view_v6_conflict` + `fuzz_rebase_todo_and_merge`, and native `rerere`), M33 (native `absorb`, `restack`, `split`, and `squash` with zero custom ref namespaces), and `v0.9` M34 (isolated `#![no_std]` + `alloc` zero-dependency `git2-kernel` crate with Verus deductive proofs, Kani bounded model-checking harnesses, zero-duplication delegation from `git2-core`, dedicated pinned-toolchain CI workflow, and full 6-protocol TLA+ runtime trace validation). Remaining decisions for upcoming milestones (`v1.0`–`v1.1+`):
- power-loss filesystem durability testing harness under strict sidecar sync rules (`v1.0` M35);
- whether `v1.0` retains `git` subprocess delegation for wire transport or adopts native protocol libraries (`v1.0` M35);
- macOS (APFS case-insensitivity/Unicode normalization) and Windows (NTFS handles/ACLs/symlinks) recovery semantics (`v1.1+` M36).
