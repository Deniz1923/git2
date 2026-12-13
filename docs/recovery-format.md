# Recovery format

## Status and compatibility

The recovery sidecar format is currently version 5 (`5\n`) and is experimental. Legacy Formats 1, 2, and 3 are refused in place; Format `4\n` stores are refused on normal opens with explicit migration guidance and are upgraded cleanly in place via `git2 sidecar migrate [--pack]`. All recovery, local mutation, inspection, storage-management, verification, archiving, maintenance, and delegated commands (`init`, `adopt`, `checkpoint [-m <label>]`, `status`, `oplog [--path]`, `restore --view <id|prefix> [--dry-run] [-- <path>...]`, path-scoped `restore` and `restore -p`, `recover [--status | --rollback]`, `reset`, `undo`, `redo`, `add` and `add -p`, `rm`, `mv`, `clean`, `stash`, `commit`, `commit --amend`, `log`, `branch`, `switch`, `checkout`, `tag`, `diff [--view]`, `show [--view]`, `storage`, `gc [--pack]`, `verify`, `sidecar export|import|migrate`, `repack`, `maintenance`, `merge`, `rebase` including `-i`, `cherry-pick`, `revert`, `apply`, `format-patch`, `am`, `worktree`, `submodule`, `bisect`, `range-diff`, the native local plumbing commands, `ls-remote`, `remote`, `clone`, `fetch`, `pull`, `push`) operate over format 5 stores. Plain `diff`/`show` (without `--view`), `completion`, `manpage`, and reading plumbing commands do not open the store.

The reader refuses unknown top-level versions. Format 5 preserves the Format 4 binary view, operation, policy, pending, and loose CAS record formats intact while adding content-defined packed CAS deduplication (`packs/*.g2p` + `.g2i` using FastCDC + zstd, and `recipes/<2>/<62>` `git2-recipe\0\x01`), crash-recoverable `pending/migrate` (`git2-migrate\0\x01`), and `git2 repack` / `git2 maintenance`. Existing loose `cas/` records remain valid and readable transparently alongside `recipes/` + `packs/` (payloads `< 64 KiB` remain loose zlib CAS; `>= 64 KiB` payloads can pack on `sidecar migrate --pack`, `gc --pack`, or `maintenance`). Streamed CAS writes use zlib level 1 while legacy in-memory writes use level 6; both are valid RFC 1950 with SHA-256 over the uncompressed bytes. Background monitoring is strictly opt-in (`git2 watch`).

SHA-1 stores keep every layout below byte-for-byte: view magic `git2-view\0\x02`, pending `git2-pending\0\x01`, plan `git2-plan\0\x03`, operation `git2-operation\0\x01` (or `\x02` when a label message is attached). Delegated pending records always carry an explicit object-format byte after `git2-delegated\0\x05` (`0x01` = SHA-1, `0x02` = SHA-256). SHA-256 stores use versioned records that carry an explicit object-format byte: view `git2-view\0\x03` + `0x02`, pending `git2-pending\0\x02` + `0x02`, plan `git2-plan\0\x04` + `0x02`, and operation v1/v2 records. Reftable views use `git2-view\0\x04`, shallow views use `git2-view\0\x05`, and multi-stage conflict views use additive `git2-view\0\x06` (emitted canonically only when `conflict_pseudo` is non-empty; encodes `object_format`, `ref_storage`, `head`, multi-stage `index`, `refs`, `files`, `retained_objects` including stage 1/2/3 blobs and `MERGE_HEAD`/`CHERRY_PICK_HEAD`/`REVERT_HEAD` commits, `shallow_oids`, and sorted allowlisted `conflict_pseudo` `(path, content_id)` pairs). `git2.statCache` data and the per-worktree sidecar location are additive and described in [Stat cache](#stat-cache) and [Sidecar location](#sidecar-location).

If initialization or adoption is interrupted and the store has no format, policy, or HEAD, git2 reports the missing entry. Preserve the incomplete directory separately before trying adoption again; git2 does not automatically remove it.

The format is private to one clone. It is stored below the Git directory and never creates refs:

```text
.git/git2/
  format
  policy
  HEAD
  horizon        (optional; written by `git2 gc`)
  lock
  statcache      (optional; v2 derived, rebuildable — see below)
  watch.sock     (transient 0600 Unix socket while opt-in `git2 watch` runs)
  watch.pid      (transient 0600 PID file while opt-in `git2 watch` runs)
  watch.lock     (transient flock handshaking file during `git2 watch` checkpoints)
  tags/<name>    (optional; named checkpoint session tags, added in M21)
  cas/<2 hex>/<62 hex>
  packs/<pack-id>.g2p        (Format 5; zstd-compressed FastCDC chunks)
  packs/<pack-id>.g2i        (Format 5; git2-pidx\0\x01 chunk index)
  recipes/<2 hex>/<62 hex>   (Format 5; git2-recipe\0\x01 chunk list)
  views/<2 hex>/<62 hex>
  operations/<2 hex>/<62 hex>
  pseudo/<2 hex>/<62 hex>   (optional; pre-operation pseudo-state, M25)
  pending/
    active
    plan
    delegated
    migrate                  (Format 4 -> 5 crash-recovery marker, git2-migrate\0\x01)
    stage_<16hex>_<index>
```

`pending/` holds either a native 4-phase transaction (`active`, `plan`, and transient same-filesystem lock-staging files `stage_<16hex>_<index>`) or a delegated Git-subprocess transaction (`delegated`). While no transaction is running or awaiting reconciliation, `pending/` is empty.

The `statcache` is owner-private (0600) derived data: it is never a view, never a reachability root, and may be deleted at any time. Corrupt or unknown-version files are ignored and rebuilt.

## Sidecar location

The store is versioned per worktree rather than per repository. For the main worktree it is `.git/git2/`; for a linked worktree it is the worktree's Git directory, usually `.git/worktrees/<id>/git2/`, discovered through the `.git` `gitdir:` file and `commondir`; for `git init --separate-git-dir` it is the external Git directory. Shared refs and `packed-refs`, the object database, and hooks resolve through the common dir; `HEAD`, the index, per-worktree refs (`refs/worktree/*`, `refs/bisect/*`, `refs/rewritten/*`), and in-progress Git state stay in the worktree git dir. The recovery record layouts are unchanged: only the sidecar's *location* is per worktree. `git worktree remove` deletes that worktree's sidecar.

## Design goals

- Keep recovery metadata unreachable through ordinary Git refs and pushes.
- Preserve Unix paths and Git metadata as bytes rather than requiring UTF-8.
- Deduplicate identical file and index content.
- Make content corruption detectable by name/content verification.
- Keep views and operations immutable.
- Select a new history head only after all referenced immutable records exist.
- Bound decoder allocations when reading untrusted or damaged records.
- Leave room for a durable pending-transaction protocol before mutations ship.

## Non-goals

Version 5 does not:

- encrypt recovery content;
- authenticate content against a secret key;
- perform whole-object binary xdelta across packs beyond FastCDC content-defined chunking and zstd frames;
- garbage-collect unreachable records automatically — `git2 gc` is an explicit, verified operation that publishes a horizon before deleting anything;
- preserve ACLs, ownership, xattrs, or timestamps;
- capture ignored files, config, hooks, or reflogs;
- monitor ordinary Git in the background by default (watching requires explicit opt-in `git2 watch`);
- provide compatibility with Jujutsu or another operation-log format;
- promise cross-platform path equivalence.

Anyone who can modify `.git/git2/` can delete history or replace HEAD with another valid operation. SHA-256 detects accidental corruption and name/content mismatch; it is not an authorization system.

## Identifiers and fanout

Content, views, and operations use SHA-256 over the exact stored bytes. IDs are displayed as 64 lowercase hexadecimal characters.

For an ID:

```text
0123456789abcdef...64 characters total...
```

the corresponding path is:

```text
<namespace>/01/23456789abcdef...remaining 62 characters...
```

The first byte of hexadecimal output provides a 256-directory fanout. Git SHA-1 IDs and recovery SHA-256 IDs are separate types and must never be substituted for one another.

## Top-level files

### `format`

Exact bytes for the current format:

```text
4\n
```

An existing different value is refused as an unsupported repository. Creating the store writes this file atomically. The marker is the only file read before checking for owner-private permissions so that older stores (`1\n`, `2\n`, or `3\n`) can be identified without modifying them.

### `policy`

Exact layout: the 13-byte magic `b"git2-policy\0\x01"` followed by the eligible regular-file limit as an unsigned 64-bit little-endian integer. The default is 104,857,600 bytes (100 MiB); the maximum is 1,073,741,824 bytes (1 GiB). Zero is allowed. The policy is immutable and applies to later automatic imports as well as adoption.

### `HEAD`

`HEAD` contains the full operation ID as lowercase hexadecimal followed by one newline:

```text
<64 hex>\n
```

It points to an entry in `operations/`, not directly to a view. The selected operation’s `after` field identifies the current recovery view.

`set_head` verifies the selected operation, its immediate parent when present, and its before/after views before publishing the pointer. It does not walk the entire history or verify every referenced CAS payload.

### `horizon`

An optional additive pointer, created only by a successful `git2 gc` with a keep policy. Exact bytes:

```text
<64 hex>\n
```

That is 64 lowercase hexadecimal characters naming an operation on the current parent chain, followed by one LF (65 bytes total) — the same layout as `HEAD`, using the same create-new/fsync/rename/fsync publication discipline. It names the **oldest kept** operation. A store that has never been collected has no `horizon` file and `horizon()` returns `None`.

A missing file means "no collection"; a present but malformed file is corruption, never silently ignored: a missing trailing newline is reported as `git2 horizon has no newline`, and a non-hex body is reported by `ContentId::from_hex`. `RecoveryStore::chain()` walks from `HEAD` toward the root but stops after reading the horizon operation, never reading its parent; `oplog` uses that chain, while `undo`/`redo` refuse to cross the horizon with gc's "undo cannot cross removed history" message. Because a collected parent may have been deleted, readers that ignore `horizon` can mistake it for corruption.

### Named checkpoint tags (`tags/<name>`)

Created lazily on `git2 checkpoint --tag <name>` using owner-private modes (`0700` directory, `0600` files) and atomic `HEAD`-style 65-byte `<64 hex>\n` pointer publication. Valid names are `1..=128` ASCII characters matching `[A-Za-z0-9._-]`, excluding `.`, `..`, leading `-`, `tmp_git2_`, and any `8..=64` ASCII hex string so tags never collide with `IdPrefix` resolution. Tagged views (and their transitive CAS/object closures) are reachability roots for `git2 gc`, audited by `git2 verify`, and included in `git2 sidecar export|import`. A crash rollback also creates an ordinary tag named `rollback-<16 hex>` pointing at the saved pre-rollback live view; it is deleted like any other checkpoint tag and pins that rescue view for `gc`.

### `lock`

`lock` is opened as a regular file and protected with a non-blocking exclusive advisory file lock. The file may remain after a process exits; lock ownership is associated with the open file descriptor and is released by the operating system.

The lock coordinates git2 writers only. Ordinary Git does not acquire it.

## Primitive encoding

Unless stated otherwise:

- integers are unsigned 64-bit little-endian values;
- signed timestamps are signed 64-bit little-endian values;
- IDs inside binary records are raw 32-byte SHA-256 digests, except Git object IDs: 20 raw bytes in SHA-1 stores and 32 raw bytes in SHA-256 stores, as declared by the record's format byte;
- byte strings are `u64 length` followed by exactly that many bytes;
- counts are `u64` values followed by that many records;
- no alignment or padding bytes are inserted.

Decoder limits:

- maximum byte-string field length: 16 MiB;
- maximum record count in one counted collection: 10,000,000;
- counts and lengths must fit the current platform’s `usize`;
- trailing bytes after the declared record are rejected.

Before allocation, decoders also verify that each record count is plausible for bytes remaining. Whole views are limited to 64 MiB and operations to 1 MiB; short control files have tighter limits. CAS payloads are capped at 1 GiB independent of the configured per-worktree-file limit. Readers check size before and during I/O and check digests after reading; encoders preflight field/count and total-size limits before building output. Eligible regular-file capture, restore, and Git-object rehydration stream in 64 KiB chunks with incremental SHA-256/SHA-1 and zlib; retention of Git object payloads during capture still materializes individual objects up to 128 MiB, so these checks do not make it a streaming backup tool.

## CAS records

`cas/` stores RFC 1950 zlib-compressed payload bytes on disk. The filename is the SHA-256 digest of the **uncompressed** payload bytes, not of the compressed stream.

Current CAS consumers:

- raw Git index bytes;
- regular file content;
- executable file content;
- symlink target bytes;
- canonical bytes of retained Git objects (blob, tree, commit, and tag payloads with their framing).

Reads bound the compressed file size (`limit + 1 MiB`), inflate incrementally with a strict `limit` cap on uncompressed bytes, reject truncated streams (including truncated Adler-32 trailers: `truncated compressed CAS content <id>`) and any trailing bytes after the zlib stream end (`compressed CAS content <id> has trailing bytes`), and recompute SHA-256 over the uncompressed bytes (`recovery content <id> has the wrong digest`). Writing an ID whose `cas/` entry already exists reads and decompresses the existing record and verifies that its uncompressed bytes match byte for byte; different existing content is treated as corruption (`immutable record <name> has unexpected content`).

Streamed writes (`put_content_from_reader`) use `Compression::fast()` (zlib level 1) and 64 KiB chunks, publishing through a create-only temporary and digest verification before the rename; legacy in-memory writes use level 6. Both produce RFC 1950 streams, the filename remains SHA-256 of the *uncompressed* payload, and dedup compares decompressed windows, so a level-1 write deduplicates against a level-6 record with identical bytes. Streamed restore writes into a staged temporary sibling and renames only after verification, so a corrupt CAS payload never leaves a partially written worktree file. A file that changes dev/ino/size/mtime between classification and streaming is refused (`eligible file "<path>" changed while being captured`).

## View records

### Purpose

A view describes one complete supported local state. It references large bytes through CAS IDs.

### Magic and version

Every SHA-1 view starts with these 11 bytes:

```text
67 69 74 32 2d 76 69 65 77 00 02
 g  i  t  2  -  v  i  e  w NUL v2
```

In source notation the magic is `b"git2-view\0\x02"`. SHA-256 views instead start with the 11 bytes `b"git2-view\0\x03"` (v3) followed by one format byte `0x02` (`0x01` = SHA-1, `0x02` = SHA-256; only `0x02` is valid for v3). The rest of the v3 body is identical to v2 except that each retained Git object ID is 32 bytes instead of 20. A view of a reftable repository starts with `b"git2-view\0\x04"` (v4) followed by the format byte and one ref-storage byte (`0x00` = files, `0x01` = reftable); its body is the v2/v3 body with oids of the declared width. Its refs are files-shaped records synthesized from the reftable stack (no `packed-refs` record). Shallow repositories with a non-empty `<common_dir>/shallow` boundary list use `b"git2-view\0\x05"` (v5), carrying the same header byte layout as v4 (`object_format` + `ref_storage`) plus `shallow_count: u64` and strictly increasing `shallow_oids[shallow_count]` at the end of the body. Unshallow files-backend views keep v2/v3 byte-for-byte (and unshallow reftable views keep v4 byte-for-byte). Readers accept v2, v3, v4, and v5, refuse unknown versions and an incompatible format byte, and refuse a view whose format differs from the repository's. A v3 view bound to SHA-1 or a v2 view bound to SHA-256 is corruption (`corrupt git2 recovery data: view uses the <format> object format but the repository uses <expected>`).

### Layout

```text
magic:                  11 bytes (v2/v3/v4/v5; v3 adds 1B format; v4/v5 add format + ref_storage)
head:                   bytes
ref_count:              u64
refs[ref_count]:
  name:                 bytes
  value:                bytes
index_marker:           u8
index_id:               32 bytes, only when marker = 1
file_count:             u64
files[file_count]:
  path:                 bytes
  kind:                 u8
  content_id:           32 bytes
retained_object_count:   u64
retained_objects[retained_object_count]:
  oid:                   20 bytes (SHA-1) or 32 bytes (SHA-256), raw Git OID
  content_id:            32 bytes
shallow_count:           u64, only when magic is v5 (\x05)
shallow_oids[shallow_count]:  20 or 32 bytes each, strictly increasing raw Git OIDs
end of record
```

The only valid index markers are:

| Value | Meaning |
| --- | --- |
| `0` | No index existed |
| `1` | A raw index exists at `index_id` in CAS |

File kind codes:

| Value | Meaning | CAS payload |
| --- | --- | --- |
| `1` | Regular file | Exact file bytes |
| `2` | Executable file | Exact file bytes |
| `3` | Symbolic link | Link-target path bytes |

Ref records contain paths relative to the Git directory, such as `refs/heads/main`, plus exact file bytes. If `.git/packed-refs` exists, it is represented by the name `packed-refs` and its exact bytes. The stash reflog is captured verbatim as one extra record named `logs/refs/stash` whose value is the raw `.git/logs/refs/stash` bytes; a malformed stash log (incomplete line, missing message tab, malformed lowercase-hex OID/identity/timestamp/timezone, multi-line message, or NUL byte) refuses capture. This record is sorted with the other refs by byte name and is written to `.git/logs/refs/stash` (lock `.git/logs/refs/stash.lock`) with the same staged-inode/CAS discipline as refs; when absent from the target it is deleted. `refs/stash` and `logs/refs/stash` are excluded from generic reflog append/remove logic so undo/redo restore the stash list byte-for-byte.

File records are generated from a path-sorted map. Paths use `/` separators in Git/index form and are interpreted as Unix bytes by the current repository implementation.

The retained-object map is ordered by strictly increasing Git object ID, so duplicates are invalid. It is populated by adoption, automatic imports, and explicit checkpoints with the Git object closure described below, and verified before `restore` mutates repository state.

### Retained Git object map

Roots are derived from the *saved* metadata only, not from live refs:

- every physical loose ref and every value in the saved `packed-refs`, including values shadowed by a newer loose ref and peeled OIDs recorded in `packed-refs`;
- the object named by HEAD when it resolves directly, while a valid unborn `refs/heads/` HEAD contributes no object;
- concrete stage-zero index entries (regular, executable, and symlink modes), while intent-to-add placeholder IDs contribute no object;
- valid cache-tree entries (`TREE` extensions that carry an entry count);
- every new OID (the second field) of each entry in the captured `logs/refs/stash` reflog.

- Traversal follows tag → target, commit → tree and (when the commit is not in `shallow_oids`) parents, and tree → subtrees and blobs. Shallow graft commits themselves, their root trees, and reachable non-graft ancestors are required; missing ancestors strictly behind shallow grafts are expected and ignored. Gitlink (`160000`) index and tree entries are opaque: they pin a commit ID but retain no object and are never followed into the submodule's object store. The view maps each Git object ID (20-byte SHA-1 in v2, 32-byte SHA-256 in v3) to the SHA-256 CAS ID of its canonical bytes. A missing required object, a kind mismatch, or an over-limit object refuses the capture before the new view is published. Indexes with resolve-undo (`REUC`) records are refused. Each retained object payload is bounded to 128 MiB, the map to 1,000,000 distinct Git objects, packed delta chains to depth 64 with a 128 MiB aggregate inflated-instruction budget, and the encoded whole view to 64 MiB. Retention reads only local loose and indexed pack files without applying replacement refs. It does not write public refs or objects, and it does not touch Git's index or worktree. A failed capture may leave unreferenced private CAS data (or an incomplete store on first adoption), but it does not select a partial view.

### Captured absence

A missing tracked worktree path is omitted from `files`; the captured raw index still describes its staged/tracked state. `git2 restore` compares the target view with the current eligible namespace and removes current eligible paths absent from the target while preserving ignored files.

## Stat cache

`.git/git2/statcache` is a private (0600), versioned, rebuildable cache for the incremental worktree scan. It is derived data: not a view, not a reachability root, and safe to delete at any time. Corrupt, truncated, unknown-version, unsorted, or digest-mismatched files are ignored and rebuilt after the next successful capture. `git2.statCache = false` disables *reading* the cache; a fresh cache is still maintained so re-enabling works.

Exact layout (v2, all little-endian, no padding):

```text
magic:              16 bytes ("git2-statcache\0\x02")
written_at_sec:     i64
written_at_nsec:    u32
fsmonitor_source:   u8 flag (0 = none, 1 = u64 len + raw bytes <= 4096)
fsmonitor_token:    u8 flag (0 = none, 1 = u64 len + raw bytes <= 4096)
view_id:            u8 flag (0 = none, 1 = 32-byte ContentId)
entry_count:        u64
entries[entry_count], strictly sorted by raw path bytes:
  path:             bytes (u64 length + raw bytes)
  size:             u64
  mtime_sec:        i64
  mtime_nsec:       i64
  ctime_sec:        i64
  ctime_nsec:       i64
  dev:              u64
  ino:              u64
  mode:             u32
  content_id:       32 bytes (raw SHA-256 CAS id)
digest:             32 bytes (SHA-256 over all preceding bytes)
```

Bounds: 64 MiB whole record, 1,000,000 entries, and 16 KiB per path. Legacy v1 (`\x01`) caches are rejected and silently rebuilt to v2 on the next capture. Transient watcher runtime files (`watch.sock`, `watch.pid`, `watch.lock`) live alongside `lock` while `git2 watch` is active and are tolerated by `verify` and excluded from `gc`/`sidecar export`. An entry is reused only when every stat field still matches, the cached content ID is still present in the CAS, and the file's `mtime_sec` is strictly less than `written_at_sec` (Git-style racy-clean protection at whole-second granularity — a file touched in the same second as the cache write is always re-hashed). Symlink targets are always re-read. Entries are refreshed and the cache atomically replaced after every successful content-writing capture.

## Operation records

### Purpose

An operation is an immutable edge between views and forms a singly linked history through parent operation IDs.

### Magic and version

Every unlabeled operation (`v1`) starts with these 16 bytes:

```text
67 69 74 32 2d 6f 70 65 72 61 74 69 6f 6e 00 01
 g  i  t  2  -  o  p  e  r  a  t  i  o  n NUL v1
```

In source notation the `v1` magic is `b"git2-operation\0\x01"`. Operations carrying an optional label message (such as `git2 checkpoint -m <label>`) use `v2` magic `b"git2-operation\0\x02"`, appending a length-prefixed `message` byte field after `kind`. Existing unlabeled operations keep `v1` verbatim so all `v1` identifiers remain unchanged.

### Layout

```text
magic:                  16 bytes ("git2-operation\0\x01" or "git2-operation\0\x02")
parent_marker:          u8
parent_operation_id:    32 bytes, only when marker = 1
before_view_id:         32 bytes
after_view_id:          32 bytes
timestamp_seconds:      i64
kind:                   u8
command:                bytes, only when kind = 3
message:                bytes, only when magic is v2 (\x02)
end of record
```

Valid `v2` `message` fields must be non-empty, contain non-whitespace bytes, contain no NUL bytes, and be at most 65,536 bytes (`MAX_OPERATION_MESSAGE_BYTES`).

Valid parent markers:

| Value | Meaning |
| --- | --- |
| `0` | Root operation; no parent ID follows |
| `1` | A 32-byte parent operation ID follows |

Operation kind codes:

| Value | Meaning | Extra data |
| --- | --- | --- |
| `1` | Adoption baseline | None |
| `2` | State imported from ordinary Git/external edits | None |
| `3` | `git2` command (`checkpoint`, `restore` (view, path, and patch forms), `reset`, `add` (including `-p`), `rm`, `mv`, `clean`, `stash-push`, `stash-apply`, `stash-pop`, `stash-drop`, `commit`, `commit --amend`, `branch`, `switch`, `tag`, `undo`, `redo`, `merge`, `rebase` including `-i`, `cherry-pick`, `revert`, `apply`, `am`, `worktree`, `submodule`, `bisect`, `fetch`, `pull`, `push`, `remote`, `pre-hook`, `hooks`; rendered by `oplog` as `git2:<command>`) | One length-prefixed command byte string |
| `4` | Opt-in `git2 watch` background auto-checkpoint (rendered by `oplog` as `git2:watch`) | None |

Timestamps are whole seconds relative to the Unix epoch. They are descriptive, not part of ordering; parent links define order. Times before the epoch are represented as negative values.

An adoption operation has no parent and currently uses the same view ID for `before` and `after`. An external import points to the previous selected operation, uses its current view as `before`, and the newly captured view as `after`. An explicit checkpoint uses kind 3 with the command byte string `checkpoint`; when unlabeled (`v1`) and the state changed it points to the previous selected operation with the current view as `before` and the new view as `after`, while an unchanged unlabeled checkpoint appends no operation and reuses the current operation and view. A labeled checkpoint (`-m <label>`, `v2`) always appends an operation even when `before == after` so the label is never silently dropped. Embedded remote URL credentials (`scheme://user:secret@host`) are redacted (`https://***@host`) before persisting delegated command strings, and `git2 undo` explicitly refuses operations whose command is `push` or begins with `push `.

## Sidecar archives (`git2 sidecar export | import | migrate`)

`git2 sidecar export <archive>` writes a standalone, SHA-256-verified binary archive of a verified format-5 sidecar (after acquiring the advisory lock, refusing non-empty `pending/`, and passing a full read-only `verify` audit):

```text
magic:                  22 bytes ("git2-sidecar-archive\0\x01")
object_format:          u8 (0x01 = SHA-1, 0x02 = SHA-256)
entry_count:            u64
entries[entry_count]:   strictly sorted by UTF-8 relative path
  path:                 bytes (<= 4096 bytes)
  data:                 bytes (raw on-disk bytes; CAS entries stay zlib-compressed, packs/recipes verbatim)
archive_sha256:         32 bytes (SHA-256 over all preceding bytes)
end of archive
```

Only allowlisted relative paths (`format`, `policy`, `HEAD`, optional `horizon`, `tags/*`, and lowercase-hex `operations/<2>/<62>`, `views/<2>/<62>`, `cas/<2>/<62>`, `recipes/<2>/<62>`, `packs/<64hex>.g2i`, `packs/<64hex>.g2p` entries within per-kind size caps) are accepted; `lock`, `statcache`, `pending/`, temporary files, traversal components, unsorted/duplicate paths, format mismatches, and trailing bytes are refused. `git2 sidecar import <archive>` refuses existing sidecars, verifies the full archive digest inside a private staging directory, runs full `verify_store` validation before atomic `renameat_with(..., NOREPLACE)` publication into `<git_dir>/git2`, and cleans up any staging directory on failure. Format `4\n` sidecars upgrade cleanly in place with `git2 sidecar migrate [--pack] [--dry-run] [--json]` (preserving loose copies until `format` flips atomically to `5\n`, guarded by `pending/migrate` `git2-migrate\0\x01`).

### Format 5 Packed CAS codecs (`packs/*.g2p`, `packs/*.g2i`, `recipes/*`)

- **`ChunkRecipe` (`git2-recipe\0\x01`)**: total logical length `u64`, `u32` chunk count, sequence of `(chunk_id: [u8; 32], logical_len: u32)`, trailing 32-byte SHA-256 (verified `content_id == whole_payload_sha256`).
- **`PackIndex` (`git2-pidx\0\x01`)**: `pack_id` `[u8; 32]`, `u32` entry count, sorted entries `(chunk_id: [u8; 32], offset: u64, compressed_len: u32, raw_len: u32, crc32: u32)`, trailing 32-byte SHA-256.
- **`PackData` (`git2-pack\0\x01`)**: concatenated per-chunk `zstd` frames whose offsets and CRC32s are authoritative in `.g2i`, followed by a trailing 32-byte SHA-256 of the whole `.g2p` stream. Decoding verifies bounds (`single_frame().take(raw_len + 1)`) against zstd bombs.

## Atomicity and durability

Sidecar directories are created with mode `0700` and files with `0600` (a stricter process umask can remove permissions). Git2 checks ownership against the effective user and rejects group/other access to store entries. It checks file types and uses descriptor-relative opens that do not follow symlinks inside the store.

Immutable records and mutable pointers follow this pattern:

1. Create the parent directory.
2. Create a unique temporary file with `create_new`.
3. Write all bytes.
4. `fsync` the file.
5. Publish an immutable record without replacing an existing entry, or rename a mutable pointer into place.
6. `fsync` the parent directory. Sync parents of newly created directories as well.

Temporary names contain the process ID and an in-process monotonic counter. If another writer wins an immutable-record race, the loser removes its temporary file and verifies the destination bytes.

On Unix, rename replaces an existing mutable pointer such as `HEAD` atomically. The advisory lock prevents cooperating git2 writers from racing that update.

File and directory sync failures are reported as errors. A failure after publication can leave the new entry visible without a durability guarantee. This is not a mutation journal or proof of recovery after power loss.

## Reachability and collection

The reachable history is:

```text
HEAD
  → operation
      → before view
      → after view
      → parent operation
          → ...            (stops after the horizon operation, when present)
```

Views reference CAS content: raw index bytes, regular/executable file content, symlink targets, and canonical bytes of retained Git objects (blob, tree, commit, tag). The captured `logs/refs/stash` record is metadata in the view, and every new OID in it is a retained Git-object root; `refs/stash` and its log are never generic reflog actions. Gitlink pointers retain no objects. The optional `statcache` is derived data and is never a root. Active pending records add roots: every view ID and every CAS-bearing content ID named by `pending/active` and `pending/plan` are retained even when no operation references them. Reflog actions (tags 12 and 13) and ref/dir/HEAD actions carry no CAS IDs; all CAS-carrying action variants remain reachable roots. `pending/` is also checked for emptiness — any entry, including debris, refuses collection before the first deletion.

The store may contain unreachable CAS, view, or operation records after an interrupted write or deduplication race. There is no automatic garbage collector; unreachable immutable data is harmless except for disk use. `git2 storage` reports the footprint under the advisory lock, splitting reachable and unreachable bytes. `git2 gc` performs explicit collection:

1. Verify every `cas/`, `views/`, and `operations/` record (decode + digest + bounded compressed CAS verification) before the first write; any failure refuses with zero deletions.
2. Compute reachability from HEAD along the horizon-aware chain, including both views of each kept operation, every CAS ID they reference, and active pending roots.
3. With `--keep-last N`, keep the newest N operations; with `--keep-days D`, keep the contiguous recent prefix from HEAD whose timestamps are within D days (HEAD is always kept). Publish the oldest kept operation ID in the durable `horizon` pointer **before** deleting anything.
4. Delete in order: horizon pointer (when newly written), operations oldest-first, views, then unreferenced CAS/retained objects and temp debris, removing each fanout directory when it becomes empty. Interrupted runs recompute reachability and finish idempotently.

Without a keep flag, only unreachable records are deleted and no horizon is written. `--dry-run` computes the identical plan without taking the advisory lock or writing a byte. Collection never prunes a record reachable from the retained chain or from pending state.

## Pending transactions

The transaction layer (`crates/git2-core/src/transaction.rs`) drives two pending-state formats under `.git/git2/pending/`:

- a constrained 4-phase state machine (`Prepared -> Applying -> Finalizing -> Committed`) over 15 fixed primitive checked actions (`pending/active` + `pending/plan`) for local mutations (including clean `apply` and single-step `bisect` `start`/marks/`skip`/`reset`/`replay` via `Action::WritePseudoFile` tag `15`);
- a delegated/conflict journal (`PendingPhase::Delegated = 5`, `pending/delegated`) for `git`-delegated network, remote-tracking, history, and remote-submodule mutations (`fetch`, `pull`, `push`, `remote remove`, `remote rename`, `merge`, `rebase` including `-i`, `cherry-pick`, `revert`, remote-URL `submodule add`/`update`) as well as conflict-, child-, or multi-worktree-scoped native commands (`apply --3way`, `am`, `bisect run`, `worktree add/remove/prune`, local `submodule add`/`update`).

Version map for the three record kinds:

| Record | SHA-1 (written) | SHA-256 (written) | Decode also |
| --- | --- | --- | --- |
| `pending/active` | `git2-pending\0\x01` | `git2-pending\0\x02` + `0x02` | both versions |
| `pending/plan` | `git2-plan\0\x03` | `git2-plan\0\x04` + `0x02` | both versions |
| `pending/delegated` | `git2-delegated\0\x06` + `0x01` | `git2-delegated\0\x06` + `0x02` | v6 only |

Readers reject unknown record versions and any delegated object-format code other than `0x01` or `0x02`; older delegated versions have no compatible pseudo-state section and are refused rather than reinterpreted. CAS IDs, policy, `HEAD`, `horizon`, fanout, timestamps, and all other fields are unchanged; only record headers and Git-object-ID widths differ.

### `pending/active` (`b"git2-pending\0\x01"` / `b"git2-pending\0\x02"`)

Whole record limit: 1 MiB (`MAX_OPERATION_BYTES`), atomically replaced via staged temp write + `fsync` + `renameat` + directory `fsync`.

```text
magic:              14 bytes ("git2-pending\0\x01"; v2 is the same 14 bytes with \x02) + one format byte for v2
tx_id:              32 bytes (SHA-256 of parent, before_view, target_view, plan_id, timestamp, command)
parent_operation:   32 bytes
before_view:        32 bytes
target_view:        32 bytes
plan_id:            32 bytes (SHA-256 of pending/plan)
timestamp_seconds:  i64
command:            bytes
phase:              u8 (1=Prepared, 2=Applying, 3=Finalizing, 4=Committed)
next_action:        u64
lock_owner_marker:  u8 (0=None, 1=Present)
  when marker = 1:
    action_index:   u64
    dev:            u64 (st_dev of staged lock inode)
    ino:            u64 (st_ino of staged lock inode)
    lock_rel_path:  bytes (relative to .git/, e.g. "index.lock")
    stage_name:     bytes (filename inside pending/, e.g. "stage_<16hex>_<index>")
end of record
```

### `pending/plan` (`b"git2-plan\0\x03"` / `b"git2-plan\0\x04"`)

Whole record limit: 64 MiB (`MAX_VIEW_BYTES`). Written and synced before `pending/active` is published.

```text
magic:              11 bytes ("git2-plan\0\x03" for SHA-1; SHA-256 uses \x04 + one format byte)
action_count:       u64
actions[action_count]:
  tag:              u8
  payload:          tag-specific fields
end of record
```

Action tags:

| Tag | Variant | Payload |
| --- | --- | --- |
| `1` | `RehydrateObject` | `oid: 20 bytes (SHA-1 v1) or 32 bytes (SHA-256 v2)`, `content: 32 bytes` |
| `2` | `WriteWorktreeEntry` | `path: bytes`, `expected_before: u8 marker + (kind: u8, content: 32B, mode: u32 LE)`, `target: (kind: u8, content: 32B, mode: u32 LE)` |
| `3` | `RemoveWorktreeEntry` | `path: bytes`, `expected_before: (kind: u8, content: 32B, mode: u32 LE)` |
| `4` | `EnsureDir` | `path: bytes`, `mode: u32 LE` |
| `5` | `RemoveEmptyDir` | `path: bytes`, `mode: u32 LE` |
| `6` | `WriteIndex` | `expected_before: u8 marker + optional 32B`, `target: 32 bytes` |
| `7` | `RemoveIndex` | `expected_before: 32 bytes` |
| `8` | `WriteRef` | `name: bytes`, `expected_before: u8 marker + optional bytes`, `target: bytes` |
| `9` | `RemoveRef` | `name: bytes`, `expected_before: bytes` |
| `10` | `WritePackedRefs` | `expected_before: u8 marker + optional bytes`, `target: u8 marker + optional bytes` |
| `11` | `WriteHead` | `expected_before: bytes`, `target: bytes` |
| `12` | `AppendReflog` | `path: bytes`, `line: bytes`, `move_marker: u8` (`0`=none, `1`=source follows), `move_source: bytes` only when marker = `1` |
| `13` | `RemoveReflog` | `path: bytes` |
| `14` | `WriteShallow` | `expected_before: u8 marker + optional bytes`, `target: u8 marker + optional bytes` |
| `15` | `WritePseudoFile` | `path: bytes`, `expected_before: u8 marker + optional bytes`, `target: u8 marker + optional bytes` |

Every `mode` holds exact Unix permission bits (`0..=0o7777`), or `0xffffffff` when the default mode applies. It is a write hint used by `mv`, not part of an entry's identity. Plans written with the earlier `\x01`/`\x02` headers are refused.

Tag 12 is executed immediately before the corresponding ref write. The line is the exact Git reflog record `<old-hex> <new-hex> <Name <email>> <unix-ts> <tz>\t<message>\n`; a created ref uses 40 zero hex in SHA-1 stores and 64 zero hex in SHA-256 stores. The append uses `O_APPEND` + `write_all` + file `fsync` + parent-directory `fsync`. Appends are replay-aware: when the pending cursor still points at the append, a fully written identical line is skipped and a partial line that byte-prefixes it is completed from the exact offset; independently of replay, any other unterminated tail is truncated back to the last `\n` (`set_len` + `sync_all` + parent `fsync`) before appending. There is no fixed prefix-length threshold, so the same logic handles 40-hex and 64-hex lines. A fresh invocation always appends its own line even when the previous line is byte-identical (same identity and whole-second timestamp). When `move_marker = 1`, an existing log is moved from `move_source` to `path` first (branch rename / D/F ref layout). Tag 13 removes a deleted branch or tag reflog and prunes empty log directories. Reflog lines are append-only history: rollback restores refs but keeps lines already appended, and `undo`/`redo`/`restore` append new lines instead of rewinding old ones. Reflogs are not captured in recovery views.

### `pending/delegated` (`b"git2-delegated\0\x06"`)

Whole record limit: 1 MiB (`MAX_OPERATION_BYTES`). Written and synced after capturing `before_view` for delegated network and history mutations (`fetch`, `pull`, `push`, `remote remove/rename`, `merge`, `rebase` including `-i`, `cherry-pick`, `revert`), remote-URL `submodule add`/`update`, and conflict-, child-, or worktree-creation-scoped native commands (`apply --3way`, `am`, `bisect run`, `worktree add/remove/prune`, local `submodule add`/`update`). Note that in-memory `PendingPhase::Delegated = 5` is reported by `git2 recover --status` whenever `pending/delegated` is present (there is no `pending/active` or `pending/plan` file for delegated transactions). `--continue` and `--skip` run inside the original pending record so the single appended operation keeps the original `before_view`; `--edit-todo` writes only Git's todo list and keeps the record; `--abort` rolls the record back byte-for-byte without calling the matching `git ... --abort`.

```text
magic:                    16 bytes ("git2-delegated\0\x06")
object_format:            u8 (0x01 = SHA-1, 0x02 = SHA-256)
tx_id:                    32 bytes (SHA-256 of parent, before_view, timestamp, command, allow_conflict_rollback)
parent_operation:         32 bytes
before_view:              32 bytes
timestamp_seconds:        i64
command:                  bytes (embedded URL userinfo redacted as "***")
allow_conflict_rollback:  u8 (0=False, 1=True)
pseudo_state_marker:      u8 (must be 1)
pseudo_state_count:       u64 (0..=16)
  repeated count times:
    name:                 bytes (u64 length + raw bytes; no `/`, `\`, NUL, `.` or `..`)
    present:              u8 (0=absent, 1=present)
    bytes:                u64 length + raw bytes (only when present = 1)
created_path_count:       u64 (0..=16)
  repeated count times:
    path:                 bytes (u64 length + raw bytes)
    absolute:             u8 (0=worktree-relative, 1=absolute)
    kind:                 u8 (1=linked worktree, 2=submodule worktree)
    expected_head:        u8 marker + bytes (optional: the HEAD the command is expected to create)
existing_admin_count:     u64 (0..=64)
  repeated count times:
    admin_id:             bytes (a `<common>/worktrees/<id>` name that existed before Git ran)
end of record
```

The pseudo-state section stores the exact pre-command bytes (or absence) of a bounded, fixed list of Git-dir files that recovery views do not capture: `ORIG_HEAD`, `FETCH_HEAD`, `BISECT_START`, `BISECT_LOG`, `BISECT_NAMES`, `BISECT_TERMS`, `BISECT_EXPECTED_REV`, `BISECT_ANCESTORS_OK`, `BISECT_HEAD`, `BISECT_FIRST_PARENT`, `BISECT_RUN`, and `BISECT_RESET_WHEN_FOUND` (on `RefStorage::Reftable`, `ORIG_HEAD` and `BISECT_HEAD` are stored in the reftable stack rather than raw loose files and are skipped in pseudo-state capture/restore). It is captured before `pending/delegated` or a single-step `bisect` `pending/active` transition is published. A marker other than `1`, a count above 16, an unsafe name, truncation (`truncated marker` / `truncated byte field`), or trailing bytes is corruption.

The created-path section is written before Git runs. Each entry names a path the command is about to create and therefore proves that rollback may consider removing it. Linked-worktree paths are absolute; submodule worktree paths are worktree-relative. A relative path with empty, `.`, or `..` components, an absolute path without a root, a kind/absolute mismatch, more than 16 entries, NUL bytes, or trailing data is corruption. Rollback never parses the human-readable `command` text to discover paths. A linked worktree is removed only when its admin id is not in `existing_admin_count`, its admin `gitdir` file and the target's `.git` file point at each other, its `HEAD` matches `expected_head` (when recorded), and the checkout holds no user data (no changed, untracked, ignored, or materialized skip-worktree files, no dirty submodule content, and no commits reachable only from it); an empty target directory is removed only when no admin points at it. A submodule worktree is removed only when its `.git` file points at the exact module directory for that path. Anything else is refused with the path to inspect.

`pseudo/` is an additive namespace next to `cas/`, `views/`, `operations/`, and `tags/`. It stores one fanout record per operation ID containing an encoded `git2-pseudo\0\x01` snapshot of the pre-operation pseudo-state:

```text
magic:        13 bytes ("git2-pseudo\0\x01")
file_count:   u64 (0..=16)
files[file_count]:
  name:       bytes
  present:    u8 marker (0=absent, 1=present; encoded as optional bytes)
  bytes:      u64 length + raw bytes, only when present
end of record
```

`git2 verify` decodes each snapshot and requires its operation to exist; `git2 storage` counts it; `git2 gc` removes snapshots whose operation is not retained. `git2 sidecar export`/`import` deliberately does **not** carry `pseudo/`: an imported sidecar keeps views and operations but loses the pseudo-state needed for undo/redo of `BISECT_*`, `ORIG_HEAD`, and `FETCH_HEAD` changes. A delegated crash rollback that would discard live state first captures it as a normal view and pins it with an ordinary `tags/rollback-<16 hex>` checkpoint tag, so no extra record kind is needed.

Delegated recovery and rollback behavior:

- **Conflict detection:** `has_git_conflict_state` inspects `.git/` for `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge`, `rebase-apply`, `sequencer`, or unmerged stage `!= 0` (or unparseable) index entries. If conflict state is present, plain `git2 recover` refuses and instructs the user either to resolve conflicts in Git and re-run `git2 recover` or to run `git2 recover --rollback`.
- **Clean/resolved `git2 recover`:** strips any optional `REUC` (resolve-undo) extension left in `.git/index` after manual Git conflict resolution (while refusing a foreign `index.lock`), captures `after_view`, returns `Aborted` if `after_view == before_view`, or writes and selects the `Operation` (`Git2(command)`) and removes `pending/delegated` idempotently.
- **Conflict-safe `git2 recover --rollback`:** refuses any foreign Git lockfiles. It first inspects the live index and, if it is undecodable, split/sparse, has unmerged stages, or carries a `REUC` extension, replaces it with the exact raw index bytes from the durable `before` view — this happens *before* any Git state is removed, so aborting after a staged conflict resolution cannot get stuck. It then deletes transient Git state files (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `AUTO_MERGE`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `MERGE_AUTOSTASH`, `SQUASH_MSG`, `MERGE_RR`) and directories (`rebase-merge`, `rebase-apply`, `sequencer`), never touching anything under `rr-cache/`. It then restores every captured pseudo-state file byte-for-byte (removing files that were absent before the command, including `BISECT_LOG`), so pseudo-state is restored rather than deleted. Finally it applies the verified restore plan back to `before_view`, verifies `actual_before == before_view`, and removes `pending/delegated`.

### Lock ownership, temp debris, and recovery procedure

1. **Pre-write durability:** The runner acquires `.git/git2/lock`, checks for any active pending record (`pending/active` or `pending/delegated`), verifies `expected_head`, captures live state (publishing `external-git` if live state matches `before_view` and differs from `current_view`), writes `pending/plan`, and writes `pending/active` (`Prepared`) before touching any Git or worktree entry.
2. **Staged-inode Git lock attribution:** Lock-based Git metadata actions (`WriteIndex`, `RemoveIndex`, `WriteRef`, `RemoveRef`, `WritePackedRefs`, `WriteHead`, `WriteShallow`) first create `pending/stage_<16hex>_<index>` (`O_CREAT | O_EXCL`), record its `(st_dev, st_ino)` in `pending/active` (`Applying`), and then hard-link (`linkat`, never replacing) to `<target>.lock`. On collision (`EEXIST`) or during recovery/rollback, git2 verifies `(st_dev, st_ino)` matches `pending/active`; any unknown lock is refused byte-for-byte untouched.
3. **Worktree temp debris:** Checked atomic worktree entry writes create `.git2-tmp-<16hex>-<index>` in the target's validated parent directory (`O_NOFOLLOW`, `fsync` + `renameat` + parent `fsync`). Recovery and rollback unlink any leftover `.git2-tmp-*` sibling before proceeding.
4. **Idempotent reconciliation (`recover`) and rollback (`rollback`):**
   - Neither `pending/active` nor `pending/delegated`: clean up any orphan `pending/plan` or `stage_*` debris and return `Clean`.
   - `pending/delegated` exists: reconcile or roll back using the delegated protocol above.
   - `HEAD` already equals deterministic `operation_id`: release any verified owned lock, clean temp/pending files, and return `Finalized` without appending duplicate operations.
   - `phase == Prepared`: recompute the current live view read-only without writes and verify it matches `before_view` (refusing unexpected divergence), clean pending files, and return `Aborted` (or `RolledBack` under `rollback`).
   - `phase == Applying | Finalizing | Committed` (with `HEAD == parent`): `recover` probes outcomes per action (resuming owned locks/unfinished actions, pruning empty ancestor directories under `refs/` on `RemoveRef`, and refusing foreign locks or divergence), verifies live state matches `target_view`, writes the deterministic `Operation`, publishes `HEAD`, cleans pending state, and returns `Finalized`. Alternatively, `rollback` walks reversible actions in reverse up to `next_action` (skipping append-only `RehydrateObject`), verifies `before_view`, cleans pending state, and returns `RolledBack`.

## Restore contract and recovery runbook

The `restore` planner and executor implement the modeled restoration checks:

- verify the target view, every target CAS payload digest, and the full retained Git object closure before touching `.git/` or the worktree;
- refuse pre-existing foreign Git locks on planned metadata targets before mutating worktree files;
- evaluate both current and target ignore profiles (`core.excludesFile` / XDG ignore, `.git/info/exclude`, and captured/live `.gitignore` rules) and refuse ignored-child directory obstructions or ambiguous ignored-to-untracked transitions without writes;
- rehydrate missing required Git objects before publishing refs or index, execute swaps without following symlinks or escaping the worktree, preserve ignored files, and append `git2:restore --view <id>`;
- treat directories ignored in both live and target profiles as out of scope: neither empty nor populated ignored directories are removed, restored, or reported, and submodule directories are opaque. Linked-worktree restores resolve each ref/reflog/index target through the common-vs-per-worktree rule and refuse a target that would move a branch checked out elsewhere.

Operator recovery guidance:

- **Live or stale `git2 watch` runtime files (`watch.sock`, `watch.pid`, `watch.lock`):** inspect via `git2 watch --status` and stop cleanly via `git2 watch --stop` (which also removes stale unreferenced sockets); `verify`, `gc`, and `sidecar export` tolerate active watcher runtime files cleanly.
- **Pending transaction (`pending/active` or `pending/delegated` exists):** run `git2 recover --status` (read-only) or `git2 oplog` (read-only warning mode), then run `git2 recover` to finish cleanly or `git2 recover --rollback` to return to `before_view` if recovery `HEAD` has not yet moved (and abort any conflicted delegated pull or history operation).
- **Unknown Git lock (`*.lock` mismatch):** inspect or stop any concurrent Git/editor process holding `.git/*.lock` before re-running `git2 recover`; git2 never deletes an unattributed lock.
- **Diverged live state:** `undo`/`redo` refuse and name the diverging scopes with an exact `git2 restore --view <12-hex>` hint; `restore --view` remains the supported explicit escape hatch.
- **Collected history (horizon present):** `oplog` stops at the horizon; `undo`/`redo` refuse to cross it. Use `git2 restore --view <view>` for an older kept view. Never hand-edit or remove the `horizon` pointer.
- **Corrupted or legacy sidecar:** do not hand-edit `.git/git2/`; preserve `.git/git2/` externally for diagnosis (formats 1–3 are never auto-migrated or removed).

## Format-change checklist

Any recovery-format change must include:

1. Updated constants and encode/decode tests.
2. Golden binary fixtures for the old and new versions.
3. This document updated byte for byte.
4. A compatibility decision: read old, migrate explicitly, or refuse.
5. Corruption, truncation, oversized-length, and trailing-byte tests.
6. A changelog entry.
7. Review of reachability and garbage-collection implications.
