# Milestone 28 — Packed Sidecar Storage (Format 5), `sidecar migrate` & Undo-Safe Maintenance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate redundant large-file storage in `.git/git2/` over months of daily use by introducing Format `5\n` with FastCDC content-defined chunking + zstd packfiles, shipping an atomic, crash-recoverable `git2 sidecar migrate` (`4 -> 5`) command, and providing native undo-safe `git2 repack` / `git2 maintenance` so packing `.git/objects/` never breaks `git2 undo`.

**Architecture:** Format `5\n` extends the recovery sidecar with `.git/git2/packs/` (immutable zstd-compressed FastCDC chunk packfiles `*.g2p` + binary pack indexes `*.g2i`) and `.git/git2/recipes/<2>/<62>` (immutable chunk-list recipes `git2-recipe\0\x01` keyed by full-payload SHA-256 `ContentId`). Small payloads (< 64 KiB) or newly written payloads may land as loose zlib files in `cas/` and be packed explicitly via `git2 maintenance` / `git2 gc --pack` (or streamed directly into chunks above the threshold), while `RecoveryStore::open_content_reader` transparently serves loose `cas/` or chunked `recipes/`+`packs/` with identical streaming SHA-256 verification and bounded (< 128 MiB) RAM. `git2 sidecar migrate` converts an existing Format `4\n` store into Format `5\n` atomically via a durable `pending/migrate` marker, never deleting any Format 4 data until the Format 5 store is verified. Native `git2 repack` writes standard Git `.pack` + `.idx` v2 files directly in `.git/objects/pack/` without touching `packed-refs`, preserving `git2 undo` compatibility.

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), pure-Rust Gear-hash FastCDC (implemented directly in `git2-core::recovery::cdc` with zero unsafe code), `zstd` / `ruzstd` (or pure-Rust zstd crate verified to uphold `unsafe_code = "forbid"` in workspace; check `zstd-safe` vs pure Rust `ruzstd` + `zstd` dep policy — workspace `unsafe_code = "forbid"` applies to workspace crates, dependencies may use safe Rust wrappers; prefer `zstd` crate with `zstd` feature or pure-Rust `zstd` encoder vetted in Cargo.toml), `sha2`, `crc32fast`, `gix-pack`, TLC (`tla2tools.jar v1.7.4`), `cargo-fuzz`.

**Spec:** [docs/roadmap.md](../../roadmap.md#L352-L362), [docs/recovery-format.md](../../recovery-format.md), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D049).

## Global Constraints

- Format `5\n` marker (`b"5\n"`): existing Format `4\n` stores MUST be refused for writes with an exact actionable message (`run 'git2 sidecar migrate' to upgrade format 4 -> 5`) and never silently mutated or deleted. Formats `1\n`–`3\n` remain refused.
- Every CAS read (loose or chunked-pack) MUST verify the SHA-256 digest of the reconstructed uncompressed logical payload against its `ContentId` before completing, and bound memory to 64 KiB streaming buffers + one chunk (max 256 KiB).
- `git2 gc` MUST trace both loose `cas/` entries and `recipes/` -> `packs/` chunk references, compacting packs cleanly without ever deleting a chunk reachable from any retained operation, tag, or active pending transaction.
- `git2 repack` MUST NEVER rewrite `packed-refs` or prune objects still needed by recent views unless explicitly asked via separate `git2 gc`, and every produced `.pack`/`.idx` MUST pass `git verify-pack -v` and `git fsck --full --strict` (SHA-1 and SHA-256).

## Review Focus

1. **Crash at every step of `git2 sidecar migrate` (`4 -> 5`):** Must resume cleanly via `git2 sidecar migrate` or roll back cleanly via `git2 recover --rollback` without losing a single view, tag, horizon, or CAS blob. Pinned in Task 4 + `SidecarMigrate.tla`.
2. **Corrupt chunk, truncated `.g2p` pack, bad CRC32, or wrong chunk length inside a recipe:** Must return `Error::CorruptRecovery` immediately (never panic, never silently return truncated bytes, never OOM on inflated zstd bomb). Pinned in Tasks 2 & 3 + `fuzz_cas_pack_and_recipe`.
3. **Chunk shared between a pruned operation and a retained operation during `git2 gc`:** GC must mark live chunks from ALL retained recipes (via `HEAD..=horizon`, `tags/*`, and `pending/*`) before rewriting/pruning packs so shared chunks survive. Pinned in Task 5 + `PackedCasGc.tla`.
4. **Concurrent ordinary `git` during `git2 repack`:** `git2 repack` must respect Git's pack publication order (write `.pack` -> fsync -> write `.idx` -> fsync -> sync `objects/pack/` -> optionally prune covered loose objects only after verifying pack index) so an ordinary `git` reader never sees a missing object. Pinned in Task 6.
5. **`sidecar export` / `sidecar import` across Format 5 packed stores:** Exporting a Format 5 store must include `packs/` and `recipes/` (or canonical verified archive entries) and re-import cleanly with `git2 verify` green. Pinned in Task 5.

---

## File Structure

- Create: `crates/git2-core/src/recovery/cdc.rs` — deterministic Gear-table FastCDC chunker (min 16 KiB, avg 64 KiB, max 256 KiB, pure Rust, zero unsafe, streaming `Read` adapter).
- Create: `crates/git2-core/src/recovery/pack.rs` — Format 5 chunk packfile (`*.g2p`), binary pack index (`*.g2i`), recipe codec (`git2-recipe\0\x01`), streaming `PackedCasReader`, `PackBuilder`, and `pack_loose_cas` compactor.
- Create: `crates/git2-core/src/migrate.rs` — atomic, crash-recoverable Format `4 -> 5` sidecar migrator (`git2 sidecar migrate [--pack] [--dry-run] [--json]`) with `pending/migrate` journal.
- Create: `crates/git2-core/src/repack.rs` — native undo-safe `.git/objects/pack/` pack writer (`.pack` v2 + `.idx` v2 with SHA-1 and SHA-256 support, optional OFS_DELTA compression, loose-object pruning) and `git2 maintenance` orchestrator.
- Modify: `Cargo.toml`, `crates/git2-core/Cargo.toml` — add zstd compression dependency (vetted pure-Rust or standard `zstd` crate with bounded decode limits).
- Modify: `crates/git2-core/src/recovery.rs`, `recovery/cas.rs`, `recovery/codec.rs`, `recovery/disk.rs` — bump `FORMAT = b"5\n"`, detect Format `4\n` with migration error, add `packs/` and `recipes/` namespaces, route `read_content`/`open_content_reader`/`has_content`/`put_content_from_reader` transparently across loose + packed CAS.
- Modify: `crates/git2-core/src/gc.rs`, `verify.rs`, `sidecar.rs` — reachability over `recipes/` + chunk refcounts + pack compaction, full verification of packs/indexes/recipes, Format 5 archive export/import.
- Modify: `crates/git2-core/src/fuzz_targets.rs` & Create: `fuzz/fuzz_targets/fuzz_cas_pack_and_recipe.rs`, `fuzz/fuzz_targets/fuzz_git_pack_writer.rs`.
- Create: `spec/tla/SidecarMigrate.tla`, `spec/tla/SidecarMigrate.cfg`, `spec/tla/PackedCasGc.tla`, `spec/tla/PackedCasGc.cfg`; update `scripts/verify-tla.sh`.
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/recovery.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/json_out.rs` — expose `git2 sidecar migrate`, `git2 repack`, `git2 maintenance`, and packed stats in `git2 storage`.
- Test: `crates/git2-core/tests/integration/packed_cas.rs`, `crates/git2-core/tests/integration/repack_maintenance.rs`, `crates/git2-cli/tests/integration/packed_cas_cli.rs` (wired into `main.rs`).

---

## Binary Formats (Format `5\n`)

### Sidecar layout additions under `.git/git2/`
```text
format            -> b"5\n"
cas/<2>/<62>      -> loose zlib CAS (small/unpacked payloads; unchanged RFC 1950 layout)
recipes/<2>/<62>  -> chunk recipe for ContentId when stored in packs/
packs/
  pack-<64hex>.g2p  -> immutable zstd-compressed chunk packfile
  pack-<64hex>.g2i  -> sorted binary chunk index for the corresponding .g2p
pending/
  migrate           -> transient migration journal during 4 -> 5 upgrade
```

### Recipe record (`recipes/<2>/<62>`)
```text
magic:              13 bytes  b"git2-recipe\0\x01"
total_size:         u64       total uncompressed payload bytes (<= MAX_CAS_BYTES)
chunk_count:        u64       (1..=MAX_CHUNKS_PER_RECIPE = 65536)
chunks[chunk_count]:
  chunk_id:         32 bytes  SHA-256 of uncompressed chunk bytes
  uncompressed_len: u32       (1..=262144; sum must equal total_size)
```
*Invariant:* Recipe file path is `recipes/<2>/<62>` where `<64hex>` is the SHA-256 of the **reconstructed logical payload** (the `ContentId`), verified on every read.

### Packfile (`packs/pack-<pack_id>.g2p`) & Pack Index (`packs/pack-<pack_id>.g2i`)
```text
.g2p:
  magic:            11 bytes  b"git2-pack\0\x01"
  entry_count:      u64
  entries[entry_count]:
    chunk_id:       32 bytes  SHA-256 of uncompressed chunk
    raw_len:        u32       (1..=262144)
    compressed_len: u32       zstd frame length
    codec:          u8        0x01 = raw (incompressible), 0x02 = zstd
    payload:        [u8; compressed_len]
    entry_crc32:    u32       CRC32 over (chunk_id..payload)
  trailer_sha256:   32 bytes  SHA-256 of all preceding bytes in .g2p (== <pack_id>)

.g2i:
  magic:            11 bytes  b"git2-pidx\0\x01"
  pack_id:          32 bytes  must match .g2p trailer_sha256
  entry_count:      u64
  entries[entry_count] (strictly sorted by chunk_id):
    chunk_id:       32 bytes
    offset:         u64       byte offset into .g2p
    raw_len:        u32
    compressed_len: u32
  trailer_sha256:   32 bytes  SHA-256 of all preceding bytes in .g2i
```

---

### Task 1: Pure-Rust FastCDC Chunker (`recovery/cdc.rs`)

**Files:**
- Create: `crates/git2-core/src/recovery/cdc.rs`
- Modify: `crates/git2-core/src/recovery.rs`
- Test: `crates/git2-core/tests/integration/packed_cas.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Produces:
  - `pub(crate) const CDC_MIN_SIZE: usize = 16 * 1024;`
  - `pub(crate) const CDC_AVG_SIZE: usize = 64 * 1024;`
  - `pub(crate) const CDC_MAX_SIZE: usize = 256 * 1024;`
  - `pub(crate) struct FastCdc<R> { ... }` yielding `Result<Option<Vec<u8>>>` (or writing into a reusable 256 KiB buffer)

- [ ] **Step 1: Write failing tests for FastCDC determinism, size bounds, and insertion-shift stability**
Assert:
- Concatenating all chunks equals the exact input bytes across 0B, 1B, 16 KiB, 64 KiB, 1 MiB, and 8 MiB inputs.
- Every non-final chunk length is in `CDC_MIN_SIZE..=CDC_MAX_SIZE`.
- Inserting 17 bytes at offset 1000 of a 4 MiB pseudo-random buffer preserves > 90% of chunk SHA-256 IDs (proving content-defined re-synchronization).

- [ ] **Step 2: Run test to verify failure**
Run: `cargo test -p git2-core --test integration packed_cas::cdc`
Expected: FAIL.

- [ ] **Step 3: Implement deterministic 256-entry Gear-table FastCDC with normalized chunking in `crates/git2-core/src/recovery/cdc.rs`**
Use a fixed deterministic Gear hash table (derived from SHA-256 of counter bytes or standard FastCDC constants) with normalized masks (`MASK_S` before avg, `MASK_L` after avg). Reusable 256 KiB sliding buffer keeps RAM strictly O(256 KiB).

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration packed_cas::cdc`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/recovery/cdc.rs crates/git2-core/src/recovery.rs crates/git2-core/tests/integration/
git commit -m "feat(m28): implement bounded-memory pure-Rust FastCDC chunker"
```

---

### Task 2: Packed CAS Codecs (`.g2p`, `.g2i`, `git2-recipe\0\x01`) & Streaming Reader/Writer

**Files:**
- Modify: `Cargo.toml`, `crates/git2-core/Cargo.toml`
- Create: `crates/git2-core/src/recovery/pack.rs`
- Modify: `crates/git2-core/src/fuzz_targets.rs`
- Create: `fuzz/fuzz_targets/fuzz_cas_pack_and_recipe.rs`
- Modify: `fuzz/Cargo.toml`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Test: `crates/git2-core/tests/integration/packed_cas.rs`

**Interfaces:**
- Consumes: `FastCdc`, `ContentId`, `Directory`
- Produces:
  - `ChunkRecipe { total_size: u64, chunks: Vec<(ContentId, u32)> }` with `encode`/`decode`
  - `PackIndex` with binary-search `lookup(chunk_id: ContentId) -> Option<PackLocation>`
  - `PackWriter::add_chunk(chunk_id, raw_bytes)` + `finish(packs_dir: &Directory) -> Result<ContentId>` (publishes `.g2p` then `.g2i` with fsync)
  - `PackedCasReader` implementing `std::io::Read`, streaming chunk-by-chunk with per-chunk SHA-256, CRC32, bounded zstd decompression (<= 256 KiB per chunk), and full-payload SHA-256 verification against `ContentId`.

- [ ] **Step 1: Write failing tests for recipe/pack encode/decode, corruption detection, and multi-version dedup savings**
Assert:
- 10 versions of a 4 MiB file with 4 KiB localized edits per version pack to < 1.5x single-version size (vs ~10x loose).
- Single-bit flip in `.g2p` payload, `.g2i` offset, or `recipe` chunk list returns `Error::CorruptRecovery`.
- Zstd bomb (compressed chunk claiming > 256 KiB uncompressed) is rejected immediately without allocating > 256 KiB.

- [ ] **Step 2: Run test to verify failure**
Run: `cargo test -p git2-core --test integration packed_cas::`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/recovery/pack.rs` and `fuzz_cas_pack_and_recipe`**
Check that incompressible chunks store `codec = 0x01` (raw) when zstd output >= raw length. Enforce strict sortedness in `.g2i` and exact `total_size == sum(uncompressed_len)` in `ChunkRecipe::decode`.

- [ ] **Step 4: Run tests and fuzz smoke**
Run: `cargo test -p git2-core --test integration packed_cas:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add Cargo.toml Cargo.lock crates/git2-core/Cargo.toml crates/git2-core/src/recovery/pack.rs crates/git2-core/src/fuzz_targets.rs fuzz/ crates/git2-core/tests/integration/
git commit -m "feat(m28): implement Format 5 FastCDC+zstd packfiles, indexes, and recipes"
```

---

### Task 3: Integrate Format `5\n` into `RecoveryStore` (Loose + Packed Transparent CAS)

**Files:**
- Modify: `crates/git2-core/src/recovery.rs`, `crates/git2-core/src/recovery/cas.rs`, `crates/git2-core/src/recovery/disk.rs`
- Test: `crates/git2-core/tests/integration/packed_cas.rs`, `crates/git2-core/tests/integration/recovery_format.rs`

**Interfaces:**
- Consumes: `pack::PackIndex`, `pack::ChunkRecipe`, `pack::PackedCasReader`, `pack::PackWriter`
- Produces:
  - `RecoveryStore::initialize` creates Format `5\n` with `packs/` and `recipes/` directories alongside `cas/`
  - `RecoveryStore::open` refuses `4\n` with explicit migration error (`Error::UnsupportedRepository("...format 4... run 'git2 sidecar migrate'...")`) and continues refusing `1\n`–`3\n`
  - `RecoveryStore::open_content_reader` resolves `cas/<id>` OR `recipes/<id>` + `packs/` transparently
  - `RecoveryStore::put_content_from_reader` checks both `cas/` and `recipes/` for dedup; payloads >= `PACK_INLINE_THRESHOLD` (default 256 KiB) may pack incrementally or write loose for `pack_loose_cas` compaction

- [ ] **Step 1: Write failing tests for Format 5 initialization, Format 4 refusal message, and transparent loose/packed reads**
Assert:
- Newly adopted repository has `.git/git2/format == b"5\n"`.
- A fixture with `format == b"4\n"` is refused untouched with guidance naming `git2 sidecar migrate`.
- `read_content` / `open_content_reader` / `has_content` work identically whether a `ContentId` lives in loose `cas/` or packed `recipes/`+`packs/`, and 512 MiB streaming test stays < 128 MiB RSS.

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration recovery_format:: && cargo test -p git2-core --test integration packed_cas::`
Expected: FAIL.

- [ ] **Step 3: Wire Format `5\n` into `RecoveryStore` and update existing format-4 fixture assertions**
Keep existing format-1/2/3 refusal tests intact and add a format-4 refusal test fixture. Ensure `RecoveryStore` caches loaded `PackIndex` handles safely and refreshes on miss.

- [ ] **Step 4: Run core test suite**
Run: `cargo test -p git2-core --test integration`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/recovery.rs crates/git2-core/src/recovery/ crates/git2-core/tests/integration/
git commit -m "feat(m28): upgrade RecoveryStore to Format 5 with transparent loose+packed CAS"
```

---

### Task 4: Atomic, Crash-Recoverable `git2 sidecar migrate` (`4 -> 5`) & TLA+ Spec

**Files:**
- Create: `crates/git2-core/src/migrate.rs`
- Modify: `crates/git2-core/src/lib.rs`, `crates/git2-core/src/transaction.rs`
- Create: `spec/tla/SidecarMigrate.tla`, `spec/tla/SidecarMigrate.cfg`
- Modify: `scripts/verify-tla.sh`
- Test: `crates/git2-core/tests/integration/packed_cas.rs`

**Interfaces:**
- Produces:
  - `pub enum MigrateFailpoint { AfterVerifyFormat4, AfterCreateDirs, AfterPackCas, AfterWriteFormat5, AfterCleanupMarker }`
  - `pub struct MigrateOptions { pub dry_run: bool, pub pack_existing: bool }`
  - `pub struct MigrateOutcome { pub from_format: u32, pub to_format: u32, pub packed_records: usize, pub bytes_before: u64, pub bytes_after: u64 }`
  - `pub fn migrate_sidecar(git_dir: &Path, options: MigrateOptions) -> Result<MigrateOutcome>` (and `migrate_sidecar_with_hook`)

- [ ] **Step 1: Write failing tests for Format `4 -> 5` migration across every failpoint**
Assert:
- Refuses if `pending/active` or `pending/delegated` exists (must run `git2 recover` first on format 4, or handle cleanly — refuse with actionable message).
- Refuses formats `1`, `2`, `3`, and already-`5` (idempotent no-op or clear already-at-5 report).
- Verifies all Format 4 views, operations, tags, horizon, and CAS before touching disk.
- Failpoint crash at EVERY `MigrateFailpoint`: re-running `git2 sidecar migrate` finishes cleanly to a `git2 verify`-passing Format 5 store with 100% of views/tags/oplog preserved and zero byte loss.
- `--pack` option packs existing loose CAS >= 64 KiB into `.g2p`/`.g2i` + `recipes/` and removes redundant loose copies ONLY AFTER `format` is atomically switched to `5\n` and verified!

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration packed_cas::migrate`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/git2-core/src/migrate.rs` and `spec/tla/SidecarMigrate.tla`**
Migration state machine:
1. Acquire `.git/git2/lock`, verify Format 4 intact + `pending/` empty.
2. Persist durable `pending/migrate` (`Prepared`).
3. Create `packs/` and `recipes/` (mode `0700`), fsync parent.
4. Optionally pack eligible loose `cas/` entries into new `.g2p`/`.g2i` + `recipes/` without deleting loose `cas/` yet.
5. Atomically rename temp `format` (`5\n`) over `format` + fsync `.git/git2/`.
6. Only now remove loose `cas/` entries that are verified present in `recipes/`+`packs/`, then unlink `pending/migrate` + fsync `pending/`.
Model this exact sequence in `SidecarMigrate.tla` proving no crash point leaves an unreadable store or loses a reachable payload.

- [ ] **Step 4: Run tests + TLC check**
Run: `cargo test -p git2-core --test integration packed_cas::migrate`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/migrate.rs crates/git2-core/src/lib.rs crates/git2-core/src/transaction.rs spec/tla/SidecarMigrate.* scripts/verify-tla.sh crates/git2-core/tests/integration/packed_cas.rs
git commit -m "feat(m28): add atomic crash-recoverable sidecar migrate (format 4 -> 5) and TLA+ spec"
```

---

### Task 5: Packed-Aware `gc`, `storage`, `verify`, `sidecar export|import`, and `PackedCasGc.tla`

**Files:**
- Modify: `crates/git2-core/src/gc.rs`, `crates/git2-core/src/verify.rs`, `crates/git2-core/src/sidecar.rs`
- Create: `spec/tla/PackedCasGc.tla`, `spec/tla/PackedCasGc.cfg`
- Modify: `scripts/verify-tla.sh`
- Test: `crates/git2-core/tests/integration/packed_cas.rs`, `crates/git2-core/tests/integration/storage_gc.rs`

**Interfaces:**
- Produces:
  - `StorageReport` adds `packed_cas_bytes`, `recipe_count`, `pack_count`, `dedup_logical_bytes`, `dedup_ratio`
  - `gc::apply` traces `HEAD..=horizon` + `tags/*` + `pending/*` -> live `ContentId`s -> live `recipes/` -> live `chunk_id`s; compacts partially-dead packs into new verified packs BEFORE deleting dead old packs, recipes, and loose CAS
  - `verify::verify_store` checks every `.g2i` trailer, `.g2p` trailer, every chunk CRC32/SHA-256, and every `recipe` sum & reachability
  - `sidecar::export` / `import` supports Format 5 (`packs/`, `recipes/`, `format = 5\n`)

- [ ] **Step 1: Write failing tests for packed `gc` (shared chunks across horizon), `storage`, `verify`, and `sidecar export|import`**
Assert:
- Chunks shared between a pruned operation and a retained operation survive `gc` pack compaction.
- Crash mid-pack-compaction (`CollectionFailpoint::AfterNewPackWritten`, `AfterOldPackRemoved`) leaves `verify` green and no reachable data lost.
- `sidecar export` + `import` on a packed Format 5 store round-trips every view and passes `verify`.

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration packed_cas:: && cargo test -p git2-core --test integration storage_gc::`
Expected: FAIL.

- [ ] **Step 3: Update `gc.rs`, `verify.rs`, `sidecar.rs`, and write `spec/tla/PackedCasGc.tla`**

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration packed_cas:: && cargo test -p git2-core --test integration storage_gc::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/gc.rs crates/git2-core/src/verify.rs crates/git2-core/src/sidecar.rs spec/tla/PackedCasGc.* scripts/verify-tla.sh crates/git2-core/tests/integration/
git commit -m "feat(m28): add packed CAS support to gc, storage, verify, sidecar archive, and TLA+"
```

---

### Task 6: Undo-Safe Native `git2 repack` & `git2 maintenance`

**Files:**
- Create: `crates/git2-core/src/repack.rs`
- Modify: `crates/git2-core/src/lib.rs`, `crates/git2-core/src/fuzz_targets.rs`
- Create: `fuzz/fuzz_targets/fuzz_git_pack_writer.rs`
- Modify: `fuzz/Cargo.toml`, `crates/git2-core/tests/integration/codec_fuzz_smoke.rs`
- Test: `crates/git2-core/tests/integration/repack_maintenance.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Produces:
  - `pub struct RepackOptions { pub all: bool, pub prune_loose: bool, pub dry_run: bool, pub window: usize, pub depth: usize }`
  - `pub struct RepackReport { pub pack_id: GitOid, pub objects_packed: usize, pub delta_objects: usize, pub loose_pruned: usize, pub bytes_written: u64 }`
  - `pub fn repack(repo: &LocalRepository, options: &RepackOptions) -> Result<RepackReport>`
  - `pub struct MaintenanceOptions { pub repack_git: bool, pub pack_sidecar: bool, pub verify_sidecar: bool, pub dry_run: bool }`
  - `pub fn run_maintenance(repo: &LocalRepository, options: &MaintenanceOptions) -> Result<MaintenanceReport>`

- [ ] **Step 1: Write failing tests for native `repack` and `maintenance` on SHA-1 & SHA-256 repos**
Assert:
- After 50 commits with loose objects, `git2 repack -a -d` writes a valid `.pack` v2 + `.idx` v2 (verified by `git verify-pack -v` and `git fsck --full --strict`), prunes covered loose objects, leaves `packed-refs` untouched, and **`git2 undo` still succeeds immediately afterward** (unlike `git gc` which packs refs and breaks undo!).
- Works under `PATH=""` (zero `git` subprocesses).
- `git2 maintenance` packs both `.git/objects/` and loose `.git/git2/cas/` into Format 5 packs and passes `git2 verify` + `git fsck --full --strict`.

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration repack_maintenance::`
Expected: FAIL.

- [ ] **Step 3: Implement native Git pack v2 + idx v2 writer in `crates/git2-core/src/repack.rs`**
Collect reachable + loose objects (keeping unreachable objects safe when `-a` packs everything in `objects/`), sort by `(kind, path_hint, size desc)` for sliding-window OFS_DELTA (depth <= 50, respecting `MAX_DELTA_DEPTH = 64`), write `.pack` v2 with zlib entries + trailing SHA-1/SHA-256 checksum, fsync, write `.idx` v2 (256-entry fanout, sorted OIDs, CRC32s, 32/64-bit offsets, pack checksum + idx checksum), fsync, sync `objects/pack/`, verify pack readability, and only then unlink covered loose objects. Never modify `packed-refs` or loose refs.

- [ ] **Step 4: Run tests and fuzz smoke**
Run: `cargo test -p git2-core --test integration repack_maintenance:: && cargo test -p git2-core --test integration codec_fuzz_smoke::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/repack.rs crates/git2-core/src/lib.rs crates/git2-core/src/fuzz_targets.rs fuzz/ crates/git2-core/tests/integration/
git commit -m "feat(m28): implement native undo-safe git2 repack and maintenance"
```

---

### Task 7: CLI Wiring (`sidecar migrate`, `repack`, `maintenance`, `storage`), Benchmarks & Docs

**Files:**
- Modify: `crates/git2-cli/src/cli.rs`, `crates/git2-cli/src/commands/recovery.rs`, `crates/git2-cli/src/commands/local.rs`, `crates/git2-cli/src/json_out.rs`
- Modify: `scripts/benchmark.sh` (add multi-version large-file Format 5 compression benchmark)
- Test: `crates/git2-cli/tests/integration/packed_cas_cli.rs`, `crates/git2-cli/tests/integration/main.rs`
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/recovery-format.md`, `docs/decisions.md` (add D049), `docs/roadmap.md`, `docs/runbook.md`, `CHANGELOG.md`

- [ ] **Step 1: Write failing CLI integration tests for `sidecar migrate`, `repack`, `maintenance`, `storage --json`, and `PATH=""`**

- [ ] **Step 2: Run CLI tests to verify failure**
Run: `cargo test -p git2-cli --test integration packed_cas_cli::`
Expected: FAIL.

- [ ] **Step 3: Wire CLI subcommands, `--json` envelopes (`schema_version: 1`), benchmark case, and documentation**

- [ ] **Step 4: Run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.`

- [ ] **Step 5: Commit**
```bash
git add crates/git2-cli/ scripts/benchmark.sh docs/ README.md CHANGELOG.md
git commit -m "feat(m28): wire sidecar migrate, repack, maintenance CLI, docs, and ADR D049"
```
