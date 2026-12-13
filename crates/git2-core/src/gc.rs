//! Read-only footprint reporting and reachability-based collection of the
//! private format 4 sidecar.
//!
//! Collection is explicit and verifiable: every record in `cas/`, `views/`, and
//! `operations/` is decoded and verified before any byte is removed. A new
//! `horizon` pointer is published durably before deletion, and every reader that
//! walks the operation chain stops at that pointer instead of following a
//! parent that collection may have removed. Deletions run in the order
//! operations (oldest first), views, then content, so a kept record never
//! points at a removed one.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::object::GitOid;
use crate::recovery::pack::{
    ChunkRecipe, DEFAULT_PACK_THRESHOLD_BYTES, MAX_RECIPE_BYTES, PackWriter, VerifiedPack,
    index_file_name, pack_file_name, pack_loose_cas_entries, parse_pack_filename,
    read_raw_encoded_chunk, verify_pack_pair,
};
use crate::recovery::{ContentId, MAX_CAS_BYTES, Operation, RecoveryStore, View};
use crate::transaction::{self, PseudoState};
use crate::{Error, PendingDetails, Result};

const CAS: &str = "cas";
const VIEWS: &str = "views";
const OPERATIONS: &str = "operations";
const PSEUDO: &str = "pseudo";
const RECIPES: &str = "recipes";
const PACKS: &str = "packs";
const TEMP_PREFIX: &str = "tmp_git2_";
const SECONDS_PER_DAY: u64 = 86_400;

/// Horizon options for one collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// Keep only the newest `N` operations in addition to all retained views.
    pub keep_last: Option<usize>,
    /// Keep operations whose timestamp is within this many days of now, and
    /// always keep the selected `HEAD` operation.
    pub keep_days: Option<u64>,
}

/// A footprint breakdown of the private sidecar.
///
/// `retained_objects_bytes` is the on-disk size of the compressed content
/// records named by retained Git object maps; it is a subset of `cas_bytes`.
/// Directory entries themselves are not counted, only regular files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageReport {
    /// Number of regular files under `cas/`.
    pub cas_count: u64,
    /// On-disk bytes of regular files under `cas/`.
    pub cas_bytes: u64,
    /// Number of regular files under `views/`.
    pub views_count: u64,
    /// On-disk bytes of regular files under `views/`.
    pub views_bytes: u64,
    /// Number of regular files under `operations/`.
    pub operations_count: u64,
    /// On-disk bytes of regular files under `operations/`.
    pub operations_bytes: u64,
    /// Distinct retained Git object IDs in reachable views.
    pub retained_objects_count: u64,
    /// On-disk bytes of CAS records holding retained Git objects.
    pub retained_objects_bytes: u64,
    /// Number of regular files under `pending/`.
    pub pending_count: u64,
    /// On-disk bytes of regular files under `pending/`.
    pub pending_bytes: u64,
    /// Number of named checkpoint tags under `tags/`.
    pub tags_count: u64,
    /// On-disk bytes of named checkpoint tags under `tags/`.
    pub tags_bytes: u64,
    /// Number of pseudo-state snapshots under `pseudo/`.
    pub pseudo_count: u64,
    /// On-disk bytes of pseudo-state snapshots under `pseudo/`.
    pub pseudo_bytes: u64,
    /// On-disk bytes of Format 5 packed CAS storage (`packs/*.g2p`, `packs/*.g2i`, `recipes/`).
    pub packed_cas_bytes: u64,
    /// Number of Format 5 `.g2p`+`.g2i` packfile pairs under `packs/`.
    pub pack_count: u64,
    /// Number of Format 5 chunk recipes under `recipes/`.
    pub recipe_count: u64,
    /// Total uncompressed logical payload bytes represented by `recipes/`.
    pub dedup_logical_bytes: u64,
    /// Number of top-level control files such as `format`, `policy`, and `HEAD`.
    pub top_count: u64,
    /// On-disk bytes of top-level control files.
    pub top_bytes: u64,
    /// Total number of regular files in the sidecar.
    pub total_count: u64,
    /// Total on-disk bytes of regular files in the sidecar.
    pub total_bytes: u64,
    /// Bytes that a collection would keep.
    pub reachable_bytes: u64,
    /// Bytes that a collection could remove.
    pub unreachable_bytes: u64,
}

/// One record a collection would remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deletion {
    /// Namespace holding the record: `operations`, `views`, or `cas`.
    pub namespace: &'static str,
    /// Two-character fanout directory, empty for namespace-root debris.
    pub fanout: String,
    /// File name inside the fanout directory.
    pub name: String,
    /// On-disk bytes reclaimed by the deletion.
    pub bytes: u64,
    /// Content identifier for a real record, or `None` for temporary debris.
    pub id: Option<ContentId>,
}

/// The verified deletion plan for one collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Horizon that will be published before deletion.
    pub horizon: Option<ContentId>,
    /// Records to delete, in crash-safe execution order.
    pub deletions: Vec<Deletion>,
    /// Footprint the plan was computed from.
    pub before: StorageReport,
}

impl Plan {
    /// Number of records the plan would remove.
    #[must_use]
    pub fn removed_count(&self) -> usize {
        self.deletions.len()
    }

    /// On-disk bytes the plan would reclaim.
    #[must_use]
    pub fn removed_bytes(&self) -> u64 {
        self.deletions
            .iter()
            .fold(0_u64, |total, item| total.saturating_add(item.bytes))
    }

    /// Number of planned removals in one namespace.
    #[must_use]
    pub fn removed_in(&self, namespace: &str) -> usize {
        self.deletions
            .iter()
            .filter(|item| item.namespace == namespace)
            .count()
    }
}

/// Count planned deletions belonging to one namespace.
#[must_use]
pub fn count_namespace(deletions: &[Deletion], namespace: &str) -> usize {
    deletions
        .iter()
        .filter(|item| item.namespace == namespace)
        .count()
}

/// Deterministic interruption points for collection.
///
/// Hooks return an error to simulate a crash; re-running collection after any
/// interruption completes the same job because reachability is recomputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionFailpoint {
    /// The horizon record has been published and synced.
    AfterHorizon,
    /// A compacted packfile containing surviving chunks has been published.
    AfterNewPackWritten,
    /// About to remove the indexed planned record.
    BeforeDelete(usize),
    /// The indexed record has been removed and its directory synced.
    AfterDelete(usize),
    /// Superseded/dead `.g2i` and `.g2p` packfiles have been removed.
    AfterOldPackRemoved,
    /// Every planned record has been removed and synced.
    AfterComplete,
}

/// Result of a completed collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Horizon left in the store after collection.
    pub horizon: Option<ContentId>,
    /// Records actually removed, in execution order.
    pub deletions: Vec<Deletion>,
    /// Footprint before collection.
    pub before: StorageReport,
    /// Footprint after collection, recomputed from disk.
    pub after: StorageReport,
}

#[derive(Debug, Clone)]
struct Entry {
    namespace: &'static str,
    fanout: String,
    name: String,
    bytes: u64,
    id: Option<ContentId>,
}

#[derive(Debug)]
struct PackMeta {
    g2p_bytes: u64,
    g2i_bytes: u64,
    verified: VerifiedPack,
}

#[derive(Debug)]
struct Scan {
    entries: Vec<Entry>,
    top: Vec<(String, u64)>,
    pending: Vec<(String, u64)>,
    tags: Vec<(String, u64, ContentId)>,
    operations: BTreeMap<ContentId, Operation>,
    views: BTreeMap<ContentId, View>,
    content: BTreeSet<ContentId>,
    recipes: BTreeMap<ContentId, ChunkRecipe>,
    packs: BTreeMap<ContentId, PackMeta>,
}

#[derive(Debug, Default)]
struct Reachable {
    chain: Vec<ContentId>,
    operations: BTreeSet<ContentId>,
    views: BTreeSet<ContentId>,
    content: BTreeSet<ContentId>,
    live_chunks: BTreeSet<ContentId>,
    pack_status: BTreeMap<ContentId, git2_kernel::gc_graph::PackLiveness>,
    chunks_to_compact: BTreeSet<ContentId>,
    retained_oids: BTreeSet<GitOid>,
    retained_content: BTreeSet<ContentId>,
}

/// Report the sidecar footprint without modifying it.
///
/// This function acquires the store's exclusive advisory lock itself and holds
/// it for the whole scan, so concurrent `git2` writers cannot change the
/// numbers while they are read. The horizon, when present, is honored as the
/// root of the retained history.
///
/// # Errors
///
/// Returns the existing lock-contention error if another `git2` writer holds
/// the lock, or an error if any sidecar record or pending record is unreadable
/// or corrupt.
pub fn storage(store: &RecoveryStore) -> Result<StorageReport> {
    let _lock = store.try_lock()?;
    storage_unlocked(store)
}

fn storage_unlocked(store: &RecoveryStore) -> Result<StorageReport> {
    let scan = scan(store)?;
    let horizon = store.horizon()?;
    let reachable = reachable_from(store, &scan, horizon)?;
    Ok(compute_report(&scan, &reachable))
}

/// Verify the store and compute a collection plan without modifying anything.
///
/// Unlike [`storage`] and [`apply`], planning is deliberately lock-free: a
/// `--dry-run` preview must not create or touch the `lock` file.
///
/// # Errors
///
/// Returns an error if a pending record exists, if the store contains an
/// unreadable record, or if the requested horizon is not part of current history.
pub fn plan(store: &RecoveryStore, options: Options) -> Result<Plan> {
    let prepared = prepare(store, options)?;
    Ok(Plan {
        horizon: prepared.horizon,
        deletions: prepared.deletions,
        before: prepared.before,
    })
}

/// Collect unreachable sidecar records after applying the horizon policy.
///
/// This function acquires the store's exclusive advisory lock itself and holds
/// it across verification, horizon publication, deletion, and the final
/// footprint check, so a library caller cannot race a concurrent writer.
///
/// # Errors
///
/// Returns the existing lock-contention error if another `git2` writer holds
/// the lock, an error if a pending record exists or verification fails, or an
/// error if a durable write or deletion fails. Verification happens before the
/// first write, so a refusal leaves the sidecar untouched.
pub fn apply(store: &RecoveryStore, options: Options) -> Result<Report> {
    apply_packed_with_hook(store, options, false, |_| Ok(()))
}

/// Collect unreachable sidecar records and optionally pack eligible loose `cas/`
/// records (`>= 64 KiB`) into Format 5 FastCDC+zstd packs.
///
/// # Errors
///
/// Returns the same errors as [`apply`].
pub fn apply_packed(store: &RecoveryStore, options: Options, pack: bool) -> Result<Report> {
    apply_packed_with_hook(store, options, pack, |_| Ok(()))
}

/// Collect sidecar records with deterministic interruption hooks.
///
/// The exclusive advisory lock is held for the entire operation, and is
/// released when this function returns even if a hook injects a failure.
///
/// # Errors
///
/// Returns the existing lock-contention error if another `git2` writer holds
/// the lock, an error if a pending record exists or verification fails, a hook
/// error, or a durable write or deletion failure.
pub fn apply_with_hook(
    store: &RecoveryStore,
    options: Options,
    hook: impl FnMut(CollectionFailpoint) -> Result<()>,
) -> Result<Report> {
    apply_packed_with_hook(store, options, false, hook)
}

/// Collect sidecar records with optional Format 5 loose-CAS packing and failpoint hooks.
///
/// # Errors
///
/// Returns an error on lock contention, pending state, verification failure, hook failure,
/// or durable I/O failure.
#[allow(clippy::too_many_lines)]
pub fn apply_packed_with_hook(
    store: &RecoveryStore,
    options: Options,
    pack_loose: bool,
    mut hook: impl FnMut(CollectionFailpoint) -> Result<()>,
) -> Result<Report> {
    let _lock = store.try_lock()?;
    let prepared = prepare(store, options)?;
    let mut horizon_published_now = false;
    if prepared.horizon != prepared.existing_horizon {
        let id = prepared.horizon.ok_or_else(|| {
            Error::CorruptRecovery("a collection cannot clear an existing horizon".to_owned())
        })?;
        store.write_horizon(id)?;
        horizon_published_now = true;
    }
    let has_packs = !prepared.packs.is_empty();
    let horizon_set = prepared.horizon.is_some();
    if horizon_published_now {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
            event: "publish_horizon",
            namespace: None,
            horizon_set,
        });
        if has_packs {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                event: "publish_horizon",
                packs_written: 0,
                recipes_deleted: 0,
                packs_removed: 0,
            });
        }
    } else if horizon_set {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
            event: "resume_from_horizon",
            namespace: None,
            horizon_set,
        });
    }
    if let Err(err) = hook(CollectionFailpoint::AfterHorizon) {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
            event: "crash",
            namespace: None,
            horizon_set,
        });
        if has_packs {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                event: "crash",
                packs_written: 0,
                recipes_deleted: 0,
                packs_removed: 0,
            });
        }
        return Err(err);
    }
    crate::trace::emit(|| crate::trace::TraceEvent::Gc {
        event: "after_horizon",
        phase: "HorizonPublished",
        horizon_set,
        target_namespace: prepared.horizon.map(|_| "current"),
    });

    compact_live_packs(
        store,
        &prepared.packs,
        &prepared.pack_status,
        &prepared.chunks_to_compact,
        &mut hook,
    )?;

    for (index, deletion) in prepared.deletions.iter().enumerate() {
        if let Err(err) = hook(CollectionFailpoint::BeforeDelete(index)) {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
                event: "crash",
                namespace: Some(deletion.namespace),
                horizon_set,
            });
            if has_packs {
                crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                    event: "crash",
                    packs_written: 0,
                    recipes_deleted: 0,
                    packs_removed: 0,
                });
            }
            return Err(err);
        }
        crate::trace::emit(|| crate::trace::TraceEvent::Gc {
            event: "before_delete",
            phase: "Deleting",
            horizon_set,
            target_namespace: prepared.horizon.map(|_| "current"),
        });
        remove(deletion, store)?;
        let ns = deletion.namespace;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
            event: "delete_record",
            namespace: Some(ns),
            horizon_set,
        });
        if ns == RECIPES {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                event: "delete_recipe",
                packs_written: 0,
                recipes_deleted: 1,
                packs_removed: 0,
            });
        }
        if let Err(err) = hook(CollectionFailpoint::AfterDelete(index)) {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
                event: "crash",
                namespace: Some(ns),
                horizon_set,
            });
            if has_packs {
                crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                    event: "crash",
                    packs_written: 0,
                    recipes_deleted: 0,
                    packs_removed: 0,
                });
            }
            return Err(err);
        }
    }

    remove_superseded_packs(store, &prepared.packs, &prepared.pack_status)?;
    if let Err(err) = hook(CollectionFailpoint::AfterOldPackRemoved) {
        if has_packs {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                event: "crash",
                packs_written: 0,
                recipes_deleted: 0,
                packs_removed: 0,
            });
        }
        return Err(err);
    }

    if pack_loose {
        pack_loose_cas_entries(&store.root_dir(), DEFAULT_PACK_THRESHOLD_BYTES, true)?;
    }

    hook(CollectionFailpoint::AfterComplete)?;
    crate::trace::emit(|| crate::trace::TraceEvent::Gc {
        event: "after_complete",
        phase: "Idle",
        horizon_set,
        target_namespace: prepared.horizon.map(|_| "current"),
    });
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::GcHorizonStep {
        event: "finish",
        namespace: None,
        horizon_set,
    });
    if has_packs {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
            event: "finish",
            packs_written: 0,
            recipes_deleted: 0,
            packs_removed: 0,
        });
    }
    Ok(Report {
        horizon: prepared.horizon,
        deletions: prepared.deletions,
        before: prepared.before,
        after: storage_unlocked(store)?,
    })
}

fn compact_live_packs(
    store: &RecoveryStore,
    packs: &BTreeMap<ContentId, PackMeta>,
    pack_status: &BTreeMap<ContentId, git2_kernel::gc_graph::PackLiveness>,
    chunks_to_compact: &BTreeSet<ContentId>,
    hook: &mut impl FnMut(CollectionFailpoint) -> Result<()>,
) -> Result<()> {
    if packs.is_empty() || chunks_to_compact.is_empty() {
        return Ok(());
    }
    let packs_dir = store.namespace_dir(PACKS)?;
    let mut writer = PackWriter::start(&packs_dir)?;
    for (&pack_id, meta) in packs {
        if pack_status.get(&pack_id) != Some(&git2_kernel::gc_graph::PackLiveness::PartiallyLive) {
            continue;
        }
        for entry in &meta.verified.entries {
            if !chunks_to_compact.contains(&entry.chunk_id) || writer.contains(entry.chunk_id) {
                continue;
            }
            let raw_payload = read_raw_encoded_chunk(&packs_dir, pack_id, entry)?;
            writer.add_raw_encoded_chunk(
                entry.chunk_id,
                entry.raw_len,
                entry.codec,
                &raw_payload,
            )?;
        }
    }
    if writer.is_empty() {
        let _ = writer.finish(&packs_dir)?;
    } else {
        let _ = writer.finish(&packs_dir)?;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
            event: "write_compacted_pack",
            packs_written: 1,
            recipes_deleted: 0,
            packs_removed: 0,
        });
        if let Err(err) = hook(CollectionFailpoint::AfterNewPackWritten) {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
                event: "crash",
                packs_written: 0,
                recipes_deleted: 0,
                packs_removed: 0,
            });
            return Err(err);
        }
    }
    Ok(())
}

fn remove_superseded_packs(
    store: &RecoveryStore,
    packs: &BTreeMap<ContentId, PackMeta>,
    pack_status: &BTreeMap<ContentId, git2_kernel::gc_graph::PackLiveness>,
) -> Result<()> {
    if packs.is_empty() {
        return Ok(());
    }
    let packs_dir = store.namespace_dir(PACKS)?;
    let mut removed_count = 0_usize;
    for &pack_id in packs.keys() {
        if pack_status.get(&pack_id) != Some(&git2_kernel::gc_graph::PackLiveness::WhollyLive) {
            // Remove index before packfile so readers never resolve into a half-deleted pack.
            packs_dir.remove_if_exists(&index_file_name(pack_id))?;
            packs_dir.remove_if_exists(&pack_file_name(pack_id))?;
            removed_count += 1;
        }
    }
    if removed_count > 0 {
        packs_dir.sync()?;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::PackedCasGcStep {
            event: "remove_old_pack",
            packs_written: 0,
            recipes_deleted: 0,
            packs_removed: removed_count,
        });
    }
    Ok(())
}

struct Prepared {
    existing_horizon: Option<ContentId>,
    horizon: Option<ContentId>,
    deletions: Vec<Deletion>,
    before: StorageReport,
    packs: BTreeMap<ContentId, PackMeta>,
    pack_status: BTreeMap<ContentId, git2_kernel::gc_graph::PackLiveness>,
    chunks_to_compact: BTreeSet<ContentId>,
}

fn prepare(store: &RecoveryStore, options: Options) -> Result<Prepared> {
    if !store.pending_is_empty()? {
        return Err(Error::PendingTransaction(Box::new(PendingDetails {
            message:
                "a pending transaction exists; reconcile it with `git2 recover` before running `git2 gc`"
                    .to_owned(),
            tx_id: None,
            phase: None,
            before_view: None,
            conflict_state: false,
        })));
    }
    let scan = scan(store)?;
    let existing_horizon = store.horizon()?;
    let current = reachable_from(store, &scan, existing_horizon)?;
    let horizon = select_horizon(options, &current.chain, &scan, existing_horizon)?;
    let reachable = reachable_from(store, &scan, horizon)?;
    let before = compute_report(&scan, &reachable);
    let deletions = build_deletions(&scan, &reachable, horizon, &reachable.chain);
    Ok(Prepared {
        existing_horizon,
        horizon,
        deletions,
        before,
        packs: scan.packs,
        pack_status: reachable.pack_status,
        chunks_to_compact: reachable.chunks_to_compact,
    })
}

#[allow(clippy::too_many_lines)]
fn scan(store: &RecoveryStore) -> Result<Scan> {
    let mut entries = Vec::new();
    let mut operations = BTreeMap::new();
    let mut views = BTreeMap::new();
    let mut content = BTreeSet::new();
    let mut recipes = BTreeMap::new();
    let mut packs = BTreeMap::new();
    let mut namespaces = vec![OPERATIONS, VIEWS, CAS];
    if store.root_dir().exists(PSEUDO)? {
        namespaces.push(PSEUDO);
    }
    if store.root_dir().exists(RECIPES)? {
        namespaces.push(RECIPES);
    }
    for namespace in namespaces {
        let directory = store.namespace_dir(namespace)?;
        for (name, kind) in directory.entries()? {
            if kind.is_dir() {
                scan_fanout(namespace, &directory, &name, &mut entries)?;
            } else {
                entries.push(Entry {
                    namespace,
                    fanout: String::new(),
                    name: name.clone(),
                    bytes: directory.file_size(&name)?,
                    id: None,
                });
            }
        }
    }

    if store.root_dir().exists(PACKS)? {
        let packs_dir = store.namespace_dir(PACKS)?;
        let mut pack_ids = BTreeSet::new();
        let mut index_ids = BTreeSet::new();
        for (name, kind) in packs_dir.entries()? {
            if !kind.is_file() {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected non-file entry {name:?} in packs/"
                )));
            }
            if name.starts_with(TEMP_PREFIX) {
                entries.push(Entry {
                    namespace: PACKS,
                    fanout: String::new(),
                    name: name.clone(),
                    bytes: packs_dir.file_size(&name)?,
                    id: None,
                });
                continue;
            }
            if let Some(id) = parse_pack_filename(&name, ".g2p") {
                pack_ids.insert(id);
            } else if let Some(id) = parse_pack_filename(&name, ".g2i") {
                index_ids.insert(id);
            } else {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected file {name:?} in packs/"
                )));
            }
        }
        if pack_ids != index_ids {
            return Err(Error::CorruptRecovery(
                "unpaired .g2p / .g2i file in packs/".to_owned(),
            ));
        }
        for pack_id in pack_ids {
            let verified = verify_pack_pair(&packs_dir, pack_id)?;
            let pack_bytes = packs_dir.file_size(&pack_file_name(pack_id))?;
            let index_bytes = packs_dir.file_size(&index_file_name(pack_id))?;
            packs.insert(
                pack_id,
                PackMeta {
                    g2p_bytes: pack_bytes,
                    g2i_bytes: index_bytes,
                    verified,
                },
            );
        }
    }

    for entry in &entries {
        let Some(id) = entry.id else { continue };
        match entry.namespace {
            OPERATIONS => {
                operations.insert(
                    id,
                    store
                        .read_operation(id)
                        .map_err(|error| verify_error("operation", id, &error))?,
                );
            }
            VIEWS => {
                views.insert(
                    id,
                    store
                        .read_view(id)
                        .map_err(|error| verify_error("view", id, &error))?,
                );
            }
            CAS => {
                // Verify incrementally: large CAS records must not have to fit in
                // memory just to be checked before collection.
                store
                    .verify_content_bounded(id, MAX_CAS_BYTES)
                    .map_err(|error| verify_error("content", id, &error))?;
                content.insert(id);
            }
            RECIPES => {
                let recipes_dir = store.namespace_dir(RECIPES)?;
                let fanout_dir = recipes_dir.open_child(&entry.fanout, true)?;
                let raw = fanout_dir.read(&entry.name, MAX_RECIPE_BYTES)?;
                let recipe = ChunkRecipe::decode(&raw)
                    .map_err(|error| verify_error("packed recipe", id, &error))?;
                store
                    .open_packed_reader(id, MAX_CAS_BYTES)
                    .and_then(|reader| reader.copy_to(io::sink()))
                    .map_err(|error| verify_error("packed content", id, &error))?;
                recipes.insert(id, recipe);
                content.insert(id);
            }
            PSEUDO => {
                let bytes = store
                    .read_pseudo_snapshot(id)
                    .map_err(|error| verify_error("pseudo-state snapshot", id, &error))?
                    .ok_or_else(|| {
                        Error::CorruptRecovery(format!(
                            "pseudo-state snapshot {id} disappeared during scan"
                        ))
                    })?;
                PseudoState::decode(&bytes)
                    .map_err(|error| verify_error("pseudo-state snapshot", id, &error))?;
            }
            _ => {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected namespace {:?} during verification",
                    entry.namespace
                )));
            }
        }
    }
    let top = scan_files(&store.root_dir())?;
    let pending = scan_files(&store.pending_dir()?)?;
    let tags = scan_tags(store)?;
    Ok(Scan {
        entries,
        top,
        pending,
        tags,
        operations,
        views,
        content,
        recipes,
        packs,
    })
}

fn scan_tags(store: &RecoveryStore) -> Result<Vec<(String, u64, ContentId)>> {
    let Some(dir) = store.tags_dir_optional()? else {
        return Ok(Vec::new());
    };
    let parsed = store.list_tags()?;
    let mut out = Vec::with_capacity(parsed.len());
    for (name, view_id) in parsed {
        let bytes = dir.file_size(&name)?;
        out.push((name, bytes, view_id));
    }
    Ok(out)
}

fn scan_fanout(
    namespace: &'static str,
    parent: &crate::recovery::disk::Directory,
    fanout: &str,
    entries: &mut Vec<Entry>,
) -> Result<()> {
    if fanout.len() != 2 || !fanout.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::CorruptRecovery(format!(
            "unexpected directory {fanout:?} under {namespace}/"
        )));
    }
    let directory = parent.open_child(fanout, true)?;
    for (name, kind) in directory.entries()? {
        if !kind.is_file() {
            return Err(Error::CorruptRecovery(format!(
                "unexpected entry {name:?} under {namespace}/{fanout}/"
            )));
        }
        let id = if name.starts_with(TEMP_PREFIX) {
            None
        } else {
            Some(parse_id(fanout, &name)?)
        };
        let bytes = directory.file_size(&name)?;
        entries.push(Entry {
            namespace,
            fanout: fanout.to_owned(),
            name,
            bytes,
            id,
        });
    }
    Ok(())
}

fn scan_files(directory: &crate::recovery::disk::Directory) -> Result<Vec<(String, u64)>> {
    let mut files = Vec::new();
    for (name, kind) in directory.entries()? {
        if matches!(name.as_str(), "watch.pid" | "watch.sock" | "watch.lock") {
            continue;
        }
        if kind.is_file() {
            files.push((name.clone(), directory.file_size(&name)?));
        }
    }
    Ok(files)
}

fn parse_id(fanout: &str, name: &str) -> Result<ContentId> {
    if fanout.len() != 2 || name.len() != 62 {
        return Err(Error::CorruptRecovery(format!(
            "unexpected record name {fanout}/{name}"
        )));
    }
    let mut hex = String::with_capacity(64);
    hex.push_str(fanout);
    hex.push_str(name);
    ContentId::from_hex(hex.as_bytes())
}

fn verify_error(noun: &str, id: ContentId, error: &Error) -> Error {
    Error::CorruptRecovery(format!("cannot verify {noun} {id}: {error}"))
}

#[allow(clippy::too_many_lines)]
fn reachable_from(
    store: &RecoveryStore,
    scan: &Scan,
    horizon: Option<ContentId>,
) -> Result<Reachable> {
    // Map scanned ContentIds to dense indices for the Verus-verified `git2_kernel::gc_graph`.
    let op_ids: Vec<ContentId> = scan.operations.keys().copied().collect();
    let op_index: BTreeMap<ContentId, usize> = op_ids
        .iter()
        .enumerate()
        .map(|(idx, &id)| (id, idx))
        .collect();

    let view_ids: Vec<ContentId> = scan.views.keys().copied().collect();
    let view_index: BTreeMap<ContentId, usize> = view_ids
        .iter()
        .enumerate()
        .map(|(idx, &id)| (id, idx))
        .collect();

    let content_ids: Vec<ContentId> = scan.content.iter().copied().collect();
    let content_index: BTreeMap<ContentId, usize> = content_ids
        .iter()
        .enumerate()
        .map(|(idx, &id)| (id, idx))
        .collect();

    let mut chunk_set = BTreeSet::new();
    for recipe in scan.recipes.values() {
        for &(chunk_id, _) in &recipe.chunks {
            chunk_set.insert(chunk_id);
        }
    }
    for meta in scan.packs.values() {
        for entry in &meta.verified.entries {
            chunk_set.insert(entry.chunk_id);
        }
    }
    let chunk_ids: Vec<ContentId> = chunk_set.into_iter().collect();
    let chunk_index: BTreeMap<ContentId, usize> = chunk_ids
        .iter()
        .enumerate()
        .map(|(idx, &id)| (id, idx))
        .collect();

    let mut chain = Vec::new();
    let mut head_chain = Vec::new();
    let mut cursor = Some(store.head()?);
    let mut horizon_seen = false;
    while let Some(id) = cursor {
        let &o_idx = op_index.get(&id).ok_or_else(|| {
            Error::CorruptRecovery(format!("operation {id} on the current chain is missing"))
        })?;
        let operation = &scan.operations[&id];
        chain.push(id);
        head_chain.push(o_idx);
        if horizon == Some(id) {
            horizon_seen = true;
            break;
        }
        cursor = operation.parent;
    }
    if let Some(id) = horizon
        && !horizon_seen
    {
        return Err(Error::CorruptRecovery(format!(
            "horizon {id} is not on the current operation chain"
        )));
    }

    let mut op_views = Vec::with_capacity(op_ids.len());
    for &id in &op_ids {
        let op = &scan.operations[&id];
        let before = view_index.get(&op.before).copied();
        let after = view_index.get(&op.after).copied();
        if head_chain.contains(&op_index[&id]) {
            let b = before.ok_or_else(|| {
                Error::CorruptRecovery(format!("reachable view {} is missing", op.before))
            })?;
            let a = after.ok_or_else(|| {
                Error::CorruptRecovery(format!("reachable view {} is missing", op.after))
            })?;
            op_views.push((b, a));
        } else {
            // Unreachable orphan ops with missing views cannot become live; keep indices in bounds.
            op_views.push((before.unwrap_or(0), after.unwrap_or(0)));
        }
    }

    let mut pending_views = Vec::new();
    for id in transaction::pending_view_ids(store)? {
        let &v_idx = view_index.get(&id).ok_or_else(|| {
            Error::CorruptRecovery(format!(
                "view {id} referenced by a pending record is missing"
            ))
        })?;
        pending_views.push(v_idx);
    }

    let mut tag_views = Vec::new();
    for (tag_name, _, id) in &scan.tags {
        let &v_idx = view_index.get(id).ok_or_else(|| {
            Error::CorruptRecovery(format!(
                "view {id} referenced by checkpoint tag {tag_name:?} is missing"
            ))
        })?;
        tag_views.push(v_idx);
    }

    let mut pending_content = Vec::new();
    for id in transaction::pending_content_ids(store)? {
        let &c_idx = content_index.get(&id).ok_or_else(|| {
            Error::CorruptRecovery(format!(
                "content {id} referenced by a pending plan is missing"
            ))
        })?;
        pending_content.push(c_idx);
    }

    // Track whether a view is reachable before requiring all its content IDs to exist,
    // matching the exact previous semantics for unreachable orphan views.
    let mut seed_live_views = vec![false; view_ids.len()];
    for &o_idx in &head_chain {
        let (b, a) = op_views[o_idx];
        seed_live_views[b] = true;
        seed_live_views[a] = true;
    }
    for &v_idx in &pending_views {
        seed_live_views[v_idx] = true;
    }
    for &v_idx in &tag_views {
        seed_live_views[v_idx] = true;
    }

    let mut view_content = Vec::with_capacity(view_ids.len());
    for (v_idx, &id) in view_ids.iter().enumerate() {
        let view = &scan.views[&id];
        let mut refs = Vec::new();
        let mut raw_ids = Vec::new();
        if let Some(index) = view.index {
            raw_ids.push(index);
        }
        raw_ids.extend(view.files.iter().map(|file| file.content));
        raw_ids.extend(view.conflict_pseudo.iter().map(|(_, content)| *content));
        raw_ids.extend(view.retained_objects.iter().map(|object| object.content));
        for cid in raw_ids {
            if let Some(&c_idx) = content_index.get(&cid) {
                refs.push(c_idx);
            } else if seed_live_views[v_idx] {
                return Err(Error::CorruptRecovery(format!(
                    "content {cid} referenced by a reachable view is missing"
                )));
            }
        }
        view_content.push(refs);
    }

    let mut recipe_chunks = Vec::with_capacity(content_ids.len());
    for &id in &content_ids {
        if let Some(recipe) = scan.recipes.get(&id) {
            recipe_chunks.push(
                recipe
                    .chunks
                    .iter()
                    .map(|(chunk_id, _)| chunk_index[chunk_id])
                    .collect(),
            );
        } else {
            recipe_chunks.push(Vec::new());
        }
    }

    let pack_ids: Vec<ContentId> = scan.packs.keys().copied().collect();
    let mut pack_chunks = Vec::with_capacity(pack_ids.len());
    for &pid in &pack_ids {
        pack_chunks.push(
            scan.packs[&pid]
                .verified
                .entries
                .iter()
                .map(|entry| chunk_index[&entry.chunk_id])
                .collect(),
        );
    }

    let input = git2_kernel::gc_graph::GcGraphInput {
        num_ops: op_ids.len(),
        num_views: view_ids.len(),
        num_content: content_ids.len(),
        num_chunks: chunk_ids.len(),
        head_chain,
        op_views,
        pending_views,
        tag_views,
        pending_content,
        view_content,
        recipe_chunks,
        pack_chunks,
    };
    let plan = git2_kernel::gc_graph::compute_gc_plan(&input)?;

    let mut reachable = Reachable {
        chain,
        ..Reachable::default()
    };
    for (idx, &live) in plan.live_ops.iter().enumerate() {
        if live {
            reachable.operations.insert(op_ids[idx]);
        }
    }
    for (idx, &live) in plan.live_views.iter().enumerate() {
        if live {
            let vid = view_ids[idx];
            reachable.views.insert(vid);
            for object in &scan.views[&vid].retained_objects {
                reachable.retained_oids.insert(object.oid);
                reachable.retained_content.insert(object.content);
            }
        }
    }
    for (idx, &live) in plan.live_content.iter().enumerate() {
        if live {
            reachable.content.insert(content_ids[idx]);
        }
    }
    for (idx, &live) in plan.live_chunks.iter().enumerate() {
        if live {
            reachable.live_chunks.insert(chunk_ids[idx]);
        }
    }
    for (idx, &status) in plan.pack_status.iter().enumerate() {
        reachable.pack_status.insert(pack_ids[idx], status);
    }
    for &ch_idx in &plan.chunks_to_compact {
        reachable.chunks_to_compact.insert(chunk_ids[ch_idx]);
    }
    Ok(reachable)
}

fn select_horizon(
    options: Options,
    chain: &[ContentId],
    scan: &Scan,
    existing: Option<ContentId>,
) -> Result<Option<ContentId>> {
    let mut timestamps = Vec::with_capacity(chain.len());
    for id in chain {
        let operation = scan.operations.get(id).ok_or_else(|| {
            Error::CorruptRecovery(format!("operation {id} on the current chain is missing"))
        })?;
        timestamps.push(operation.timestamp_seconds);
    }
    let threshold = options.keep_days.map(|days| {
        let window = days.saturating_mul(SECONDS_PER_DAY);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        i64::try_from(now.saturating_sub(window)).unwrap_or(i64::MAX)
    });
    let existing_index = match existing {
        Some(id) => Some(chain.iter().position(|c| *c == id).ok_or_else(|| {
            Error::CorruptRecovery(format!(
                "requested horizon {id} is not on the current operation chain"
            ))
        })?),
        None => None,
    };
    let selected_idx = git2_kernel::gc_graph::select_horizon_index(
        chain.len(),
        &timestamps,
        options.keep_last,
        threshold,
        existing_index,
    )?;
    Ok(selected_idx.and_then(|idx| chain.get(idx).copied()))
}

#[allow(clippy::too_many_lines)]
fn compute_report(scan: &Scan, reachable: &Reachable) -> StorageReport {
    let mut report = StorageReport {
        cas_count: 0,
        cas_bytes: 0,
        views_count: 0,
        views_bytes: 0,
        operations_count: 0,
        operations_bytes: 0,
        retained_objects_count: u64::try_from(reachable.retained_oids.len()).unwrap_or(u64::MAX),
        retained_objects_bytes: 0,
        pending_count: 0,
        pending_bytes: 0,
        tags_count: 0,
        tags_bytes: 0,
        pseudo_count: 0,
        pseudo_bytes: 0,
        packed_cas_bytes: 0,
        pack_count: u64::try_from(scan.packs.len()).unwrap_or(u64::MAX),
        recipe_count: 0,
        dedup_logical_bytes: scan
            .recipes
            .values()
            .fold(0_u64, |acc, r| acc.saturating_add(r.total_size)),
        top_count: 0,
        top_bytes: 0,
        total_count: 0,
        total_bytes: 0,
        reachable_bytes: 0,
        unreachable_bytes: 0,
    };
    for entry in &scan.entries {
        let is_reachable = entry.id.is_some_and(|id| match entry.namespace {
            OPERATIONS | PSEUDO => reachable.operations.contains(&id),
            VIEWS => reachable.views.contains(&id),
            CAS | RECIPES => reachable.content.contains(&id),
            _ => false,
        });
        match entry.namespace {
            OPERATIONS => {
                report.operations_count += 1;
                report.operations_bytes += entry.bytes;
            }
            VIEWS => {
                report.views_count += 1;
                report.views_bytes += entry.bytes;
            }
            CAS => {
                report.cas_count += 1;
                report.cas_bytes += entry.bytes;
                if entry
                    .id
                    .is_some_and(|id| reachable.retained_content.contains(&id))
                {
                    report.retained_objects_bytes += entry.bytes;
                }
            }
            RECIPES => {
                report.recipe_count += 1;
                report.packed_cas_bytes += entry.bytes;
                if entry
                    .id
                    .is_some_and(|id| reachable.retained_content.contains(&id))
                {
                    report.retained_objects_bytes += entry.bytes;
                }
            }
            PACKS => {
                report.packed_cas_bytes += entry.bytes;
            }
            PSEUDO => {
                report.pseudo_count += 1;
                report.pseudo_bytes += entry.bytes;
            }
            _ => {}
        }
        if is_reachable {
            report.reachable_bytes += entry.bytes;
        }
    }
    for meta in scan.packs.values() {
        let pack_bytes = meta.g2p_bytes.saturating_add(meta.g2i_bytes);
        report.packed_cas_bytes = report.packed_cas_bytes.saturating_add(pack_bytes);
        let total_chunks = meta.verified.entries.len() as u64;
        if total_chunks > 0 {
            let live_in_pack = meta
                .verified
                .entries
                .iter()
                .filter(|e| reachable.live_chunks.contains(&e.chunk_id))
                .count() as u64;
            if live_in_pack == total_chunks {
                report.reachable_bytes = report.reachable_bytes.saturating_add(pack_bytes);
            } else if live_in_pack > 0 {
                let approx_live = pack_bytes.saturating_mul(live_in_pack) / total_chunks;
                report.reachable_bytes = report.reachable_bytes.saturating_add(approx_live);
            }
        }
    }
    for (_, bytes) in &scan.top {
        report.top_count += 1;
        report.top_bytes += bytes;
        report.reachable_bytes += bytes;
    }
    for (_, bytes) in &scan.pending {
        report.pending_count += 1;
        report.pending_bytes += bytes;
        report.reachable_bytes += bytes;
    }
    for (_, bytes, _) in &scan.tags {
        report.tags_count += 1;
        report.tags_bytes += bytes;
        report.reachable_bytes += bytes;
    }
    let pack_temp_count = scan.entries.iter().filter(|e| e.namespace == PACKS).count() as u64;
    report.total_count = report.cas_count
        + report.views_count
        + report.operations_count
        + report.pending_count
        + report.tags_count
        + report.pseudo_count
        + report.recipe_count
        + report.pack_count * 2
        + pack_temp_count
        + report.top_count;
    report.total_bytes = report.cas_bytes
        + report.views_bytes
        + report.operations_bytes
        + report.pending_bytes
        + report.tags_bytes
        + report.pseudo_bytes
        + report.packed_cas_bytes
        + report.top_bytes;
    report.unreachable_bytes = report.total_bytes.saturating_sub(report.reachable_bytes);
    report
}

fn build_deletions(
    scan: &Scan,
    reachable: &Reachable,
    horizon: Option<ContentId>,
    chain: &[ContentId],
) -> Vec<Deletion> {
    let mut operations = Vec::new();
    if let Some(index) = chain.iter().position(|id| Some(*id) == horizon) {
        for id in chain[index + 1..].iter().rev() {
            if let Some(entry) = find_entry(scan, OPERATIONS, *id) {
                operations.push(to_deletion(entry));
            }
        }
    }
    for entry in &scan.entries {
        if entry.namespace == OPERATIONS
            && entry
                .id
                .is_some_and(|id| !reachable.operations.contains(&id))
            && !operations
                .iter()
                .any(|item: &Deletion| item.name == entry.name && item.fanout == entry.fanout)
        {
            operations.push(to_deletion(entry));
        }
    }
    let mut views: Vec<_> = scan
        .entries
        .iter()
        .filter(|entry| {
            entry.namespace == VIEWS && entry.id.is_some_and(|id| !reachable.views.contains(&id))
        })
        .map(to_deletion)
        .collect();
    let mut content: Vec<_> = scan
        .entries
        .iter()
        .filter(|entry| {
            if entry.namespace != CAS && entry.namespace != RECIPES {
                return false;
            }
            entry.id.is_none_or(|id| !reachable.content.contains(&id))
        })
        .map(to_deletion)
        .collect();
    let mut pack_debris: Vec<_> = scan
        .entries
        .iter()
        .filter(|entry| entry.namespace == PACKS)
        .map(to_deletion)
        .collect();
    let mut pseudo: Vec<_> = scan
        .entries
        .iter()
        .filter(|entry| {
            entry.namespace == PSEUDO
                && entry
                    .id
                    .is_none_or(|id| !reachable.operations.contains(&id))
        })
        .map(to_deletion)
        .collect();
    operations.append(&mut views);
    operations.append(&mut content);
    operations.append(&mut pack_debris);
    operations.append(&mut pseudo);
    operations
}

fn find_entry<'a>(scan: &'a Scan, namespace: &'static str, id: ContentId) -> Option<&'a Entry> {
    scan.entries
        .iter()
        .find(|entry| entry.namespace == namespace && entry.id == Some(id))
}

fn to_deletion(entry: &Entry) -> Deletion {
    Deletion {
        namespace: entry.namespace,
        fanout: entry.fanout.clone(),
        name: entry.name.clone(),
        bytes: entry.bytes,
        id: entry.id,
    }
}

fn remove(deletion: &Deletion, store: &RecoveryStore) -> Result<()> {
    let directory = store.namespace_dir(deletion.namespace)?;
    if deletion.fanout.is_empty() {
        directory.remove_if_exists(&deletion.name)?;
        return Ok(());
    }
    let fanout = directory.open_child(&deletion.fanout, true)?;
    fanout.remove_if_exists(&deletion.name)?;
    if fanout.entries()?.is_empty() {
        directory.remove_empty_child(&deletion.fanout)?;
    }
    Ok(())
}
