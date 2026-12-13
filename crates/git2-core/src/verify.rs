//! Read-only full integrity audit for `.git/git2/` recovery stores.
//!
//! Unlike `git2 gc`, `verify` never acquires the advisory lock, never creates
//! `.git/git2/lock`, and never modifies or deletes any file. It validates every
//! top-level control file, decodes and digests every operation, view, and CAS
//! payload, audits active pending transactions, verifies retained Git object
//! closures, and detects cycles, dangling references, and off-chain horizons.

use std::collections::{BTreeMap, BTreeSet};

use crate::object::{GitOid, ObjectFormat};
use crate::paths::checked_split;
use crate::recovery::{
    ContentId, FileKind, MAX_CAS_BYTES, MAX_OPERATION_BYTES, MAX_VIEW_BYTES, Operation,
    RecoveryStore, View,
};
use crate::repository::decode_index_in;
use crate::restore::MAX_SYMLINK_TARGET_BYTES;
use crate::retention;
use crate::statcache::{MAX_STAT_CACHE_BYTES, StatCache};
use crate::store::ObjectStore;
use crate::transaction::{
    Action, DelegatedRecord, PendingPhase, PendingRecord, PseudoState, RecoveryRepository,
    decode_plan, escape_path_bytes,
};
use crate::{Error, Result};

const CAS: &str = "cas";
const VIEWS: &str = "views";
const OPERATIONS: &str = "operations";
const TEMP_PREFIX: &str = "tmp_git2_";

/// One integrity error discovered while auditing a recovery store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyIssue {
    /// Logical section of the store where the problem was found.
    pub scope: String,
    /// Human-readable description of the failure.
    pub message: String,
}

/// Summary of `.git/git2/pending/` discovered during verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAudit {
    /// No active or delegated pending record exists.
    Clean,
    /// A native 4-phase pending transaction exists.
    Active {
        tx_id: ContentId,
        phase: PendingPhase,
    },
    /// A delegated Git-subprocess pending transaction exists.
    Delegated { tx_id: ContentId },
    /// A pending record or plan failed validation.
    Corrupt,
}

/// Read-only verification summary for a `.git/git2/` recovery store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    /// Repository object format, when known or inferred from views.
    pub object_format: Option<ObjectFormat>,
    /// Selected recovery `HEAD` operation ID, when valid.
    pub head: Option<ContentId>,
    /// Published collection horizon operation ID, when present and valid.
    pub horizon: Option<ContentId>,
    /// Number of operations along the horizon-bounded `HEAD` chain.
    pub chain_length: usize,
    /// Total decoded and digest-verified operation files on disk.
    pub operations_checked: usize,
    /// Total decoded and digest-verified view files on disk.
    pub views_checked: usize,
    /// Total stream-decompressed and digest-verified CAS files (loose + packed) on disk.
    pub cas_checked: usize,
    /// Total verified Format 5 chunk packfile pairs (`.g2p` + `.g2i`).
    pub packs_checked: usize,
    /// Total verified Format 5 chunk recipes (`recipes/`).
    pub recipes_checked: usize,
    /// Distinct retained Git object IDs verified across reachable views.
    pub retained_objects_checked: usize,
    /// Verified named checkpoint tags under `tags/`.
    pub tags_checked: usize,
    /// Count of valid on-disk records not reachable from `HEAD` or `pending/`.
    pub unreachable_records: usize,
    /// Audit state of `.git/git2/pending/`.
    pub pending: PendingAudit,
    /// Non-fatal notices such as temporary debris or corrupt rebuildable `statcache`.
    pub warnings: Vec<String>,
    /// Integrity errors; an empty list means the store passed verification.
    pub issues: Vec<VerifyIssue>,
}

impl VerifyReport {
    /// Return `true` when zero integrity issues were detected.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Perform a strictly read-only integrity audit of the adopted repository's recovery store.
///
/// # Errors
///
/// Returns an error only if the store root directories themselves cannot be listed;
/// record-level corruption, dangling references, and invalid pointers are reported in
/// [`VerifyReport::issues`] so callers receive a full diagnostic summary.
pub fn verify(repo: &RecoveryRepository) -> Result<VerifyReport> {
    let expected_format = ObjectStore::open(repo.git_dir())
        .map(|objects| objects.object_format())
        .ok();
    verify_store(repo.store(), expected_format)
}

/// Audit a [`RecoveryStore`] directly without acquiring its advisory lock.
///
/// Used both by [`verify`] and by `sidecar::import` on staged archive directories
/// prior to atomic publication.
///
/// # Errors
///
/// Returns an error only if top-level directory listing fails unrecoverably.
pub(crate) fn verify_store(
    store: &RecoveryStore,
    expected_format: Option<ObjectFormat>,
) -> Result<VerifyReport> {
    verify_store_inner(store, expected_format, false)
}

/// Audit a Format 4 or Format 5 store before/during `git2 sidecar migrate`.
pub(crate) fn verify_store_for_migration(
    store: &RecoveryStore,
    expected_format: Option<ObjectFormat>,
) -> Result<VerifyReport> {
    verify_store_inner(store, expected_format, true)
}

fn verify_store_inner(
    store: &RecoveryStore,
    expected_format: Option<ObjectFormat>,
    allow_migrate_marker: bool,
) -> Result<VerifyReport> {
    let mut report = VerifyReport {
        object_format: expected_format,
        head: None,
        horizon: None,
        chain_length: 0,
        operations_checked: 0,
        views_checked: 0,
        cas_checked: 0,
        packs_checked: 0,
        recipes_checked: 0,
        retained_objects_checked: 0,
        tags_checked: 0,
        unreachable_records: 0,
        pending: PendingAudit::Clean,
        warnings: Vec::new(),
        issues: Vec::new(),
    };

    audit_top_level(store, &mut report)?;

    let mut operations = BTreeMap::new();
    let mut views = BTreeMap::new();
    let mut cas = BTreeMap::new();
    let mut inferred_format = expected_format;

    scan_operations(store, &mut operations, &mut report)?;
    scan_views(
        store,
        expected_format,
        &mut inferred_format,
        &mut views,
        &mut report,
    )?;
    scan_cas(store, &mut cas, &mut report)?;
    audit_pseudo(store, &operations, &mut report)?;

    report.object_format = expected_format.or(inferred_format);
    report.operations_checked = operations.len();
    report.views_checked = views.len();
    report.cas_checked = cas.len();

    let (reachable_ops, mut reachable_views, mut reachable_cas) =
        audit_chain(store, &operations, &views, &mut report);

    audit_pending(
        store,
        report.object_format,
        &operations,
        &views,
        &cas,
        &mut reachable_views,
        &mut reachable_cas,
        allow_migrate_marker,
        &mut report,
    )?;

    audit_tags(store, &views, &mut reachable_views, &mut report)?;

    audit_views_and_objects(
        store,
        &views,
        &cas,
        &reachable_views,
        &mut reachable_cas,
        &mut report,
    );

    for (op_id, op) in &operations {
        if reachable_ops.contains(op_id) {
            continue;
        }
        if !views.contains_key(&op.before) {
            push_issue(
                &mut report,
                "operations",
                format!(
                    "operation {op_id} references missing before view {}",
                    op.before
                ),
            );
        }
        if !views.contains_key(&op.after) {
            push_issue(
                &mut report,
                "operations",
                format!(
                    "operation {op_id} references missing after view {}",
                    op.after
                ),
            );
        }
    }

    let unreachable_ops = operations
        .keys()
        .filter(|id| !reachable_ops.contains(*id))
        .count();
    let unreachable_views = views
        .keys()
        .filter(|id| !reachable_views.contains(*id))
        .count();
    let unreachable_cas = cas.keys().filter(|id| !reachable_cas.contains(*id)).count();
    report.unreachable_records = unreachable_ops + unreachable_views + unreachable_cas;

    Ok(report)
}

fn push_issue(report: &mut VerifyReport, scope: &str, message: impl Into<String>) {
    report.issues.push(VerifyIssue {
        scope: scope.to_owned(),
        message: message.into(),
    });
}

fn audit_top_level(store: &RecoveryStore, report: &mut VerifyReport) -> Result<()> {
    let root = store.root_dir();
    let entries = root.entries()?;
    for (name, kind) in entries {
        match name.as_str() {
            "cas" | "views" | "operations" | "packs" | "pending" | "pseudo" | "recipes"
            | "tags" => {
                if !kind.is_dir() {
                    push_issue(
                        report,
                        "top-level",
                        format!("expected {name} to be a directory"),
                    );
                }
            }
            "format" | "policy" | "HEAD" | "horizon" | "lock" | "statcache" | "watch.pid"
            | "watch.lock" => {
                if !kind.is_file() {
                    push_issue(
                        report,
                        "top-level",
                        format!("expected {name} to be a regular file"),
                    );
                } else if name == "statcache" {
                    match root.read("statcache", MAX_STAT_CACHE_BYTES) {
                        Ok(bytes) => {
                            if let Err(err) = StatCache::decode(&bytes) {
                                report.warnings.push(format!(
                                    "statcache is corrupt and will be rebuilt on next capture: {err}"
                                ));
                            }
                        }
                        Err(err) => {
                            report.warnings.push(format!(
                                "statcache could not be read and will be rebuilt on next capture: {err}"
                            ));
                        }
                    }
                }
            }
            "watch.sock" => {
                if kind != rustix::fs::FileType::Socket {
                    push_issue(
                        report,
                        "top-level",
                        "expected watch.sock to be a Unix domain socket".to_owned(),
                    );
                }
            }
            other if other.starts_with(TEMP_PREFIX) => {
                if kind.is_file() {
                    report
                        .warnings
                        .push(format!("temporary file {other} at sidecar root"));
                } else {
                    push_issue(
                        report,
                        "top-level",
                        format!("unexpected non-file entry {other:?} at sidecar root"),
                    );
                }
            }
            other => {
                push_issue(
                    report,
                    "top-level",
                    format!("unexpected entry {other:?} in sidecar root"),
                );
            }
        }
    }
    if let Err(err) = store.policy() {
        push_issue(report, "policy", err.to_string());
    }
    Ok(())
}

fn audit_tags(
    store: &RecoveryStore,
    views: &BTreeMap<ContentId, View>,
    reachable_views: &mut BTreeSet<ContentId>,
    report: &mut VerifyReport,
) -> Result<()> {
    let Some(dir) = store.tags_dir_optional().or_else(|err| {
        push_issue(report, "tags", err.to_string());
        Ok::<_, Error>(None)
    })?
    else {
        return Ok(());
    };
    let entries = match dir.entries() {
        Ok(entries) => entries,
        Err(err) => {
            push_issue(report, "tags", err.to_string());
            return Ok(());
        }
    };
    for (name, kind) in entries {
        if name.starts_with(TEMP_PREFIX) {
            report.warnings.push(format!("temporary file tags/{name}"));
            continue;
        }
        if !kind.is_file() {
            push_issue(
                report,
                "tags",
                format!("unexpected non-file entry {name:?} in tags/"),
            );
            continue;
        }
        report.tags_checked += 1;
        if let Err(err) = crate::recovery::validate_tag_name(&name) {
            push_issue(report, "tags", format!("tag {name:?}: {err}"));
            continue;
        }
        match store.read_tag(&name) {
            Ok(Some(view_id)) => {
                if views.contains_key(&view_id) {
                    reachable_views.insert(view_id);
                } else {
                    push_issue(
                        report,
                        "tags",
                        format!("checkpoint tag {name:?} references missing view {view_id}"),
                    );
                }
            }
            Ok(None) => push_issue(
                report,
                "tags",
                format!("checkpoint tag {name:?} disappeared during audit"),
            ),
            Err(err) => push_issue(report, "tags", format!("tag {name:?}: {err}")),
        }
    }
    Ok(())
}

fn scan_operations(
    store: &RecoveryStore,
    operations: &mut BTreeMap<ContentId, Operation>,
    report: &mut VerifyReport,
) -> Result<()> {
    let ids = scan_namespace_ids(store, OPERATIONS, report)?;
    for id in ids {
        match store.read_operation(id) {
            Ok(op) => {
                operations.insert(id, op);
            }
            Err(err) => push_issue(report, OPERATIONS, format!("operation {id}: {err}")),
        }
    }
    Ok(())
}

fn scan_views(
    store: &RecoveryStore,
    expected_format: Option<ObjectFormat>,
    inferred_format: &mut Option<ObjectFormat>,
    views: &mut BTreeMap<ContentId, View>,
    report: &mut VerifyReport,
) -> Result<()> {
    let ids = scan_namespace_ids(store, VIEWS, report)?;
    for id in ids {
        let view = match store.read_view(id) {
            Ok(view) => view,
            Err(err) => {
                push_issue(report, VIEWS, format!("view {id}: {err}"));
                continue;
            }
        };
        if let Some(expected) = expected_format {
            if view.object_format != expected {
                push_issue(
                    report,
                    VIEWS,
                    format!(
                        "view {id} uses {} but repository uses {expected}",
                        view.object_format
                    ),
                );
                continue;
            }
        } else if let Some(seen) = *inferred_format {
            if view.object_format != seen {
                push_issue(
                    report,
                    VIEWS,
                    format!(
                        "view {id} uses {} while earlier views use {seen}",
                        view.object_format
                    ),
                );
                continue;
            }
        } else {
            *inferred_format = Some(view.object_format);
        }
        if let Err(err) = validate_view_paths(&view) {
            push_issue(report, VIEWS, format!("view {id}: {err}"));
            continue;
        }
        views.insert(id, view);
    }
    Ok(())
}

fn validate_view_paths(view: &View) -> Result<()> {
    let mut seen_paths = BTreeSet::new();
    for file in &view.files {
        checked_split(file.path.as_slice())?;
        if file.path.starts_with(b".git/") || file.path.as_slice() == b".git" {
            return Err(Error::CorruptRecovery(format!(
                "contains forbidden Git metadata path {}",
                escape_path_bytes(file.path.as_slice())
            )));
        }
        if !seen_paths.insert(file.path.as_slice()) {
            return Err(Error::CorruptRecovery(format!(
                "contains duplicate path {}",
                escape_path_bytes(file.path.as_slice())
            )));
        }
    }
    for path in &seen_paths {
        let mut cursor: &[u8] = path;
        while let Some(pos) = cursor.iter().rposition(|&b| b == b'/') {
            cursor = &cursor[..pos];
            if seen_paths.contains(cursor) {
                return Err(Error::CorruptRecovery(format!(
                    "conflicting file and directory at {}",
                    escape_path_bytes(path)
                )));
            }
        }
    }
    Ok(())
}

fn audit_pseudo(
    store: &RecoveryStore,
    operations: &BTreeMap<ContentId, Operation>,
    report: &mut VerifyReport,
) -> Result<()> {
    if !store.root_dir().exists("pseudo")? {
        return Ok(());
    }
    for id in scan_namespace_ids(store, "pseudo", report)? {
        match store.read_pseudo_snapshot(id) {
            Ok(Some(bytes)) => match PseudoState::decode(&bytes) {
                Ok(_) => {
                    if !operations.contains_key(&id) {
                        push_issue(report, "pseudo", format!("snapshot {id} has no operation"));
                    }
                }
                Err(error) => push_issue(report, "pseudo", format!("snapshot {id}: {error}")),
            },
            Ok(None) => push_issue(
                report,
                "pseudo",
                format!("snapshot {id} disappeared during verification"),
            ),
            Err(error) => push_issue(report, "pseudo", format!("snapshot {id}: {error}")),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn scan_cas(
    store: &RecoveryStore,
    cas: &mut BTreeMap<ContentId, u64>,
    report: &mut VerifyReport,
) -> Result<()> {
    let ids = scan_namespace_ids(store, CAS, report)?;
    for id in ids {
        match store.verify_content_bounded(id, MAX_CAS_BYTES) {
            Ok(len) => {
                cas.insert(id, len);
            }
            Err(err) => push_issue(report, CAS, format!("CAS payload {id}: {err}")),
        }
    }

    let mut verified_chunks: BTreeMap<ContentId, u32> = BTreeMap::new();
    if store.root_dir().exists("packs")? {
        let packs_dir = store.namespace_dir("packs")?;
        let mut pack_ids = BTreeSet::new();
        let mut index_ids = BTreeSet::new();
        for (name, kind) in packs_dir.entries()? {
            if name.starts_with(TEMP_PREFIX) {
                if kind.is_file() {
                    report.warnings.push(format!("temporary file packs/{name}"));
                } else {
                    push_issue(
                        report,
                        "packs",
                        format!("unexpected non-file temporary entry {name:?} in packs/"),
                    );
                }
                continue;
            }
            if !kind.is_file() {
                push_issue(
                    report,
                    "packs",
                    format!("unexpected non-file entry {name:?} in packs/"),
                );
                continue;
            }
            if let Some(id) = crate::recovery::pack::parse_pack_filename(&name, ".g2p") {
                pack_ids.insert(id);
            } else if let Some(id) = crate::recovery::pack::parse_pack_filename(&name, ".g2i") {
                index_ids.insert(id);
            } else {
                push_issue(
                    report,
                    "packs",
                    format!("unexpected file {name:?} in packs/"),
                );
            }
        }
        for id in pack_ids.difference(&index_ids) {
            push_issue(
                report,
                "packs",
                format!(
                    "packfile pack-{}.g2p is missing its .g2i index",
                    id.to_hex()
                ),
            );
        }
        for id in index_ids.difference(&pack_ids) {
            push_issue(
                report,
                "packs",
                format!(
                    "pack index pack-{}.g2i is missing its .g2p packfile",
                    id.to_hex()
                ),
            );
        }
        for id in pack_ids.intersection(&index_ids) {
            match crate::recovery::pack::verify_pack_pair(&packs_dir, *id) {
                Ok(verified) => {
                    report.packs_checked += 1;
                    for entry in verified.entries {
                        verified_chunks.insert(entry.chunk_id, entry.raw_len);
                    }
                }
                Err(err) => push_issue(report, "packs", format!("pack-{}: {err}", id.to_hex())),
            }
        }
    }

    if store.root_dir().exists("recipes")? {
        for id in scan_namespace_ids(store, "recipes", report)? {
            let recipe_ok = (|| -> Result<u64> {
                let recipes_dir = store.namespace_dir("recipes")?;
                let hex = id.to_hex();
                let fanout = recipes_dir.open_child(&hex[..2], true)?;
                let raw = fanout.read(&hex[2..], crate::recovery::pack::MAX_RECIPE_BYTES)?;
                let recipe = crate::recovery::pack::ChunkRecipe::decode(&raw)?;
                for &(chunk_id, raw_len) in &recipe.chunks {
                    let Some(&pack_len) = verified_chunks.get(&chunk_id) else {
                        return Err(Error::CorruptRecovery(format!(
                            "missing packed chunk {chunk_id}"
                        )));
                    };
                    if pack_len != raw_len {
                        return Err(Error::CorruptRecovery(format!(
                            "chunk {chunk_id} length {raw_len} != pack raw_len {pack_len}"
                        )));
                    }
                }
                store
                    .open_packed_reader(id, MAX_CAS_BYTES)?
                    .copy_to(std::io::sink())
            })();
            match recipe_ok {
                Ok(len) => {
                    report.recipes_checked += 1;
                    cas.insert(id, len);
                }
                Err(err) => push_issue(report, "recipes", format!("packed CAS recipe {id}: {err}")),
            }
        }
    }
    Ok(())
}

fn scan_namespace_ids(
    store: &RecoveryStore,
    namespace: &'static str,
    report: &mut VerifyReport,
) -> Result<Vec<ContentId>> {
    let directory = match store.namespace_dir(namespace) {
        Ok(dir) => dir,
        Err(err) => {
            push_issue(report, namespace, err.to_string());
            return Ok(Vec::new());
        }
    };
    let mut ids = Vec::new();
    for (name, kind) in directory.entries()? {
        if !kind.is_dir() {
            if kind.is_file() && name.starts_with(TEMP_PREFIX) {
                report
                    .warnings
                    .push(format!("temporary file {namespace}/{name}"));
            } else {
                push_issue(
                    report,
                    namespace,
                    format!("unexpected entry {name:?} under {namespace}/"),
                );
            }
            continue;
        }
        if !is_lower_hex(&name, 2) {
            push_issue(
                report,
                namespace,
                format!("unexpected fanout directory {name:?} under {namespace}/"),
            );
            continue;
        }
        let fanout_dir = match directory.open_child(&name, true) {
            Ok(dir) => dir,
            Err(err) => {
                push_issue(report, namespace, format!("{namespace}/{name}: {err}"));
                continue;
            }
        };
        for (entry_name, entry_kind) in fanout_dir.entries()? {
            if !entry_kind.is_file() {
                push_issue(
                    report,
                    namespace,
                    format!("unexpected non-file {entry_name:?} under {namespace}/{name}/"),
                );
                continue;
            }
            if entry_name.starts_with(TEMP_PREFIX) {
                report
                    .warnings
                    .push(format!("temporary file {namespace}/{name}/{entry_name}"));
                continue;
            }
            if !is_lower_hex(&entry_name, 62) {
                push_issue(
                    report,
                    namespace,
                    format!("unexpected record name {name}/{entry_name} under {namespace}/"),
                );
                continue;
            }
            let mut full = String::with_capacity(64);
            full.push_str(&name);
            full.push_str(&entry_name);
            match ContentId::from_hex(full.as_bytes()) {
                Ok(id) => ids.push(id),
                Err(err) => push_issue(
                    report,
                    namespace,
                    format!("invalid record id {name}/{entry_name}: {err}"),
                ),
            }
        }
    }
    Ok(ids)
}

fn is_lower_hex(text: &str, expected_len: usize) -> bool {
    text.len() == expected_len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn audit_chain(
    store: &RecoveryStore,
    operations: &BTreeMap<ContentId, Operation>,
    views: &BTreeMap<ContentId, View>,
    report: &mut VerifyReport,
) -> (
    BTreeSet<ContentId>,
    BTreeSet<ContentId>,
    BTreeSet<ContentId>,
) {
    let mut reachable_ops = BTreeSet::new();
    let mut reachable_views = BTreeSet::new();
    let reachable_cas = BTreeSet::new();

    match store.head() {
        Ok(head) => report.head = Some(head),
        Err(err) => {
            push_issue(report, "HEAD", err.to_string());
        }
    }
    match store.horizon() {
        Ok(horizon) => report.horizon = horizon,
        Err(err) => {
            push_issue(report, "horizon", err.to_string());
        }
    }

    let Some(head) = report.head else {
        return (reachable_ops, reachable_views, reachable_cas);
    };

    let mut cursor = Some(head);
    while let Some(op_id) = cursor {
        if !reachable_ops.insert(op_id) {
            push_issue(
                report,
                "chain",
                format!("cycle in operation chain at {op_id}"),
            );
            break;
        }
        let Some(op) = operations.get(&op_id) else {
            push_issue(
                report,
                "chain",
                format!("operation {op_id} on the current chain is missing or unreadable"),
            );
            break;
        };
        report.chain_length += 1;
        if views.contains_key(&op.before) {
            reachable_views.insert(op.before);
        } else {
            push_issue(
                report,
                "chain",
                format!(
                    "operation {op_id} references missing before view {}",
                    op.before
                ),
            );
        }
        if views.contains_key(&op.after) {
            reachable_views.insert(op.after);
        } else {
            push_issue(
                report,
                "chain",
                format!(
                    "operation {op_id} references missing after view {}",
                    op.after
                ),
            );
        }
        if report.horizon == Some(op_id) {
            break;
        }
        cursor = op.parent;
    }

    if let Some(horizon) = report.horizon
        && !reachable_ops.contains(&horizon)
    {
        push_issue(
            report,
            "horizon",
            format!("horizon {horizon} is not on the current operation chain"),
        );
    }

    (reachable_ops, reachable_views, reachable_cas)
}

#[allow(clippy::too_many_arguments)]
fn audit_pending(
    store: &RecoveryStore,
    expected_format: Option<ObjectFormat>,
    operations: &BTreeMap<ContentId, Operation>,
    views: &BTreeMap<ContentId, View>,
    cas: &BTreeMap<ContentId, u64>,
    reachable_views: &mut BTreeSet<ContentId>,
    reachable_cas: &mut BTreeSet<ContentId>,
    allow_migrate_marker: bool,
    report: &mut VerifyReport,
) -> Result<()> {
    let dir = match store.pending_dir() {
        Ok(dir) => dir,
        Err(err) => {
            push_issue(report, "pending", err.to_string());
            report.pending = PendingAudit::Corrupt;
            return Ok(());
        }
    };
    let entries = dir.entries()?;
    let mut has_active = false;
    let mut has_plan = false;
    let mut has_delegated = false;

    for (name, kind) in &entries {
        if !kind.is_file() {
            push_issue(
                report,
                "pending",
                format!("unexpected non-file entry {name:?} in pending/"),
            );
            report.pending = PendingAudit::Corrupt;
            continue;
        }
        match name.as_str() {
            "active" => has_active = true,
            "plan" => has_plan = true,
            "delegated" => has_delegated = true,
            "migrate" => {
                if !allow_migrate_marker {
                    push_issue(
                        report,
                        "pending",
                        "incomplete sidecar migration marker pending/migrate; run `git2 sidecar migrate`",
                    );
                    report.pending = PendingAudit::Corrupt;
                }
            }
            other if other.starts_with("stage_") => {}
            other if other.starts_with(TEMP_PREFIX) => {
                report
                    .warnings
                    .push(format!("temporary file pending/{other}"));
            }
            other => {
                push_issue(
                    report,
                    "pending",
                    format!("unexpected entry {other:?} in pending/"),
                );
                report.pending = PendingAudit::Corrupt;
            }
        }
    }

    if has_active && has_delegated {
        push_issue(
            report,
            "pending",
            "pending/active and pending/delegated exist simultaneously",
        );
        report.pending = PendingAudit::Corrupt;
        return Ok(());
    }
    if has_plan && !has_active {
        report
            .warnings
            .push("orphan pending/plan without pending/active".to_owned());
    }

    if has_active {
        audit_active_pending(
            &dir,
            expected_format,
            operations,
            views,
            cas,
            reachable_views,
            reachable_cas,
            report,
        );
    } else if has_delegated {
        audit_delegated_pending(
            &dir,
            expected_format,
            operations,
            views,
            reachable_views,
            report,
        );
    }

    Ok(())
}

fn decode_active_pending(
    dir: &crate::recovery::disk::Directory,
    expected_format: Option<ObjectFormat>,
    report: &mut VerifyReport,
) -> Option<(PendingRecord, Vec<Action>)> {
    let active_bytes = match dir.read("active", MAX_OPERATION_BYTES) {
        Ok(bytes) => bytes,
        Err(err) => {
            push_issue(report, "pending", format!("pending/active: {err}"));
            report.pending = PendingAudit::Corrupt;
            return None;
        }
    };
    let record = match PendingRecord::decode(&active_bytes) {
        Ok(rec) => rec,
        Err(err) => {
            push_issue(report, "pending", format!("pending/active: {err}"));
            report.pending = PendingAudit::Corrupt;
            return None;
        }
    };
    if let Some(expected) = expected_format
        && record.object_format != expected
    {
        push_issue(
            report,
            "pending",
            format!(
                "pending/active uses {} but repository uses {expected}",
                record.object_format
            ),
        );
        report.pending = PendingAudit::Corrupt;
        return None;
    }
    let plan_bytes = match dir.read("plan", MAX_VIEW_BYTES) {
        Ok(bytes) => bytes,
        Err(err) => {
            push_issue(report, "pending", format!("pending/plan: {err}"));
            report.pending = PendingAudit::Corrupt;
            return None;
        }
    };
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        push_issue(
            report,
            "pending",
            "pending/plan digest does not match pending/active plan_id",
        );
        report.pending = PendingAudit::Corrupt;
        return None;
    }
    let actions = match decode_plan(&plan_bytes) {
        Ok(actions) => actions,
        Err(err) => {
            push_issue(report, "pending", format!("pending/plan: {err}"));
            report.pending = PendingAudit::Corrupt;
            return None;
        }
    };
    if record.next_action > actions.len() {
        push_issue(
            report,
            "pending",
            format!(
                "pending/active next_action {} exceeds plan length {}",
                record.next_action,
                actions.len()
            ),
        );
        report.pending = PendingAudit::Corrupt;
        return None;
    }
    Some((record, actions))
}

#[allow(clippy::too_many_arguments)]
fn audit_active_pending(
    dir: &crate::recovery::disk::Directory,
    expected_format: Option<ObjectFormat>,
    operations: &BTreeMap<ContentId, Operation>,
    views: &BTreeMap<ContentId, View>,
    cas: &BTreeMap<ContentId, u64>,
    reachable_views: &mut BTreeSet<ContentId>,
    reachable_cas: &mut BTreeSet<ContentId>,
    report: &mut VerifyReport,
) {
    let Some((record, actions)) = decode_active_pending(dir, expected_format, report) else {
        return;
    };
    if !operations.contains_key(&record.parent) {
        push_issue(
            report,
            "pending",
            format!("pending/active references missing parent {}", record.parent),
        );
    }
    for (label, view_id) in [
        ("before_view", record.before_view),
        ("target_view", record.target_view),
    ] {
        if views.contains_key(&view_id) {
            reachable_views.insert(view_id);
        } else {
            push_issue(
                report,
                "pending",
                format!("pending/active references missing {label} {view_id}"),
            );
        }
    }
    for content_id in collect_action_cas_ids(&actions) {
        if cas.contains_key(&content_id) {
            reachable_cas.insert(content_id);
        } else {
            push_issue(
                report,
                "pending",
                format!("pending/plan references missing CAS payload {content_id}"),
            );
        }
    }
    if report.pending == PendingAudit::Clean {
        report.pending = PendingAudit::Active {
            tx_id: record.tx_id,
            phase: record.phase,
        };
    }
}

fn audit_delegated_pending(
    dir: &crate::recovery::disk::Directory,
    expected_format: Option<ObjectFormat>,
    operations: &BTreeMap<ContentId, Operation>,
    views: &BTreeMap<ContentId, View>,
    reachable_views: &mut BTreeSet<ContentId>,
    report: &mut VerifyReport,
) {
    let bytes = match dir.read("delegated", MAX_OPERATION_BYTES) {
        Ok(bytes) => bytes,
        Err(err) => {
            push_issue(report, "pending", format!("pending/delegated: {err}"));
            report.pending = PendingAudit::Corrupt;
            return;
        }
    };
    let record = match DelegatedRecord::decode(&bytes) {
        Ok(rec) => rec,
        Err(err) => {
            push_issue(report, "pending", format!("pending/delegated: {err}"));
            report.pending = PendingAudit::Corrupt;
            return;
        }
    };
    if let Some(expected) = expected_format
        && let Err(err) = record.ensure_format(expected)
    {
        push_issue(report, "pending", err.to_string());
        report.pending = PendingAudit::Corrupt;
        return;
    }
    if !operations.contains_key(&record.parent) {
        push_issue(
            report,
            "pending",
            format!(
                "pending/delegated references missing parent {}",
                record.parent
            ),
        );
    }
    if views.contains_key(&record.before_view) {
        reachable_views.insert(record.before_view);
    } else {
        push_issue(
            report,
            "pending",
            format!(
                "pending/delegated references missing before_view {}",
                record.before_view
            ),
        );
    }
    if report.pending == PendingAudit::Clean {
        report.pending = PendingAudit::Delegated {
            tx_id: record.tx_id,
        };
    }
}

fn collect_action_cas_ids(actions: &[Action]) -> Vec<ContentId> {
    let mut ids = Vec::new();
    for action in actions {
        match action {
            Action::RehydrateObject { content, .. }
            | Action::RemoveIndex {
                expected_before: content,
            } => ids.push(*content),
            Action::WriteIndex {
                expected_before,
                target,
            } => {
                if let Some(content) = expected_before {
                    ids.push(*content);
                }
                ids.push(*target);
            }
            Action::WriteWorktreeEntry {
                expected_before,
                target,
                ..
            } => {
                if let Some(state) = expected_before {
                    ids.push(state.content);
                }
                ids.push(target.content);
            }
            Action::RemoveWorktreeEntry {
                expected_before, ..
            } => ids.push(expected_before.content),
            Action::AppendReflog { .. }
            | Action::RemoveReflog { .. }
            | Action::EnsureDir { .. }
            | Action::RemoveEmptyDir { .. }
            | Action::WriteRef { .. }
            | Action::RemoveRef { .. }
            | Action::WritePackedRefs { .. }
            | Action::WriteHead { .. }
            | Action::WriteShallow { .. }
            | Action::WritePseudoFile { .. } => {}
        }
    }
    ids
}

fn audit_views_and_objects(
    store: &RecoveryStore,
    views: &BTreeMap<ContentId, View>,
    cas: &BTreeMap<ContentId, u64>,
    reachable_views: &BTreeSet<ContentId>,
    reachable_cas: &mut BTreeSet<ContentId>,
    report: &mut VerifyReport,
) {
    let mut retained_oids: BTreeSet<GitOid> = BTreeSet::new();
    for (&view_id, view) in views {
        audit_single_view(
            store,
            view_id,
            view,
            cas,
            reachable_views.contains(&view_id),
            reachable_cas,
            &mut retained_oids,
            report,
        );
    }
    report.retained_objects_checked = retained_oids.len();
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn audit_single_view(
    store: &RecoveryStore,
    view_id: ContentId,
    view: &View,
    cas: &BTreeMap<ContentId, u64>,
    is_reachable: bool,
    reachable_cas: &mut BTreeSet<ContentId>,
    retained_oids: &mut BTreeSet<GitOid>,
    report: &mut VerifyReport,
) {
    let mut all_present = true;

    if let Some(index_id) = view.index {
        if cas.contains_key(&index_id) {
            if is_reachable {
                reachable_cas.insert(index_id);
                match store.read_content_bounded(index_id, MAX_CAS_BYTES) {
                    Ok(bytes) => {
                        if let Err(err) =
                            decode_index_in(&bytes, view.object_format).and_then(|state| {
                                crate::repository::validate_index_with(&state, view.has_conflicts())
                            })
                        {
                            push_issue(
                                report,
                                "views",
                                format!("view {view_id} has invalid index {index_id}: {err}"),
                            );
                            all_present = false;
                        }
                    }
                    Err(err) => {
                        push_issue(
                            report,
                            "views",
                            format!("view {view_id} index {index_id}: {err}"),
                        );
                        all_present = false;
                    }
                }
            }
        } else {
            push_issue(
                report,
                "views",
                format!("view {view_id} references missing index CAS {index_id}"),
            );
            all_present = false;
        }
    }

    for file in &view.files {
        if let Some(&len) = cas.get(&file.content) {
            if file.kind == FileKind::Symlink && len > MAX_SYMLINK_TARGET_BYTES as u64 {
                push_issue(
                    report,
                    "views",
                    format!(
                        "view {view_id} symlink {} exceeds target limit ({len} bytes)",
                        escape_path_bytes(file.path.as_slice())
                    ),
                );
            }
            if is_reachable {
                reachable_cas.insert(file.content);
            }
        } else {
            push_issue(
                report,
                "views",
                format!(
                    "view {view_id} path {} references missing CAS {}",
                    escape_path_bytes(file.path.as_slice()),
                    file.content
                ),
            );
            all_present = false;
        }
    }

    for (path, content) in &view.conflict_pseudo {
        if cas.contains_key(content) {
            if is_reachable {
                reachable_cas.insert(*content);
            }
        } else {
            push_issue(
                report,
                "views",
                format!(
                    "view {view_id} conflict pseudo-file {} references missing CAS {content}",
                    escape_path_bytes(path.as_slice()),
                ),
            );
            all_present = false;
        }
    }

    for ret in &view.retained_objects {
        if cas.contains_key(&ret.content) {
            if is_reachable {
                reachable_cas.insert(ret.content);
            }
        } else {
            push_issue(
                report,
                "views",
                format!(
                    "view {view_id} retained object {} references missing CAS {}",
                    ret.oid, ret.content
                ),
            );
            all_present = false;
        }
    }

    if is_reachable && all_present {
        match retention::verify(store, view) {
            Ok(()) => {
                for ret in &view.retained_objects {
                    retained_oids.insert(ret.oid);
                }
            }
            Err(err) => {
                push_issue(
                    report,
                    "retention",
                    format!("view {view_id} retained object closure failed: {err}"),
                );
            }
        }
    }
}
