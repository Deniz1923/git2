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
use std::time::{SystemTime, UNIX_EPOCH};

use crate::object::GitOid;
use crate::recovery::{ContentId, MAX_CAS_BYTES, Operation, RecoveryStore, View};
use crate::transaction::{self, PseudoState};
use crate::{Error, PendingDetails, Result};

const CAS: &str = "cas";
const VIEWS: &str = "views";
const OPERATIONS: &str = "operations";
const PSEUDO: &str = "pseudo";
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
    /// About to remove the indexed planned record.
    BeforeDelete(usize),
    /// The indexed record has been removed and its directory synced.
    AfterDelete(usize),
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
struct Scan {
    entries: Vec<Entry>,
    top: Vec<(String, u64)>,
    pending: Vec<(String, u64)>,
    tags: Vec<(String, u64, ContentId)>,
    operations: BTreeMap<ContentId, Operation>,
    views: BTreeMap<ContentId, View>,
    content: BTreeSet<ContentId>,
}

#[derive(Debug, Default)]
struct Reachable {
    chain: Vec<ContentId>,
    operations: BTreeSet<ContentId>,
    views: BTreeSet<ContentId>,
    content: BTreeSet<ContentId>,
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
    apply_with_hook(store, options, |_| Ok(()))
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
    mut hook: impl FnMut(CollectionFailpoint) -> Result<()>,
) -> Result<Report> {
    let _lock = store.try_lock()?;
    let prepared = prepare(store, options)?;
    if prepared.horizon != prepared.existing_horizon {
        let id = prepared.horizon.ok_or_else(|| {
            Error::CorruptRecovery("a collection cannot clear an existing horizon".to_owned())
        })?;
        store.write_horizon(id)?;
    }
    hook(CollectionFailpoint::AfterHorizon)?;
    crate::trace::emit(|| crate::trace::TraceEvent::Gc {
        event: "after_horizon",
        phase: "HorizonPublished",
        horizon_set: prepared.horizon.is_some(),
        target_namespace: prepared.horizon.map(|_| "current"),
    });
    for (index, deletion) in prepared.deletions.iter().enumerate() {
        hook(CollectionFailpoint::BeforeDelete(index))?;
        crate::trace::emit(|| crate::trace::TraceEvent::Gc {
            event: "before_delete",
            phase: "Deleting",
            horizon_set: prepared.horizon.is_some(),
            target_namespace: prepared.horizon.map(|_| "current"),
        });
        remove(deletion, store)?;
        hook(CollectionFailpoint::AfterDelete(index))?;
    }
    hook(CollectionFailpoint::AfterComplete)?;
    crate::trace::emit(|| crate::trace::TraceEvent::Gc {
        event: "after_complete",
        phase: "Idle",
        horizon_set: prepared.horizon.is_some(),
        target_namespace: prepared.horizon.map(|_| "current"),
    });
    Ok(Report {
        horizon: prepared.horizon,
        deletions: prepared.deletions,
        before: prepared.before,
        after: storage_unlocked(store)?,
    })
}

struct Prepared {
    existing_horizon: Option<ContentId>,
    horizon: Option<ContentId>,
    deletions: Vec<Deletion>,
    before: StorageReport,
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
    if options.keep_last.is_some() && options.keep_days.is_some() {
        return Err(Error::UnsupportedRepository(
            "`--keep-last` and `--keep-days` cannot be combined".to_owned(),
        ));
    }
    if options.keep_last == Some(0) {
        return Err(Error::UnsupportedRepository(
            "`--keep-last` must be at least 1".to_owned(),
        ));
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
    })
}

fn scan(store: &RecoveryStore) -> Result<Scan> {
    let mut entries = Vec::new();
    let mut operations = BTreeMap::new();
    let mut views = BTreeMap::new();
    let mut content = BTreeSet::new();
    let mut namespaces = vec![OPERATIONS, VIEWS, CAS];
    if store.root_dir().exists(PSEUDO)? {
        namespaces.push(PSEUDO);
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

fn reachable_from(
    store: &RecoveryStore,
    scan: &Scan,
    horizon: Option<ContentId>,
) -> Result<Reachable> {
    let mut reachable = Reachable::default();
    let mut cursor = Some(store.head()?);
    while let Some(id) = cursor {
        let operation = scan.operations.get(&id).ok_or_else(|| {
            Error::CorruptRecovery(format!("operation {id} on the current chain is missing"))
        })?;
        reachable.operations.insert(id);
        reachable.views.insert(operation.before);
        reachable.views.insert(operation.after);
        reachable.chain.push(id);
        if horizon == Some(id) {
            break;
        }
        cursor = operation.parent;
    }
    if let Some(id) = horizon
        && !reachable.operations.contains(&id)
    {
        return Err(Error::CorruptRecovery(format!(
            "horizon {id} is not on the current operation chain"
        )));
    }
    for id in transaction::pending_view_ids(store)? {
        if !scan.views.contains_key(&id) {
            return Err(Error::CorruptRecovery(format!(
                "view {id} referenced by a pending record is missing"
            )));
        }
        reachable.views.insert(id);
    }
    for (tag_name, _, id) in &scan.tags {
        if !scan.views.contains_key(id) {
            return Err(Error::CorruptRecovery(format!(
                "view {id} referenced by checkpoint tag {tag_name:?} is missing"
            )));
        }
        reachable.views.insert(*id);
    }
    for id in transaction::pending_content_ids(store)? {
        if !scan.content.contains(&id) {
            return Err(Error::CorruptRecovery(format!(
                "content {id} referenced by a pending plan is missing"
            )));
        }
        reachable.content.insert(id);
    }
    let views: Vec<ContentId> = reachable.views.iter().copied().collect();
    for id in views {
        let view = scan
            .views
            .get(&id)
            .ok_or_else(|| Error::CorruptRecovery(format!("reachable view {id} is missing")))?;
        collect_view_content(scan, view, &mut reachable)?;
    }
    Ok(reachable)
}

fn collect_view_content(scan: &Scan, view: &View, reachable: &mut Reachable) -> Result<()> {
    let mut ids = Vec::new();
    if let Some(index) = view.index {
        ids.push(index);
    }
    ids.extend(view.files.iter().map(|file| file.content));
    ids.extend(view.retained_objects.iter().map(|object| object.content));
    for id in ids {
        if !scan.content.contains(&id) {
            return Err(Error::CorruptRecovery(format!(
                "content {id} referenced by a reachable view is missing"
            )));
        }
        reachable.content.insert(id);
    }
    for object in &view.retained_objects {
        reachable.retained_oids.insert(object.oid);
        reachable.retained_content.insert(object.content);
    }
    Ok(())
}

fn select_horizon(
    options: Options,
    chain: &[ContentId],
    scan: &Scan,
    existing: Option<ContentId>,
) -> Result<Option<ContentId>> {
    let selected = if let Some(count) = options.keep_last {
        let index = count.min(chain.len()).saturating_sub(1);
        chain.get(index).copied()
    } else if let Some(days) = options.keep_days {
        let window = days.saturating_mul(SECONDS_PER_DAY);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let threshold = i64::try_from(now.saturating_sub(window)).unwrap_or(i64::MAX);
        let mut selected = chain.first().copied();
        for (index, id) in chain.iter().enumerate() {
            let operation = scan.operations.get(id).ok_or_else(|| {
                Error::CorruptRecovery(format!("operation {id} on the current chain is missing"))
            })?;
            if index > 0 && operation.timestamp_seconds < threshold {
                break;
            }
            selected = Some(*id);
        }
        selected
    } else {
        existing
    };
    if let Some(id) = selected
        && !chain.contains(&id)
    {
        return Err(Error::CorruptRecovery(format!(
            "requested horizon {id} is not on the current operation chain"
        )));
    }
    Ok(selected)
}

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
            CAS => reachable.content.contains(&id),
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
    report.total_count = report.cas_count
        + report.views_count
        + report.operations_count
        + report.pending_count
        + report.tags_count
        + report.pseudo_count
        + report.top_count;
    report.total_bytes = report.cas_bytes
        + report.views_bytes
        + report.operations_bytes
        + report.pending_bytes
        + report.tags_bytes
        + report.pseudo_bytes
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
            if entry.namespace != CAS {
                return false;
            }
            entry.id.is_none_or(|id| !reachable.content.contains(&id))
        })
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
