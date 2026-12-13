//! Atomic, crash-recoverable Format `4 -> 5` recovery sidecar migration.
//!
//! Migration verifies the entire Format 4 sidecar before creating `packs/` and
//! `recipes/`, writes a durable `pending/migrate` journal marker, optionally
//! packs existing loose `cas/` payloads while preserving all loose copies until
//! `format` is atomically switched to `5\n`, and only then unlinks verified
//! redundant loose `cas/` copies and clears `pending/migrate`.

use std::io;
use std::path::Path;

use crate::recovery::pack::{
    ChunkRecipe, DEFAULT_PACK_THRESHOLD_BYTES, MAX_RECIPE_BYTES, pack_loose_cas_entries,
};
use crate::recovery::{ContentId, MAX_CAS_BYTES, RecoveryStore};
use crate::store::ObjectStore;
use crate::{Error, PendingDetails, Result, verify};

const MIGRATE_MAGIC: &[u8] = b"git2-migrate\0\x01";
const MIGRATE_RECORD_BYTES: usize = MIGRATE_MAGIC.len() + 1 + 8 + 8;

/// Deterministic crash/interruption points for Format `4 -> 5` migration tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateFailpoint {
    AfterVerifyFormat4,
    AfterCreateDirs,
    AfterPackCas,
    AfterWriteFormat5,
    AfterCleanupMarker,
}

/// Options controlling [`migrate_sidecar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MigrateOptions {
    /// Audit and estimate migration impact without modifying disk or creating `lock`.
    pub dry_run: bool,
    /// Pack existing loose `cas/` records `>= 64 KiB` into Format 5 packs/recipes.
    pub pack_existing: bool,
}

/// Outcome returned by [`migrate_sidecar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateOutcome {
    pub from_format: u32,
    pub to_format: u32,
    pub already_migrated: bool,
    pub packed_records: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Debug, Clone, Copy)]
struct MigrateJournal {
    pack_existing: bool,
    bytes_before: u64,
    packed_records: u64,
}

impl MigrateJournal {
    fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MIGRATE_RECORD_BYTES);
        out.extend_from_slice(MIGRATE_MAGIC);
        out.push(u8::from(self.pack_existing));
        out.extend_from_slice(&self.bytes_before.to_le_bytes());
        out.extend_from_slice(&self.packed_records.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != MIGRATE_RECORD_BYTES || !bytes.starts_with(MIGRATE_MAGIC) {
            return Err(Error::CorruptRecovery(
                "corrupt pending/migrate journal record".to_owned(),
            ));
        }
        let rest = &bytes[MIGRATE_MAGIC.len()..];
        let pack_existing = match rest[0] {
            0 => false,
            1 => true,
            other => {
                return Err(Error::CorruptRecovery(format!(
                    "invalid pack_existing byte {other} in pending/migrate"
                )));
            }
        };
        let bytes_before = u64::from_le_bytes(rest[1..9].try_into().expect("8 bytes"));
        let packed_records = u64::from_le_bytes(rest[9..17].try_into().expect("8 bytes"));
        Ok(Self {
            pack_existing,
            bytes_before,
            packed_records,
        })
    }
}

/// Upgrade an existing Format `4\n` recovery sidecar under `git_dir` to Format `5\n`,
/// or resume an interrupted migration cleanly.
///
/// # Errors
///
/// Returns an error if the store is missing, unsafe, legacy format `1`–`3`, has an
/// active `pending/active` or `pending/delegated` transaction, fails integrity checks,
/// or encounters an I/O failure.
pub fn migrate_sidecar(git_dir: &Path, options: MigrateOptions) -> Result<MigrateOutcome> {
    migrate_sidecar_with_hook(git_dir, options, |_| Ok(()))
}

/// Execute [`migrate_sidecar`] with a deterministic failpoint hook for crash testing.
///
/// # Errors
///
/// Returns an error on validation, lock contention, hook injection, or I/O failure.
#[allow(clippy::too_many_lines)]
pub fn migrate_sidecar_with_hook(
    git_dir: &Path,
    options: MigrateOptions,
    mut hook: impl FnMut(MigrateFailpoint) -> Result<()>,
) -> Result<MigrateOutcome> {
    let (store, format_bytes) = RecoveryStore::open_for_migration(git_dir)?;

    if options.dry_run {
        return plan_dry_run(git_dir, &store, &format_bytes, options);
    }

    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if pending_dir.exists("active")? || pending_dir.exists("delegated")? {
        return Err(Error::PendingTransaction(Box::new(PendingDetails {
            message: "a pending transaction exists; reconcile it with `git2 recover` before running `git2 sidecar migrate`"
                .to_owned(),
            tx_id: None,
            phase: None,
            before_view: None,
            conflict_state: false,
        })));
    }

    let has_marker = pending_dir.exists("migrate")?;
    if format_bytes == b"5\n" && !has_marker {
        let bytes = sidecar_disk_bytes(&store)?;
        return Ok(MigrateOutcome {
            from_format: 5,
            to_format: 5,
            already_migrated: true,
            packed_records: 0,
            bytes_before: bytes,
            bytes_after: bytes,
        });
    }

    let expected_format = ObjectStore::open(git_dir)
        .map(|objects| objects.object_format())
        .ok();

    if format_bytes == b"5\n" && has_marker {
        let journal = MigrateJournal::decode(&pending_dir.read("migrate", MIGRATE_RECORD_BYTES)?)?;
        let audit = verify::verify_store_for_migration(&store, expected_format)?;
        if !audit.is_ok() {
            let first = &audit.issues[0];
            return Err(Error::CorruptRecovery(format!(
                "cannot resume migration of corrupt store ([{}]: {})",
                first.scope, first.message
            )));
        }
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "resume_format5",
            format: "5",
            marker_present: true,
            dirs_ready: true,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
        let cleaned = cleanup_verified_packed_loose_cas(&store)?;
        pending_dir.remove_if_exists("migrate")?;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "finish",
            format: "5",
            marker_present: false,
            dirs_ready: true,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(cleaned),
            cleaned_count: cleaned,
        });
        hook(MigrateFailpoint::AfterCleanupMarker)?;
        let bytes_after = sidecar_disk_bytes(&store)?;
        let packed_records = usize::try_from(journal.packed_records)
            .unwrap_or(cleaned)
            .max(cleaned);
        return Ok(MigrateOutcome {
            from_format: 4,
            to_format: 5,
            already_migrated: false,
            packed_records,
            bytes_before: journal.bytes_before,
            bytes_after,
        });
    }

    // Format 4 path (initial or resumed before format flip).
    let audit = verify::verify_store_for_migration(&store, expected_format)?;
    if !audit.is_ok() {
        let first = &audit.issues[0];
        return Err(Error::CorruptRecovery(format!(
            "cannot migrate corrupt format 4 store ([{}]: {})",
            first.scope, first.message
        )));
    }

    let mut journal = if has_marker {
        let j = MigrateJournal::decode(&pending_dir.read("migrate", MIGRATE_RECORD_BYTES)?)?;
        let dirs_ready = store.root_dir().exists("packs")? && store.root_dir().exists("recipes")?;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "resume_format4",
            format: "4",
            marker_present: true,
            dirs_ready,
            packed_count: usize::try_from(j.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
        j
    } else {
        let bytes_before = sidecar_disk_bytes(&store)?;
        let initial = MigrateJournal {
            pack_existing: options.pack_existing,
            bytes_before,
            packed_records: 0,
        };
        pending_dir.write_pointer("migrate", &initial.encode())?;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "write_marker",
            format: "4",
            marker_present: true,
            dirs_ready: false,
            packed_count: 0,
            cleaned_count: 0,
        });
        initial
    };
    if let Err(err) = hook(MigrateFailpoint::AfterVerifyFormat4) {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "crash",
            format: "4",
            marker_present: true,
            dirs_ready: false,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
        return Err(err);
    }

    let root = store.root_dir();
    root.create_child("packs", false)?;
    root.create_child("recipes", false)?;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
        event: "create_dirs",
        format: "4",
        marker_present: true,
        dirs_ready: true,
        packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
        cleaned_count: 0,
    });
    if let Err(err) = hook(MigrateFailpoint::AfterCreateDirs) {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "crash",
            format: "4",
            marker_present: true,
            dirs_ready: true,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
        return Err(err);
    }

    if options.pack_existing || journal.pack_existing {
        // Keep ALL loose cas/ files intact while format is still 4\n!
        let packed = pack_loose_cas_entries(&root, DEFAULT_PACK_THRESHOLD_BYTES, false)?;
        journal.pack_existing = true;
        journal.packed_records = journal
            .packed_records
            .max(u64::try_from(packed.records_packed).unwrap_or(u64::MAX));
        pending_dir.write_pointer("migrate", &journal.encode())?;
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "pack_cas",
            format: "4",
            marker_present: true,
            dirs_ready: true,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
    }
    if let Err(err) = hook(MigrateFailpoint::AfterPackCas) {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "crash",
            format: "4",
            marker_present: true,
            dirs_ready: true,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
        return Err(err);
    }

    // Atomically publish Format 5 marker + fsync sidecar root.
    root.write_pointer("format", b"5\n")?;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
        event: "switch_format5",
        format: "5",
        marker_present: true,
        dirs_ready: true,
        packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
        cleaned_count: 0,
    });
    if let Err(err) = hook(MigrateFailpoint::AfterWriteFormat5) {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
            event: "crash",
            format: "5",
            marker_present: true,
            dirs_ready: true,
            packed_count: usize::try_from(journal.packed_records).unwrap_or(0),
            cleaned_count: 0,
        });
        return Err(err);
    }

    let cleaned = cleanup_verified_packed_loose_cas(&store)?;
    pending_dir.remove_if_exists("migrate")?;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
        event: "finish",
        format: "5",
        marker_present: false,
        dirs_ready: true,
        packed_count: usize::try_from(journal.packed_records).unwrap_or(cleaned),
        cleaned_count: cleaned,
    });
    hook(MigrateFailpoint::AfterCleanupMarker)?;

    let bytes_after = sidecar_disk_bytes(&store)?;
    let packed_records = usize::try_from(journal.packed_records)
        .unwrap_or(cleaned)
        .max(cleaned);
    Ok(MigrateOutcome {
        from_format: 4,
        to_format: 5,
        already_migrated: false,
        packed_records,
        bytes_before: journal.bytes_before,
        bytes_after,
    })
}

/// Roll back an interrupted Format `4 -> 5` migration ONLY if `format` is still `4\n`.
///
/// Returns `Ok(true)` if an interrupted Format 4 migration was rolled back, `Ok(false)` if
/// no migration marker exists, or an error if `format` has already flipped to `5\n`.
///
/// # Errors
///
/// Returns an error if the sidecar cannot be opened/locked, `format` is already `5\n`, or
/// cleanup fails.
pub fn rollback_migration(git_dir: &Path) -> Result<bool> {
    let (store, format_bytes) = RecoveryStore::open_for_migration(git_dir)?;
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if !pending_dir.exists("migrate")? {
        return Ok(false);
    }
    if format_bytes == b"5\n" {
        return Err(Error::UnsupportedRepository(
            "migration already switched format to 5; run `git2 sidecar migrate` to finish cleanup"
                .to_owned(),
        ));
    }
    // Format is still 4\n, so all loose cas/ records are still intact. Remove staged packs/recipes.
    let root = store.root_dir();
    remove_namespace_tree(&root, "packs")?;
    remove_namespace_tree(&root, "recipes")?;
    pending_dir.remove_if_exists("migrate")?;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
        event: "rollback",
        format: "4",
        marker_present: false,
        dirs_ready: false,
        packed_count: 0,
        cleaned_count: 0,
    });
    Ok(true)
}

fn plan_dry_run(
    git_dir: &Path,
    store: &RecoveryStore,
    format_bytes: &[u8],
    options: MigrateOptions,
) -> Result<MigrateOutcome> {
    let pending_dir = store.pending_dir()?;
    if pending_dir.exists("active")? || pending_dir.exists("delegated")? {
        return Err(Error::PendingTransaction(Box::new(PendingDetails {
            message: "a pending transaction exists; reconcile it with `git2 recover` before running `git2 sidecar migrate`"
                .to_owned(),
            tx_id: None,
            phase: None,
            before_view: None,
            conflict_state: false,
        })));
    }
    let bytes = sidecar_disk_bytes(store)?;
    if format_bytes == b"5\n" && !pending_dir.exists("migrate")? {
        return Ok(MigrateOutcome {
            from_format: 5,
            to_format: 5,
            already_migrated: true,
            packed_records: 0,
            bytes_before: bytes,
            bytes_after: bytes,
        });
    }
    let expected_format = ObjectStore::open(git_dir)
        .map(|objects| objects.object_format())
        .ok();
    let audit = verify::verify_store_for_migration(store, expected_format)?;
    if !audit.is_ok() {
        let first = &audit.issues[0];
        return Err(Error::CorruptRecovery(format!(
            "cannot migrate corrupt store ([{}]: {})",
            first.scope, first.message
        )));
    }
    let packable = if options.pack_existing {
        count_packable_loose_cas(store)?
    } else {
        0
    };
    Ok(MigrateOutcome {
        from_format: 4,
        to_format: 5,
        already_migrated: false,
        packed_records: packable,
        bytes_before: bytes,
        bytes_after: bytes,
    })
}

fn count_packable_loose_cas(store: &RecoveryStore) -> Result<usize> {
    let cas_root = store.namespace_dir("cas")?;
    let mut count = 0_usize;
    for (fanout, kind) in cas_root.entries()? {
        if !kind.is_dir() || fanout.len() != 2 || !fanout.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dir = cas_root.open_child(&fanout, true)?;
        for (name, entry_kind) in dir.entries()? {
            if !entry_kind.is_file() || name.starts_with("tmp_git2_") || name.len() != 62 {
                continue;
            }
            let id = ContentId::from_hex(format!("{fanout}{name}").as_bytes())?;
            let bytes = store.read_content_bounded(id, MAX_CAS_BYTES)?;
            if bytes.len() as u64 >= DEFAULT_PACK_THRESHOLD_BYTES {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn cleanup_verified_packed_loose_cas(store: &RecoveryStore) -> Result<usize> {
    let root = store.root_dir();
    if !root.exists("recipes")? || !root.exists("cas")? {
        return Ok(0);
    }
    let recipes_root = root.open_child("recipes", true)?;
    let cas_root = root.open_child("cas", true)?;
    let mut cleaned = 0_usize;

    for (fanout, kind) in recipes_root.entries()? {
        if !kind.is_dir() || fanout.len() != 2 || !fanout.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let recipe_dir = recipes_root.open_child(&fanout, true)?;
        let cas_dir = match cas_root.open_child(&fanout, true) {
            Ok(dir) => dir,
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for (name, entry_kind) in recipe_dir.entries()? {
            if !entry_kind.is_file() || name.starts_with("tmp_git2_") || name.len() != 62 {
                continue;
            }
            if !cas_dir.exists(&name)? {
                continue;
            }
            let id = ContentId::from_hex(format!("{fanout}{name}").as_bytes())?;
            let recipe_bytes = recipe_dir.read(&name, MAX_RECIPE_BYTES)?;
            let _ = ChunkRecipe::decode(&recipe_bytes)?;
            // Verify full packed reconstruction + SHA-256 before unlinking the loose copy.
            let _ = store
                .open_packed_reader(id, MAX_CAS_BYTES)?
                .copy_to(io::sink())?;
            cas_dir.remove_if_exists(&name)?;
            cleaned += 1;
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SidecarMigrateStep {
                event: "cleanup_loose",
                format: "5",
                marker_present: true,
                dirs_ready: true,
                packed_count: 0,
                cleaned_count: cleaned,
            });
        }
        if cas_dir.entries()?.is_empty() {
            cas_root.remove_empty_child(&fanout)?;
        }
    }
    Ok(cleaned)
}

fn remove_namespace_tree(root: &crate::recovery::disk::Directory, namespace: &str) -> Result<()> {
    if !root.exists(namespace)? {
        return Ok(());
    }
    let dir = root.open_child(namespace, true)?;
    for (name, kind) in dir.entries()? {
        if kind.is_dir() {
            let child = dir.open_child(&name, true)?;
            for (leaf, _) in child.entries()? {
                child.remove_if_exists(&leaf)?;
            }
            dir.remove_empty_child(&name)?;
        } else {
            dir.remove_if_exists(&name)?;
        }
    }
    root.remove_empty_child(namespace)?;
    Ok(())
}

fn sidecar_disk_bytes(store: &RecoveryStore) -> Result<u64> {
    let root = store.root_dir();
    let mut total = 0_u64;
    for (name, kind) in root.entries()? {
        if kind.is_file() {
            total = total.saturating_add(root.file_size(&name)?);
        } else if kind.is_dir() {
            let sub = root.open_child(&name, true)?;
            for (entry, sub_kind) in sub.entries()? {
                if sub_kind.is_file() {
                    total = total.saturating_add(sub.file_size(&entry)?);
                } else if sub_kind.is_dir() {
                    let leaf_dir = sub.open_child(&entry, true)?;
                    for (leaf, leaf_kind) in leaf_dir.entries()? {
                        if leaf_kind.is_file() {
                            total = total.saturating_add(leaf_dir.file_size(&leaf)?);
                        }
                    }
                }
            }
        }
    }
    Ok(total)
}
