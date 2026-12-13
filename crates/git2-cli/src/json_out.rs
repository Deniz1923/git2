//! Structured RFC 8259 JSON serialization for machine-readable `--json` CLI output.

use std::fmt::Write as _;

use git2_core::Error as CoreError;
use git2_core::diff::DiffStatReport;
use git2_core::gc::{self, Deletion, StorageReport};
use git2_core::history::{HistoryOutcome, HistoryStatus};
use git2_core::json::{JsonValue, SCHEMA_VERSION};
use git2_core::migrate::MigrateOutcome;
use git2_core::oplog::{ChangeSummary, OplogEntry};
use git2_core::recovery::{ContentId, FileKind};
use git2_core::redo::RedoOutcome;
use git2_core::repack::{MaintenanceReport, RepackReport};
use git2_core::repository::ExternalImport;
use git2_core::restore_path::PathRestoreOutcome;
use git2_core::restore_view_path::ViewPathRestoreOutcome;
use git2_core::status::{RepositoryStatus, StatusCode};
use git2_core::transaction::{Change, ChangeKind, ChangeScope, PendingSummary, RecoveryOutcome};
use git2_core::undo::UndoOutcome;
use git2_core::verify::{PendingAudit, VerifyReport};
use git2_core::view_inspect::{ViewDiffStatReport, ViewMetadataReport, ViewPathReport};
use git2_core::watch::{WatchStatus, WatchSummary};

use crate::commands::{EXIT_CORRUPT, EXIT_DIVERGED, EXIT_HORIZON, EXIT_PENDING, phase_label};

pub(crate) fn print_json(value: &JsonValue) {
    println!("{}", value.to_json_string());
}

pub(crate) fn status_json(status: &RepositoryStatus) -> JsonValue {
    let entries =
        status
            .entries
            .iter()
            .map(|entry| {
                JsonValue::obj([
                    ("path", JsonValue::bytes_field(entry.path.as_slice())),
                    ("staged", opt_str(entry.staged.map(status_code_label))),
                    ("worktree", opt_str(entry.worktree.map(status_code_label))),
                    (
                        "conflict",
                        opt_str(entry.conflict.map(|code| {
                            std::str::from_utf8(code.as_bytes()).unwrap_or("unmerged")
                        })),
                    ),
                    (
                        "source_path",
                        entry
                            .source_path
                            .as_ref()
                            .map_or(JsonValue::Null, |p| JsonValue::bytes_field(p.as_slice())),
                    ),
                ])
            })
            .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("status")),
        ("ok", JsonValue::Bool(true)),
        ("clean", JsonValue::Bool(status.is_clean())),
        ("entries", JsonValue::Array(entries)),
    ])
}

pub(crate) fn oplog_json(
    entries: &[OplogEntry],
    pending: Option<&PendingSummary>,
    horizon: Option<ContentId>,
    tags: &[(String, ContentId)],
) -> JsonValue {
    let rendered_entries = entries
        .iter()
        .map(|entry| {
            let matching_tags: Vec<JsonValue> = tags
                .iter()
                .filter(|(_, view_id)| *view_id == entry.operation.after)
                .map(|(name, _)| JsonValue::string(name.as_str()))
                .collect();
            JsonValue::obj([
                ("id", JsonValue::string(entry.id.to_hex())),
                (
                    "parent",
                    opt_str_owned(entry.operation.parent.map(ContentId::to_hex)),
                ),
                (
                    "timestamp",
                    JsonValue::Int(entry.operation.timestamp_seconds),
                ),
                ("kind", JsonValue::bytes_field(entry.kind.as_slice())),
                (
                    "before_view",
                    JsonValue::string(entry.operation.before.to_hex()),
                ),
                (
                    "after_view",
                    JsonValue::string(entry.operation.after.to_hex()),
                ),
                (
                    "message",
                    entry
                        .operation
                        .message
                        .as_ref()
                        .map_or(JsonValue::Null, |msg| {
                            JsonValue::bytes_field(msg.as_slice())
                        }),
                ),
                ("tags", JsonValue::Array(matching_tags)),
                ("summary", summary_json(&entry.summary)),
            ])
        })
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("oplog")),
        ("ok", JsonValue::Bool(true)),
        (
            "pending",
            pending.map_or(JsonValue::Null, |p| pending_summary_json::<&[u8]>(p, &[])),
        ),
        ("horizon", opt_str_owned(horizon.map(ContentId::to_hex))),
        ("entries", JsonValue::Array(rendered_entries)),
    ])
}

pub(crate) fn storage_json(report: &StorageReport) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("storage")),
        ("ok", JsonValue::Bool(true)),
        ("cas_count", JsonValue::Uint(report.cas_count)),
        ("cas_bytes", JsonValue::Uint(report.cas_bytes)),
        ("views_count", JsonValue::Uint(report.views_count)),
        ("views_bytes", JsonValue::Uint(report.views_bytes)),
        ("operations_count", JsonValue::Uint(report.operations_count)),
        ("operations_bytes", JsonValue::Uint(report.operations_bytes)),
        (
            "retained_objects_count",
            JsonValue::Uint(report.retained_objects_count),
        ),
        (
            "retained_objects_bytes",
            JsonValue::Uint(report.retained_objects_bytes),
        ),
        ("pending_count", JsonValue::Uint(report.pending_count)),
        ("pending_bytes", JsonValue::Uint(report.pending_bytes)),
        ("tags_count", JsonValue::Uint(report.tags_count)),
        ("tags_bytes", JsonValue::Uint(report.tags_bytes)),
        ("pseudo_count", JsonValue::Uint(report.pseudo_count)),
        ("pseudo_bytes", JsonValue::Uint(report.pseudo_bytes)),
        ("top_count", JsonValue::Uint(report.top_count)),
        ("top_bytes", JsonValue::Uint(report.top_bytes)),
        ("total_count", JsonValue::Uint(report.total_count)),
        ("total_bytes", JsonValue::Uint(report.total_bytes)),
        ("reachable_bytes", JsonValue::Uint(report.reachable_bytes)),
        (
            "unreachable_bytes",
            JsonValue::Uint(report.unreachable_bytes),
        ),
        ("packed_cas_bytes", JsonValue::Uint(report.packed_cas_bytes)),
        ("pack_count", JsonValue::Uint(report.pack_count)),
        ("recipe_count", JsonValue::Uint(report.recipe_count)),
        (
            "dedup_logical_bytes",
            JsonValue::Uint(report.dedup_logical_bytes),
        ),
    ])
}

pub(crate) fn gc_json(
    dry_run: bool,
    before: &StorageReport,
    deletions: &[Deletion],
    horizon: Option<ContentId>,
    after_count: u64,
    after_bytes: u64,
) -> JsonValue {
    let ops = gc::count_namespace(deletions, "operations") as u64;
    let views = gc::count_namespace(deletions, "views") as u64;
    let cas = gc::count_namespace(deletions, "cas") as u64;
    let bytes: u64 = deletions.iter().fold(0, |acc, item| acc + item.bytes);
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("gc")),
        ("ok", JsonValue::Bool(true)),
        ("dry_run", JsonValue::Bool(dry_run)),
        ("operations_removed", JsonValue::Uint(ops)),
        ("views_removed", JsonValue::Uint(views)),
        ("cas_removed", JsonValue::Uint(cas)),
        ("bytes_removed", JsonValue::Uint(bytes)),
        ("before_files", JsonValue::Uint(before.total_count)),
        ("before_bytes", JsonValue::Uint(before.total_bytes)),
        ("after_files", JsonValue::Uint(after_count)),
        ("after_bytes", JsonValue::Uint(after_bytes)),
        ("horizon", opt_str_owned(horizon.map(ContentId::to_hex))),
    ])
}

pub(crate) fn recover_status_json<T: AsRef<[u8]>>(
    pending: Option<&PendingSummary>,
    conflicts: &[T],
) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("recover")),
        ("ok", JsonValue::Bool(true)),
        (
            "pending",
            pending.map_or(JsonValue::Null, |p| pending_summary_json(p, conflicts)),
        ),
    ])
}

pub(crate) fn recover_outcome_json(outcome: &RecoveryOutcome) -> JsonValue {
    let (label, before_view, after_view, operation_id, rescue_view) = match outcome {
        RecoveryOutcome::Clean => ("clean", None, None, None, None),
        RecoveryOutcome::Aborted { before_view } => {
            ("aborted", Some(before_view.to_hex()), None, None, None)
        }
        RecoveryOutcome::RolledBack {
            before_view,
            rescue_view,
        } => (
            "rolled_back",
            Some(before_view.to_hex()),
            None,
            None,
            rescue_view.map(git2_core::recovery::ContentId::to_hex),
        ),
        RecoveryOutcome::Finalized {
            operation_id,
            after_view,
        } => (
            "finalized",
            None,
            Some(after_view.to_hex()),
            Some(operation_id.to_hex()),
            None,
        ),
    };
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("recover")),
        ("ok", JsonValue::Bool(true)),
        ("outcome", JsonValue::string(label)),
        ("before_view", opt_str_owned(before_view)),
        ("after_view", opt_str_owned(after_view)),
        ("operation_id", opt_str_owned(operation_id)),
        ("rescue_view", opt_str_owned(rescue_view)),
    ])
}

pub(crate) fn verify_json(report: &VerifyReport) -> JsonValue {
    let pending = match &report.pending {
        PendingAudit::Clean => JsonValue::obj([("status", JsonValue::string("clean"))]),
        PendingAudit::Active { tx_id, phase } => JsonValue::obj([
            ("status", JsonValue::string("active")),
            ("tx_id", JsonValue::string(tx_id.to_hex())),
            ("phase", JsonValue::string(phase_label(*phase))),
        ]),
        PendingAudit::Delegated { tx_id } => JsonValue::obj([
            ("status", JsonValue::string("delegated")),
            ("tx_id", JsonValue::string(tx_id.to_hex())),
        ]),
        PendingAudit::Corrupt => JsonValue::obj([("status", JsonValue::string("corrupt"))]),
    };
    let issues = report
        .issues
        .iter()
        .map(|issue| {
            JsonValue::obj([
                ("scope", JsonValue::string(issue.scope.as_str())),
                ("message", JsonValue::string(issue.message.as_str())),
            ])
        })
        .collect();
    let warnings = report
        .warnings
        .iter()
        .map(|w| JsonValue::string(w.as_str()))
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("verify")),
        ("ok", JsonValue::Bool(report.is_ok())),
        (
            "object_format",
            opt_str_owned(report.object_format.map(|f| f.to_string())),
        ),
        ("head", opt_str_owned(report.head.map(ContentId::to_hex))),
        (
            "horizon",
            opt_str_owned(report.horizon.map(ContentId::to_hex)),
        ),
        ("chain_length", JsonValue::Uint(report.chain_length as u64)),
        (
            "operations_checked",
            JsonValue::Uint(report.operations_checked as u64),
        ),
        (
            "views_checked",
            JsonValue::Uint(report.views_checked as u64),
        ),
        ("cas_checked", JsonValue::Uint(report.cas_checked as u64)),
        (
            "packs_checked",
            JsonValue::Uint(report.packs_checked as u64),
        ),
        (
            "recipes_checked",
            JsonValue::Uint(report.recipes_checked as u64),
        ),
        (
            "retained_objects_checked",
            JsonValue::Uint(report.retained_objects_checked as u64),
        ),
        ("tags_checked", JsonValue::Uint(report.tags_checked as u64)),
        (
            "unreachable_records",
            JsonValue::Uint(report.unreachable_records as u64),
        ),
        ("pending", pending),
        ("warnings", JsonValue::Array(warnings)),
        ("issues", JsonValue::Array(issues)),
    ])
}

pub(crate) fn diff_git_stat_json(report: &DiffStatReport) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("diff")),
        ("ok", JsonValue::Bool(true)),
        ("mode", JsonValue::string("git")),
        ("files", diff_stat_files_json(report)),
        ("total_added", JsonValue::Uint(report.total_added)),
        ("total_deleted", JsonValue::Uint(report.total_deleted)),
    ])
}

pub(crate) fn diff_view_stat_json(report: &ViewDiffStatReport) -> JsonValue {
    let head_change = report
        .head_change
        .as_ref()
        .map_or(JsonValue::Null, |(a, b)| {
            JsonValue::obj([
                ("old", JsonValue::bytes_field(a.as_slice())),
                ("new", JsonValue::bytes_field(b.as_slice())),
            ])
        });
    let index_change = report.index_change.map_or(JsonValue::Null, |(old, new)| {
        JsonValue::obj([
            ("old", opt_str_owned(old.map(ContentId::to_hex))),
            ("new", opt_str_owned(new.map(ContentId::to_hex))),
        ])
    });
    let ref_changes = report
        .ref_changes
        .iter()
        .map(|rc| {
            JsonValue::obj([
                ("name", JsonValue::bytes_field(rc.name.as_slice())),
                (
                    "old",
                    rc.old
                        .as_ref()
                        .map_or(JsonValue::Null, |v| JsonValue::bytes_field(v.as_slice())),
                ),
                (
                    "new",
                    rc.new
                        .as_ref()
                        .map_or(JsonValue::Null, |v| JsonValue::bytes_field(v.as_slice())),
                ),
            ])
        })
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("diff")),
        ("ok", JsonValue::Bool(true)),
        ("mode", JsonValue::string("view")),
        ("base_view", JsonValue::string(report.base_view.to_hex())),
        (
            "target_view",
            opt_str_owned(report.target_view.map(ContentId::to_hex)),
        ),
        (
            "metadata_changes",
            JsonValue::obj([
                ("head", head_change),
                ("index", index_change),
                ("refs", JsonValue::Array(ref_changes)),
            ]),
        ),
        ("files", diff_stat_files_json(&report.diff_stat)),
        ("total_added", JsonValue::Uint(report.diff_stat.total_added)),
        (
            "total_deleted",
            JsonValue::Uint(report.diff_stat.total_deleted),
        ),
    ])
}

pub(crate) fn show_view_metadata_json(report: &ViewMetadataReport) -> JsonValue {
    let refs = report
        .refs
        .iter()
        .map(|(name, value)| {
            JsonValue::obj([
                ("name", JsonValue::bytes_field(name.as_slice())),
                ("value", JsonValue::bytes_field(value.as_slice())),
            ])
        })
        .collect();
    let files = report
        .files
        .iter()
        .map(|file| {
            JsonValue::obj([
                ("path", JsonValue::bytes_field(file.path.as_slice())),
                ("kind", JsonValue::string(file_kind_label(file.kind))),
                ("mode", JsonValue::string(format!("{:06o}", file.mode))),
                ("content", JsonValue::string(file.content.to_hex())),
            ])
        })
        .collect();
    let tags = report
        .tags
        .iter()
        .map(|t| JsonValue::string(t.as_str()))
        .collect();
    let shallow_oids = report
        .shallow_oids
        .iter()
        .map(|oid| JsonValue::string(oid.to_string()))
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("show")),
        ("ok", JsonValue::Bool(true)),
        ("scope", JsonValue::string("view")),
        ("view_id", JsonValue::string(report.view_id.to_hex())),
        (
            "object_format",
            JsonValue::string(report.object_format.to_string()),
        ),
        ("head", JsonValue::bytes_field(report.head.as_slice())),
        ("index", opt_str_owned(report.index.map(ContentId::to_hex))),
        ("refs", JsonValue::Array(refs)),
        ("files", JsonValue::Array(files)),
        (
            "retained_objects_count",
            JsonValue::Uint(report.retained_objects_count as u64),
        ),
        ("shallow_oids", JsonValue::Array(shallow_oids)),
        ("tags", JsonValue::Array(tags)),
    ])
}

pub(crate) fn show_view_path_json(report: &ViewPathReport) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("show")),
        ("ok", JsonValue::Bool(true)),
        ("scope", JsonValue::string("path")),
        ("view_id", JsonValue::string(report.view_id.to_hex())),
        ("path", JsonValue::bytes_field(report.path.as_slice())),
        ("kind", JsonValue::string(file_kind_label(report.kind))),
        ("mode", JsonValue::string(format!("{:06o}", report.mode))),
        ("content_id", JsonValue::string(report.content_id.to_hex())),
        ("size", JsonValue::Uint(report.content.len() as u64)),
        ("content", JsonValue::bytes_field(&report.content)),
    ])
}

pub(crate) fn checkpoint_json(
    outcome: &ExternalImport,
    message: Option<&[u8]>,
    tag: Option<&str>,
) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("checkpoint")),
        ("ok", JsonValue::Bool(true)),
        ("changed", JsonValue::Bool(outcome.changed)),
        ("view_id", JsonValue::string(outcome.view_id.to_hex())),
        (
            "operation_id",
            JsonValue::string(outcome.operation_id.to_hex()),
        ),
        ("file_count", JsonValue::Uint(outcome.file_count as u64)),
        ("content_bytes", JsonValue::Uint(outcome.content_bytes)),
        (
            "message",
            message.map_or(JsonValue::Null, JsonValue::bytes_field),
        ),
        ("tag", opt_str(tag)),
    ])
}

pub(crate) fn checkpoint_list_tags_json(tags: &[(String, ContentId)]) -> JsonValue {
    let items = tags
        .iter()
        .map(|(name, view_id)| {
            JsonValue::obj([
                ("name", JsonValue::string(name.as_str())),
                ("view_id", JsonValue::string(view_id.to_hex())),
            ])
        })
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("checkpoint")),
        ("ok", JsonValue::Bool(true)),
        ("tags", JsonValue::Array(items)),
    ])
}

pub(crate) fn checkpoint_delete_tag_json(name: &str, view_id: ContentId) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("checkpoint")),
        ("ok", JsonValue::Bool(true)),
        ("deleted_tag", JsonValue::string(name)),
        ("view_id", JsonValue::string(view_id.to_hex())),
    ])
}

pub(crate) fn undo_json(outcome: &UndoOutcome) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("undo")),
        ("ok", JsonValue::Bool(true)),
        (
            "operation_id",
            JsonValue::string(outcome.operation_id.to_hex()),
        ),
        (
            "restored_view",
            JsonValue::string(outcome.restored_view.to_hex()),
        ),
    ])
}

pub(crate) fn redo_json(outcome: &RedoOutcome) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("redo")),
        ("ok", JsonValue::Bool(true)),
        (
            "operation_id",
            JsonValue::string(outcome.operation_id.to_hex()),
        ),
        (
            "restored_view",
            JsonValue::string(outcome.restored_view.to_hex()),
        ),
    ])
}

pub(crate) fn preview_changes_json(command: &'static str, changes: &[Change]) -> JsonValue {
    let items = changes
        .iter()
        .map(|change| {
            JsonValue::obj([
                ("scope", JsonValue::string(change_scope_label(change.scope))),
                ("kind", JsonValue::string(change_kind_label(change.kind))),
                ("path", JsonValue::bytes_field(change.path.as_slice())),
            ])
        })
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string(command)),
        ("ok", JsonValue::Bool(true)),
        ("dry_run", JsonValue::Bool(true)),
        ("changes", JsonValue::Array(items)),
    ])
}

pub(crate) fn restore_view_json(view_id: ContentId, operation_id: ContentId) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("restore")),
        ("ok", JsonValue::Bool(true)),
        ("mode", JsonValue::string("view")),
        ("view_id", JsonValue::string(view_id.to_hex())),
        ("operation_id", JsonValue::string(operation_id.to_hex())),
    ])
}

pub(crate) fn restore_view_paths_json(
    view_id: ContentId,
    outcome: &ViewPathRestoreOutcome,
) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("restore")),
        ("ok", JsonValue::Bool(true)),
        ("mode", JsonValue::string("view_paths")),
        ("view_id", JsonValue::string(view_id.to_hex())),
        (
            "matched_paths",
            JsonValue::Uint(outcome.matched_paths as u64),
        ),
        ("after_view", JsonValue::string(outcome.after_view.to_hex())),
        (
            "operation_id",
            JsonValue::string(outcome.operation_id.to_hex()),
        ),
    ])
}

pub(crate) fn restore_paths_json(outcome: &PathRestoreOutcome) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("restore")),
        ("ok", JsonValue::Bool(true)),
        ("mode", JsonValue::string("paths")),
        (
            "matched_paths",
            JsonValue::Uint(outcome.matched_paths as u64),
        ),
        ("after_view", JsonValue::string(outcome.after_view.to_hex())),
        (
            "operation_id",
            JsonValue::string(outcome.operation_id.to_hex()),
        ),
    ])
}

pub(crate) fn history_json(outcome: &HistoryOutcome) -> JsonValue {
    let status = match outcome.status {
        HistoryStatus::Applied => "applied",
        HistoryStatus::UpToDate => "up_to_date",
        HistoryStatus::Stopped => "stopped",
        HistoryStatus::Aborted => "aborted",
    };
    let conflicts: Vec<JsonValue> = outcome
        .conflicts
        .iter()
        .map(|p| JsonValue::bytes_field(p.as_slice()))
        .collect();
    let ok = outcome.status != HistoryStatus::Stopped;
    let mut entries = vec![
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string(outcome.kind.as_str())),
        ("ok", JsonValue::Bool(ok)),
        ("kind", JsonValue::string(outcome.kind.as_str())),
        ("status", JsonValue::string(status)),
        (
            "before_view",
            JsonValue::string(outcome.before_view.to_hex()),
        ),
        ("after_view", JsonValue::string(outcome.after_view.to_hex())),
        (
            "operation_id",
            opt_str_owned(outcome.operation_id.map(ContentId::to_hex)),
        ),
        ("conflicts", JsonValue::Array(conflicts.clone())),
    ];
    if outcome.status == HistoryStatus::Stopped {
        let cmd = outcome.kind.as_str();
        let recovery_commands = vec![
            JsonValue::string(format!("git2 {cmd} --continue")),
            JsonValue::string(format!("git2 {cmd} --abort")),
        ];
        entries.push((
            "error",
            JsonValue::obj([
                ("code", JsonValue::string("conflict")),
                ("exit_code", JsonValue::Uint(1)),
                (
                    "message",
                    JsonValue::string(format!("{cmd} stopped with conflicts")),
                ),
                ("kind", JsonValue::string(cmd)),
                ("conflicts", JsonValue::Array(conflicts)),
                ("recovery_commands", JsonValue::Array(recovery_commands)),
            ]),
        ));
    }
    JsonValue::obj(entries)
}

pub(crate) fn error_envelope(command: &str, exit_code: u8, err: &anyhow::Error) -> JsonValue {
    let mut message = String::new();
    let _ = write!(message, "{err:#}");
    let core = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<CoreError>());
    let detail = match core {
        Some(CoreError::PendingTransaction(d)) => JsonValue::obj([
            ("code", JsonValue::string("pending_transaction")),
            ("exit_code", JsonValue::Uint(u64::from(EXIT_PENDING))),
            ("message", JsonValue::string(&d.message)),
            ("tx_id", opt_str(d.tx_id.as_deref())),
            ("phase", opt_str(d.phase.as_deref())),
            ("before_view", opt_str(d.before_view.as_deref())),
            ("conflict_state", JsonValue::Bool(d.conflict_state)),
            (
                "recovery_commands",
                JsonValue::Array(vec![
                    JsonValue::string("git2 recover --status"),
                    JsonValue::string("git2 recover"),
                    JsonValue::string("git2 recover --rollback"),
                ]),
            ),
        ]),
        Some(CoreError::Diverged(d)) => {
            let prefix = &d.restore_view[..d.restore_view.len().min(12)];
            JsonValue::obj([
                ("code", JsonValue::string("diverged")),
                ("exit_code", JsonValue::Uint(u64::from(EXIT_DIVERGED))),
                ("message", JsonValue::string(&d.message)),
                ("operation_id", JsonValue::string(&d.operation_id)),
                ("expected_view", opt_str(d.expected_view.as_deref())),
                ("restore_view", JsonValue::string(&d.restore_view)),
                (
                    "diverged_scopes",
                    JsonValue::Array(d.scopes.iter().map(JsonValue::string).collect()),
                ),
                ("external_git", JsonValue::Bool(d.external_git)),
                (
                    "recovery_commands",
                    JsonValue::Array(vec![JsonValue::string(format!(
                        "git2 restore --view {prefix}"
                    ))]),
                ),
            ])
        }
        Some(CoreError::HorizonReached(d)) => {
            let prefix = &d.restore_view[..d.restore_view.len().min(12)];
            JsonValue::obj([
                ("code", JsonValue::string("horizon_reached")),
                ("exit_code", JsonValue::Uint(u64::from(EXIT_HORIZON))),
                ("message", JsonValue::string(&d.message)),
                ("operation_id", JsonValue::string(&d.operation_id)),
                ("restore_view", JsonValue::string(&d.restore_view)),
                (
                    "recovery_commands",
                    JsonValue::Array(vec![JsonValue::string(format!(
                        "git2 restore --view {prefix}"
                    ))]),
                ),
            ])
        }
        Some(CoreError::CorruptRecovery(_) | CoreError::CorruptObject(_)) => JsonValue::obj([
            ("code", JsonValue::string("corrupt_recovery")),
            ("exit_code", JsonValue::Uint(u64::from(EXIT_CORRUPT))),
            ("message", JsonValue::string(message)),
            (
                "recovery_commands",
                JsonValue::Array(vec![JsonValue::string("git2 verify --json")]),
            ),
        ]),
        _ => JsonValue::obj([
            ("code", JsonValue::string("error")),
            ("exit_code", JsonValue::Uint(u64::from(exit_code))),
            ("message", JsonValue::string(message)),
            ("recovery_commands", JsonValue::Array(Vec::new())),
        ]),
    };
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string(command)),
        ("ok", JsonValue::Bool(false)),
        ("error", detail),
    ])
}

fn diff_stat_files_json(report: &DiffStatReport) -> JsonValue {
    let items = report
        .files
        .iter()
        .map(|entry| {
            JsonValue::obj([
                ("path", JsonValue::bytes_field(entry.path.as_slice())),
                ("added", JsonValue::Uint(u64::from(entry.added))),
                ("deleted", JsonValue::Uint(u64::from(entry.deleted))),
                ("binary", JsonValue::Bool(entry.binary)),
                (
                    "old_mode",
                    opt_str_owned(entry.old_mode.map(|m| format!("{m:06o}"))),
                ),
                (
                    "new_mode",
                    opt_str_owned(entry.new_mode.map(|m| format!("{m:06o}"))),
                ),
            ])
        })
        .collect();
    JsonValue::Array(items)
}

fn summary_json(summary: &ChangeSummary) -> JsonValue {
    JsonValue::obj([
        ("files_added", bytes_array(&summary.files_added)),
        ("files_modified", bytes_array(&summary.files_modified)),
        ("files_removed", bytes_array(&summary.files_removed)),
        ("index_changed", JsonValue::Bool(summary.index_changed)),
        ("refs_added", bytes_array(&summary.refs_added)),
        ("refs_updated", bytes_array(&summary.refs_updated)),
        ("refs_deleted", bytes_array(&summary.refs_deleted)),
        ("head_moved", JsonValue::Bool(summary.head_moved)),
        ("shallow_changed", JsonValue::Bool(summary.shallow_changed)),
    ])
}

fn bytes_array<T: AsRef<[u8]>>(items: &[T]) -> JsonValue {
    JsonValue::Array(
        items
            .iter()
            .map(|item| JsonValue::bytes_field(item.as_ref()))
            .collect(),
    )
}

fn pending_summary_json<T: AsRef<[u8]>>(summary: &PendingSummary, conflicts: &[T]) -> JsonValue {
    JsonValue::obj([
        ("tx_id", JsonValue::string(summary.tx_id.to_hex())),
        ("phase", JsonValue::string(phase_label(summary.phase))),
        (
            "command",
            JsonValue::bytes_field(summary.command.as_slice()),
        ),
        (
            "before_view",
            JsonValue::string(summary.before_view.to_hex()),
        ),
        (
            "target_view",
            JsonValue::string(summary.target_view.to_hex()),
        ),
        ("next_action", JsonValue::Uint(summary.next_action as u64)),
        (
            "total_actions",
            JsonValue::Uint(summary.total_actions as u64),
        ),
        (
            "operation_id",
            JsonValue::string(summary.operation_id.to_hex()),
        ),
        ("conflict_state", JsonValue::Bool(summary.conflict_state)),
        ("conflicts", bytes_array(conflicts)),
    ])
}

const fn status_code_label(code: StatusCode) -> &'static str {
    match code {
        StatusCode::Added => "added",
        StatusCode::Modified => "modified",
        StatusCode::Deleted => "deleted",
        StatusCode::TypeChanged => "type_changed",
        StatusCode::Renamed => "renamed",
        StatusCode::Copied => "copied",
        StatusCode::Unmerged => "unmerged",
        StatusCode::Untracked => "untracked",
        StatusCode::Ignored => "ignored",
    }
}

const fn file_kind_label(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Regular => "regular",
        FileKind::Executable => "executable",
        FileKind::Symlink => "symlink",
    }
}

const fn change_scope_label(scope: ChangeScope) -> &'static str {
    match scope {
        ChangeScope::Object => "object",
        ChangeScope::Worktree => "worktree",
        ChangeScope::Directory => "directory",
        ChangeScope::Index => "index",
        ChangeScope::Ref => "ref",
        ChangeScope::PackedRefs => "packed_refs",
        ChangeScope::Head => "head",
        ChangeScope::Shallow => "shallow",
        ChangeScope::PseudoFile => "pseudo_file",
    }
}

const fn change_kind_label(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Rehydrate => "rehydrate",
        ChangeKind::Add => "add",
        ChangeKind::Replace => "replace",
        ChangeKind::Remove => "remove",
    }
}

fn opt_str(value: Option<&str>) -> JsonValue {
    value.map_or(JsonValue::Null, JsonValue::string)
}

fn opt_str_owned(value: Option<String>) -> JsonValue {
    value.map_or(JsonValue::Null, JsonValue::String)
}

pub(crate) fn migrate_json(outcome: &MigrateOutcome, dry_run: bool) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("sidecar")),
        ("subcommand", JsonValue::string("migrate")),
        ("ok", JsonValue::Bool(true)),
        ("dry_run", JsonValue::Bool(dry_run)),
        (
            "from_format",
            JsonValue::Uint(u64::from(outcome.from_format)),
        ),
        ("to_format", JsonValue::Uint(u64::from(outcome.to_format))),
        (
            "already_migrated",
            JsonValue::Bool(outcome.already_migrated),
        ),
        (
            "packed_records",
            JsonValue::Uint(outcome.packed_records as u64),
        ),
        ("bytes_before", JsonValue::Uint(outcome.bytes_before)),
        ("bytes_after", JsonValue::Uint(outcome.bytes_after)),
    ])
}

pub(crate) fn repack_json(report: &RepackReport, dry_run: bool) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("repack")),
        ("ok", JsonValue::Bool(true)),
        ("dry_run", JsonValue::Bool(dry_run)),
        (
            "pack_id",
            opt_str_owned(report.pack_id.as_ref().map(ToString::to_string)),
        ),
        (
            "objects_packed",
            JsonValue::Uint(report.objects_packed as u64),
        ),
        (
            "delta_objects",
            JsonValue::Uint(report.delta_objects as u64),
        ),
        ("loose_pruned", JsonValue::Uint(report.loose_pruned as u64)),
        (
            "old_packs_pruned",
            JsonValue::Uint(report.old_packs_pruned as u64),
        ),
        ("bytes_written", JsonValue::Uint(report.bytes_written)),
    ])
}

pub(crate) fn maintenance_json(report: &MaintenanceReport, dry_run: bool) -> JsonValue {
    let repack_val = report.repack.as_ref().map_or(JsonValue::Null, |r| {
        JsonValue::obj([
            (
                "pack_id",
                opt_str_owned(r.pack_id.as_ref().map(ToString::to_string)),
            ),
            ("objects_packed", JsonValue::Uint(r.objects_packed as u64)),
            ("delta_objects", JsonValue::Uint(r.delta_objects as u64)),
            ("loose_pruned", JsonValue::Uint(r.loose_pruned as u64)),
            (
                "old_packs_pruned",
                JsonValue::Uint(r.old_packs_pruned as u64),
            ),
            ("bytes_written", JsonValue::Uint(r.bytes_written)),
        ])
    });
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("maintenance")),
        ("ok", JsonValue::Bool(true)),
        ("dry_run", JsonValue::Bool(dry_run)),
        ("repack", repack_val),
        (
            "sidecar_packed_records",
            JsonValue::Uint(report.sidecar_packed_records as u64),
        ),
        (
            "sidecar_bytes_before",
            JsonValue::Uint(report.sidecar_bytes_before),
        ),
        (
            "sidecar_bytes_after",
            JsonValue::Uint(report.sidecar_bytes_after),
        ),
        ("verified", JsonValue::Bool(report.verified)),
    ])
}

pub(crate) fn watch_status_json(status: &WatchStatus) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("watch")),
        ("subcommand", JsonValue::string("status")),
        ("ok", JsonValue::Bool(true)),
        ("running", JsonValue::Bool(status.running)),
        (
            "pid",
            status
                .pid
                .map_or(JsonValue::Null, |p| JsonValue::Uint(u64::from(p))),
        ),
        ("epoch", JsonValue::Uint(status.epoch)),
        (
            "checkpoints_recorded",
            JsonValue::Uint(status.checkpoints_recorded),
        ),
        ("queries_served", JsonValue::Uint(status.queries_served)),
        ("watch_count", JsonValue::Uint(status.watch_count as u64)),
    ])
}

pub(crate) fn watch_stop_json(stopped: bool) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("watch")),
        ("subcommand", JsonValue::string("stop")),
        ("ok", JsonValue::Bool(true)),
        ("stopped", JsonValue::Bool(stopped)),
    ])
}

pub(crate) fn watch_summary_json(summary: &WatchSummary) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("watch")),
        ("ok", JsonValue::Bool(true)),
        (
            "checkpoints_recorded",
            JsonValue::Uint(summary.checkpoints_recorded),
        ),
        ("queries_served", JsonValue::Uint(summary.queries_served)),
        ("overflows", JsonValue::Uint(summary.overflows)),
    ])
}

pub(crate) fn absorb_json(outcome: &git2_core::absorb::AbsorbOutcome, dry_run: bool) -> JsonValue {
    let assignments = outcome
        .plan
        .assignments
        .iter()
        .map(|a| {
            JsonValue::obj([
                ("path", JsonValue::bytes_field(a.path.as_slice())),
                ("hunk_header", JsonValue::string(&a.hunk_header)),
                ("target_commit", JsonValue::string(a.target_commit.to_hex())),
                ("target_subject", JsonValue::string(&a.target_subject)),
            ])
        })
        .collect();
    let skipped = outcome
        .plan
        .skipped
        .iter()
        .map(|s| {
            JsonValue::obj([
                ("path", JsonValue::bytes_field(s.path.as_slice())),
                ("hunk_header", JsonValue::string(&s.hunk_header)),
                ("reason", JsonValue::string(&s.reason)),
                (
                    "competing_commits",
                    JsonValue::Array(
                        s.competing_commits
                            .iter()
                            .map(|c| JsonValue::string(c.to_hex()))
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("absorb")),
        ("ok", JsonValue::Bool(true)),
        ("dry_run", JsonValue::Bool(dry_run)),
        ("assignments", JsonValue::Array(assignments)),
        ("skipped", JsonValue::Array(skipped)),
        (
            "created_commits",
            JsonValue::Array(
                outcome
                    .created_commits
                    .iter()
                    .map(|c| JsonValue::string(c.to_hex()))
                    .collect(),
            ),
        ),
        (
            "rewritten_head",
            opt_str_owned(
                outcome
                    .rewritten_head
                    .map(git2_core::object::GitOid::to_hex),
            ),
        ),
        (
            "operation_id",
            opt_str_owned(outcome.operation_id.map(ContentId::to_hex)),
        ),
    ])
}

pub(crate) fn restack_json(
    outcome: &git2_core::restack::RestackOutcome,
    dry_run: bool,
) -> JsonValue {
    let ok = outcome.status != HistoryStatus::Stopped;
    let status = match outcome.status {
        HistoryStatus::Applied => "applied",
        HistoryStatus::UpToDate => "up_to_date",
        HistoryStatus::Stopped => "stopped",
        HistoryStatus::Aborted => "aborted",
    };
    let steps = outcome
        .plan
        .steps
        .iter()
        .map(|s| {
            JsonValue::obj([
                ("branch", JsonValue::bytes_field(s.branch.as_slice())),
                ("old_tip", JsonValue::string(s.old_tip.to_hex())),
                ("old_base", JsonValue::string(s.old_base.to_hex())),
                ("new_base", JsonValue::string(s.new_base.to_hex())),
                (
                    "commits_to_replay",
                    JsonValue::Uint(s.commits_to_replay as u64),
                ),
            ])
        })
        .collect();
    let updated = outcome
        .updated_branches
        .iter()
        .map(|(b, old, new)| {
            JsonValue::obj([
                ("branch", JsonValue::bytes_field(b.as_slice())),
                ("old_oid", JsonValue::string(old.to_hex())),
                ("new_oid", JsonValue::string(new.to_hex())),
            ])
        })
        .collect();
    let conflicts = outcome
        .conflicts
        .iter()
        .map(|p| JsonValue::bytes_field(p.as_slice()))
        .collect();
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("restack")),
        ("ok", JsonValue::Bool(ok)),
        ("dry_run", JsonValue::Bool(dry_run)),
        ("status", JsonValue::string(status)),
        ("steps", JsonValue::Array(steps)),
        ("updated_branches", JsonValue::Array(updated)),
        ("conflicts", JsonValue::Array(conflicts)),
        (
            "operation_id",
            opt_str_owned(outcome.operation_id.map(ContentId::to_hex)),
        ),
    ])
}

pub(crate) fn split_json(outcome: &git2_core::split::SplitOutcome, dry_run: bool) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("split")),
        (
            "ok",
            JsonValue::Bool(outcome.status != HistoryStatus::Stopped),
        ),
        ("dry_run", JsonValue::Bool(dry_run)),
        (
            "target_oid",
            JsonValue::string(outcome.plan.target_oid.to_hex()),
        ),
        (
            "first_paths",
            JsonValue::Array(
                outcome
                    .plan
                    .first_paths
                    .iter()
                    .map(|p| JsonValue::bytes_field(p.as_slice()))
                    .collect(),
            ),
        ),
        (
            "second_paths",
            JsonValue::Array(
                outcome
                    .plan
                    .second_paths
                    .iter()
                    .map(|p| JsonValue::bytes_field(p.as_slice()))
                    .collect(),
            ),
        ),
        (
            "first_oid",
            opt_str_owned(outcome.first_oid.map(git2_core::object::GitOid::to_hex)),
        ),
        (
            "second_oid",
            opt_str_owned(outcome.second_oid.map(git2_core::object::GitOid::to_hex)),
        ),
        (
            "new_head",
            opt_str_owned(outcome.new_head.map(git2_core::object::GitOid::to_hex)),
        ),
        (
            "operation_id",
            opt_str_owned(outcome.operation_id.map(ContentId::to_hex)),
        ),
    ])
}

pub(crate) fn squash_json(outcome: &git2_core::squash::SquashOutcome, dry_run: bool) -> JsonValue {
    JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("command", JsonValue::string("squash")),
        (
            "ok",
            JsonValue::Bool(outcome.status != HistoryStatus::Stopped),
        ),
        ("dry_run", JsonValue::Bool(dry_run)),
        (
            "base_commit",
            JsonValue::string(outcome.plan.base_commit.to_hex()),
        ),
        (
            "folded_commits",
            JsonValue::Array(
                outcome
                    .plan
                    .folded_commits
                    .iter()
                    .map(|o| JsonValue::string(o.to_hex()))
                    .collect(),
            ),
        ),
        ("staged_into", JsonValue::Bool(outcome.plan.staged_into)),
        (
            "new_commit",
            opt_str_owned(outcome.new_commit.map(git2_core::object::GitOid::to_hex)),
        ),
        (
            "new_head",
            opt_str_owned(outcome.new_head.map(git2_core::object::GitOid::to_hex)),
        ),
        (
            "operation_id",
            opt_str_owned(outcome.operation_id.map(ContentId::to_hex)),
        ),
    ])
}
