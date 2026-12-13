//! Zero-overhead protocol trace capture and TLA+ trace export.
//!
//! When inactive (the default in normal CLI and library execution), trace
//! emission checks one relaxed `AtomicBool` and allocates nothing. Integration
//! tests and `scripts/verify-tla.sh` enable tracing explicitly to verify real
//! failpoint/recover runs against all TLA+ specifications under `spec/tla/`.

use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::json::{JsonValue, SCHEMA_VERSION};

static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static TRACE_BUFFER: Mutex<Vec<TraceEvent>> = Mutex::new(Vec::new());
static TRACE_TX_SESSION: Mutex<TxSession> = Mutex::new(TxSession::new());
static CAPTURE_SERIALIZE: Mutex<()> = Mutex::new(());

thread_local! {
    static THREAD_TRACING: Cell<bool> = const { Cell::new(false) };
}

#[derive(Debug, Clone, Copy)]
struct TxSession {
    tx_round: usize,
    applied_count: usize,
    op_written: bool,
    head_updated: bool,
}

impl TxSession {
    const fn new() -> Self {
        Self {
            tx_round: 0,
            applied_count: 0,
            op_written: false,
            head_updated: false,
        }
    }
}

/// Serializable state snapshot matching `spec/tla/PendingTransaction.tla`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TxTraceState {
    pub event: &'static str,
    pub phase: &'static str,
    pub next_action: usize,
    pub total_actions: usize,
    pub applied_count: usize,
    pub head_updated: bool,
    pub op_written: bool,
    pub pending_present: bool,
    pub before_durable: bool,
    pub tx_round: usize,
}

/// Serializable state snapshot matching `spec/tla/GcHorizon.tla`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcHorizonTraceState {
    pub event: &'static str,
    pub horizon: usize,
    pub gc_phase: &'static str,
    pub live_ops: Vec<usize>,
    pub live_views: Vec<usize>,
    pub live_cas: Vec<usize>,
}

/// Serializable state snapshot matching `spec/tla/SidecarMigrate.tla`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarMigrateTraceState {
    pub event: &'static str,
    pub format_marker: &'static str,
    pub migrate_marker: &'static str,
    pub dirs_ready: bool,
    pub loose_cas: Vec<usize>,
    pub packed_recipes: Vec<usize>,
    pub phase: &'static str,
}

/// Serializable state snapshot matching `spec/tla/PackedCasGc.tla`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedCasGcTraceState {
    pub event: &'static str,
    pub gc_phase: &'static str,
    pub live_recipes: Vec<&'static str>,
    pub has_p1: bool,
    pub has_p2: bool,
    pub has_p_new: bool,
}

/// Abstract table record matching `spec/tla/ReftableStack.tla`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReftableTraceTable {
    pub ref_a: &'static str,
    pub ref_b: &'static str,
    pub has_l1: bool,
}

impl ReftableTraceTable {
    /// Empty table (`"absent"` for every ref, empty log set).
    pub const EMPTY: Self = Self {
        ref_a: "absent",
        ref_b: "absent",
        has_l1: false,
    };
}

/// Serializable state snapshot matching `spec/tla/ReftableStack.tla`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReftableStackTraceState {
    pub event: &'static str,
    pub stack: Vec<ReftableTraceTable>,
    pub logical_a: &'static str,
    pub logical_b: &'static str,
    pub logical_l1: bool,
    pub state: &'static str,
    pub pending: ReftableTraceTable,
}

/// Serializable state snapshot matching `spec/tla/NativeMergeSequencer.tla`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SequencerTraceState {
    pub event: &'static str,
    pub state: &'static str,
    pub pending_present: bool,
    pub before_durable: bool,
    pub conflict_present: bool,
    pub repo_view: &'static str,
    pub refs_published: bool,
    pub rr_cache_intact: bool,
    pub ops_appended: usize,
    pub steps_remaining: usize,
}

/// Raw runtime transition markers emitted by `gc.rs`, `migrate.rs`, `reftable.rs`, and `sequencer.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolHookEvent {
    GcHorizonStep {
        event: &'static str,
        namespace: Option<&'static str>,
        horizon_set: bool,
    },
    SidecarMigrateStep {
        event: &'static str,
        format: &'static str,
        marker_present: bool,
        dirs_ready: bool,
        packed_count: usize,
        cleaned_count: usize,
    },
    PackedCasGcStep {
        event: &'static str,
        packs_written: usize,
        recipes_deleted: usize,
        packs_removed: usize,
    },
    ReftableStep {
        event: &'static str,
        table_count: usize,
    },
    SequencerStep {
        event: &'static str,
        state: &'static str,
        conflict: bool,
        refs_published: bool,
        steps_remaining: usize,
    },
}

/// Structured protocol transition emitted during runtime failpoint/recovery runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceEvent {
    Tx(TxTraceState),
    Delegated {
        event: &'static str,
        state: &'static str,
        delegated_present: bool,
        conflict_state: bool,
    },
    Gc {
        event: &'static str,
        phase: &'static str,
        horizon_set: bool,
        target_namespace: Option<&'static str>,
    },
    Lock {
        event: &'static str,
        lock_owner: &'static str,
        retries: usize,
    },
    Hook(ProtocolHookEvent),
}

impl TraceEvent {
    /// Encode one protocol event as canonical JSON.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Tx(s) => JsonValue::obj([
                ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                ("protocol", JsonValue::string("pending_transaction")),
                ("event", JsonValue::string(s.event)),
                ("phase", JsonValue::string(s.phase)),
                ("next_action", JsonValue::Uint(s.next_action as u64)),
                ("total_actions", JsonValue::Uint(s.total_actions as u64)),
                ("applied_count", JsonValue::Uint(s.applied_count as u64)),
                ("head_updated", JsonValue::Bool(s.head_updated)),
                ("op_written", JsonValue::Bool(s.op_written)),
                ("pending_present", JsonValue::Bool(s.pending_present)),
                ("before_durable", JsonValue::Bool(s.before_durable)),
                ("tx_round", JsonValue::Uint(s.tx_round as u64)),
            ]),
            Self::Delegated {
                event,
                state,
                delegated_present,
                conflict_state,
            } => JsonValue::obj([
                ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                ("protocol", JsonValue::string("delegated_history")),
                ("event", JsonValue::string(*event)),
                ("state", JsonValue::string(*state)),
                ("delegated_present", JsonValue::Bool(*delegated_present)),
                ("conflict_state", JsonValue::Bool(*conflict_state)),
            ]),
            Self::Gc {
                event,
                phase,
                horizon_set,
                target_namespace,
            } => JsonValue::obj([
                ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                ("protocol", JsonValue::string("gc_horizon")),
                ("event", JsonValue::string(*event)),
                ("phase", JsonValue::string(*phase)),
                ("horizon_set", JsonValue::Bool(*horizon_set)),
                (
                    "target_namespace",
                    target_namespace.map_or(JsonValue::Null, JsonValue::string),
                ),
            ]),
            Self::Lock {
                event,
                lock_owner,
                retries,
            } => JsonValue::obj([
                ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                ("protocol", JsonValue::string("lock_concurrency")),
                ("event", JsonValue::string(*event)),
                ("lock_owner", JsonValue::string(*lock_owner)),
                ("retries", JsonValue::Uint(*retries as u64)),
            ]),
            Self::Hook(hook) => match hook {
                ProtocolHookEvent::GcHorizonStep {
                    event,
                    namespace,
                    horizon_set,
                } => JsonValue::obj([
                    ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                    ("protocol", JsonValue::string("gc_horizon_step")),
                    ("event", JsonValue::string(*event)),
                    (
                        "namespace",
                        namespace.map_or(JsonValue::Null, JsonValue::string),
                    ),
                    ("horizon_set", JsonValue::Bool(*horizon_set)),
                ]),
                ProtocolHookEvent::SidecarMigrateStep {
                    event,
                    format,
                    marker_present,
                    dirs_ready,
                    packed_count,
                    cleaned_count,
                } => JsonValue::obj([
                    ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                    ("protocol", JsonValue::string("sidecar_migrate")),
                    ("event", JsonValue::string(*event)),
                    ("format", JsonValue::string(*format)),
                    ("marker_present", JsonValue::Bool(*marker_present)),
                    ("dirs_ready", JsonValue::Bool(*dirs_ready)),
                    ("packed_count", JsonValue::Uint(*packed_count as u64)),
                    ("cleaned_count", JsonValue::Uint(*cleaned_count as u64)),
                ]),
                ProtocolHookEvent::PackedCasGcStep {
                    event,
                    packs_written,
                    recipes_deleted,
                    packs_removed,
                } => JsonValue::obj([
                    ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                    ("protocol", JsonValue::string("packed_cas_gc")),
                    ("event", JsonValue::string(*event)),
                    ("packs_written", JsonValue::Uint(*packs_written as u64)),
                    ("recipes_deleted", JsonValue::Uint(*recipes_deleted as u64)),
                    ("packs_removed", JsonValue::Uint(*packs_removed as u64)),
                ]),
                ProtocolHookEvent::ReftableStep { event, table_count } => JsonValue::obj([
                    ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                    ("protocol", JsonValue::string("reftable_stack")),
                    ("event", JsonValue::string(*event)),
                    ("table_count", JsonValue::Uint(*table_count as u64)),
                ]),
                ProtocolHookEvent::SequencerStep {
                    event,
                    state,
                    conflict,
                    refs_published,
                    steps_remaining,
                } => JsonValue::obj([
                    ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
                    ("protocol", JsonValue::string("native_merge_sequencer")),
                    ("event", JsonValue::string(*event)),
                    ("state", JsonValue::string(*state)),
                    ("conflict", JsonValue::Bool(*conflict)),
                    ("refs_published", JsonValue::Bool(*refs_published)),
                    ("steps_remaining", JsonValue::Uint(*steps_remaining as u64)),
                ]),
            },
        }
    }
}

/// Exclusive RAII guard that captures protocol trace events in the current process.
pub struct TraceCaptureGuard {
    _serialize: MutexGuard<'static, ()>,
}

impl TraceCaptureGuard {
    /// Start capturing protocol transitions into a clean trace buffer.
    ///
    /// Multiple captures serialize on an internal mutex so parallel tests never interleave events.
    pub fn start() -> Self {
        let lock = CAPTURE_SERIALIZE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut buf = TRACE_BUFFER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buf.clear();
        let mut session = TRACE_TX_SESSION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *session = TxSession::new();
        drop(session);
        THREAD_TRACING.with(|c| c.set(true));
        TRACE_ENABLED.store(true, Ordering::Release);
        Self { _serialize: lock }
    }

    /// Stop capturing and return all recorded protocol events in order.
    #[must_use]
    pub fn finish(self) -> Vec<TraceEvent> {
        THREAD_TRACING.with(|c| c.set(false));
        TRACE_ENABLED.store(false, Ordering::Release);
        let mut buf = TRACE_BUFFER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *buf)
    }
}

impl Drop for TraceCaptureGuard {
    fn drop(&mut self) {
        THREAD_TRACING.with(|c| c.set(false));
        TRACE_ENABLED.store(false, Ordering::Release);
        if let Ok(mut buf) = TRACE_BUFFER.lock() {
            buf.clear();
        }
    }
}

/// Record a protocol event if tracing is active. Zero allocations when disabled.
#[inline]
pub(crate) fn emit(build: impl FnOnce() -> TraceEvent) {
    if !TRACE_ENABLED.load(Ordering::Relaxed) || !THREAD_TRACING.with(Cell::get) {
        return;
    }
    if let Ok(mut buf) = TRACE_BUFFER.lock() {
        buf.push(build());
    }
}

/// Record a zero-overhead protocol hook event when tracing is active.
#[inline]
pub(crate) fn emit_hook(build: impl FnOnce() -> ProtocolHookEvent) {
    emit(|| TraceEvent::Hook(build()));
}

#[inline]
fn emit_tx(
    event: &'static str,
    phase: &'static str,
    next_action: usize,
    total_actions: usize,
    pending_present: bool,
    update: impl FnOnce(&mut TxSession) -> bool,
) {
    if !TRACE_ENABLED.load(Ordering::Relaxed)
        || !THREAD_TRACING.with(Cell::get)
        || total_actions == 0
    {
        return;
    }
    let Ok(mut session) = TRACE_TX_SESSION.lock() else {
        return;
    };
    if !update(&mut session) {
        return;
    }
    let snapshot = TxTraceState {
        event,
        phase,
        next_action,
        total_actions,
        applied_count: session.applied_count,
        head_updated: session.head_updated,
        op_written: session.op_written,
        pending_present,
        before_durable: true,
        tx_round: session.tx_round,
    };
    drop(session);
    if let Ok(mut buf) = TRACE_BUFFER.lock() {
        buf.push(TraceEvent::Tx(snapshot));
    }
}

pub(crate) fn tx_prepare(total_actions: usize) {
    emit_tx("prepare", "Prepared", 0, total_actions, true, |s| {
        s.tx_round += 1;
        s.applied_count = 0;
        s.op_written = false;
        s.head_updated = false;
        true
    });
}

pub(crate) fn tx_enter_applying(total_actions: usize) {
    emit_tx("enter_applying", "Applying", 0, total_actions, true, |_| {
        true
    });
}

pub(crate) fn tx_apply_step(next_action: usize, total_actions: usize) {
    emit_tx(
        "apply_step",
        "Applying",
        next_action,
        total_actions,
        true,
        |s| {
            s.applied_count = next_action.min(total_actions);
            true
        },
    );
}

pub(crate) fn tx_enter_finalizing(total_actions: usize) {
    emit_tx(
        "enter_finalizing",
        "Finalizing",
        total_actions,
        total_actions,
        true,
        |_| true,
    );
}

pub(crate) fn tx_write_operation(total_actions: usize) {
    emit_tx(
        "write_operation",
        "Finalizing",
        total_actions,
        total_actions,
        true,
        |s| {
            if s.op_written {
                return false;
            }
            s.op_written = true;
            true
        },
    );
}

pub(crate) fn tx_publish_head(total_actions: usize) {
    emit_tx(
        "publish_head",
        "Finalizing",
        total_actions,
        total_actions,
        true,
        |s| {
            if s.head_updated {
                return false;
            }
            s.head_updated = true;
            true
        },
    );
}

pub(crate) fn tx_mark_committed(total_actions: usize) {
    emit_tx(
        "mark_committed",
        "Committed",
        total_actions,
        total_actions,
        true,
        |_| true,
    );
}

pub(crate) fn tx_cleanup_pending(total_actions: usize) {
    emit_tx("cleanup_pending", "None", 0, total_actions, false, |_| true);
}

pub(crate) fn tx_recover_abort_prepared(total_actions: usize) {
    emit_tx(
        "recover_abort_prepared",
        "None",
        0,
        total_actions,
        false,
        |_| true,
    );
}

pub(crate) fn tx_recover_abort_unapplied(total_actions: usize) {
    emit_tx(
        "recover_abort_unapplied",
        "None",
        0,
        total_actions,
        false,
        |_| true,
    );
}

pub(crate) fn tx_recover_cleanup_head(total_actions: usize) {
    emit_tx(
        "recover_cleanup_head",
        "None",
        0,
        total_actions,
        false,
        |_| true,
    );
}

pub(crate) fn tx_rollback_reverse(phase: &'static str, next_action: usize, total_actions: usize) {
    emit_tx(
        "rollback_reverse",
        phase,
        next_action,
        total_actions,
        true,
        |s| {
            if s.applied_count == 0 {
                return false;
            }
            s.applied_count -= 1;
            s.op_written = false;
            true
        },
    );
}

pub(crate) fn tx_rollback_finish(total_actions: usize) {
    emit_tx("rollback_finish", "None", 0, total_actions, false, |s| {
        s.op_written = false;
        true
    });
}

/// Format a `PendingTransaction` trace sequence as TLA+ `PendingTransactionTraceData.tla`.
#[must_use]
pub fn format_pending_trace_tla(max_actions: usize, steps: &[TxTraceState]) -> String {
    let bound = max_actions.max(1);
    let mut full: Vec<TxTraceState> = Vec::with_capacity(steps.len() + 1);
    let needs_init = steps
        .first()
        .is_none_or(|first| first.phase != "None" || first.tx_round != 0);
    if needs_init {
        full.push(TxTraceState {
            event: "init",
            phase: "None",
            next_action: 0,
            total_actions: bound,
            applied_count: 0,
            head_updated: false,
            op_written: false,
            pending_present: false,
            before_durable: true,
            tx_round: 0,
        });
    }
    full.extend(steps.iter().cloned());

    let mut out = String::new();
    let _ = writeln!(
        out,
        "------------------- MODULE PendingTransactionTraceData -------------------"
    );
    let _ = writeln!(out, "TraceMaxActions == {bound}");
    let _ = writeln!(out, "Trace == <<");
    for (idx, step) in full.iter().enumerate() {
        let comma = if idx + 1 == full.len() { "" } else { "," };
        let _ = writeln!(
            out,
            "  [phase |-> {:?}, next_action |-> {}, total_actions |-> {}, applied_count |-> {}, head_updated |-> {}, op_written |-> {}, pending_present |-> {}, before_durable |-> {}, tx_round |-> {}]{comma}",
            step.phase,
            step.next_action,
            step.total_actions,
            step.applied_count,
            tla_bool(step.head_updated),
            tla_bool(step.op_written),
            tla_bool(step.pending_present),
            tla_bool(step.before_durable),
            step.tx_round,
        );
    }
    let _ = writeln!(out, ">>");
    let _ = writeln!(
        out,
        "=========================================================================="
    );
    out
}

/// Format a `GcHorizon` trace sequence as TLA+ `GcHorizonTraceData.tla`.
#[must_use]
pub fn format_gc_horizon_trace_tla(steps: &[GcHorizonTraceState]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "---------------------- MODULE GcHorizonTraceData ----------------------"
    );
    let _ = writeln!(out, "Trace == <<");
    for (idx, s) in steps.iter().enumerate() {
        let comma = if idx + 1 == steps.len() { "" } else { "," };
        let _ = writeln!(
            out,
            "  [horizon |-> {}, gc_phase |-> {:?}, live_ops |-> {}, live_views |-> {}, live_cas |-> {}]{comma}",
            s.horizon,
            s.gc_phase,
            tla_int_set(&s.live_ops),
            tla_int_set(&s.live_views),
            tla_int_set(&s.live_cas),
        );
    }
    let _ = writeln!(out, ">>");
    let _ = writeln!(
        out,
        "======================================================================="
    );
    out
}

/// Format a `SidecarMigrate` trace sequence as TLA+ `SidecarMigrateTraceData.tla`.
#[must_use]
pub fn format_sidecar_migrate_trace_tla(steps: &[SidecarMigrateTraceState]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "-------------------- MODULE SidecarMigrateTraceData --------------------"
    );
    let _ = writeln!(out, "Trace == <<");
    for (idx, s) in steps.iter().enumerate() {
        let comma = if idx + 1 == steps.len() { "" } else { "," };
        let _ = writeln!(
            out,
            "  [formatMarker |-> {:?}, migrateMarker |-> {:?}, dirsReady |-> {}, looseCas |-> {}, packedRecipes |-> {}, phase |-> {:?}]{comma}",
            s.format_marker,
            s.migrate_marker,
            tla_bool(s.dirs_ready),
            tla_int_set(&s.loose_cas),
            tla_int_set(&s.packed_recipes),
            s.phase,
        );
    }
    let _ = writeln!(out, ">>");
    let _ = writeln!(
        out,
        "========================================================================"
    );
    out
}

/// Format a `PackedCasGc` trace sequence as TLA+ `PackedCasGcTraceData.tla`.
#[must_use]
pub fn format_packed_cas_gc_trace_tla(steps: &[PackedCasGcTraceState]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "--------------------- MODULE PackedCasGcTraceData ---------------------"
    );
    let _ = writeln!(out, "Trace == <<");
    for (idx, s) in steps.iter().enumerate() {
        let comma = if idx + 1 == steps.len() { "" } else { "," };
        let mut pack_fields = Vec::new();
        if s.has_p1 {
            pack_fields.push("P1 |-> {\"C_dead\", \"C_shared\", \"C_live\"}");
        }
        if s.has_p2 {
            pack_fields.push("P2 |-> {\"C_tag\"}");
        }
        if s.has_p_new {
            pack_fields.push("P_new |-> {\"C_shared\", \"C_live\"}");
        }
        let packs_expr = format!("[{}]", pack_fields.join(", "));
        let _ = writeln!(
            out,
            "  [gc_phase |-> {:?}, live_recipes |-> {}, packs_on_disk |-> {}]{comma}",
            s.gc_phase,
            tla_str_set(&s.live_recipes),
            packs_expr,
        );
    }
    let _ = writeln!(out, ">>");
    let _ = writeln!(
        out,
        "======================================================================="
    );
    out
}

/// Format a `ReftableStack` trace sequence as TLA+ `ReftableStackTraceData.tla`.
#[must_use]
pub fn format_reftable_stack_trace_tla(steps: &[ReftableStackTraceState]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "-------------------- MODULE ReftableStackTraceData --------------------"
    );
    let _ = writeln!(out, "Trace == <<");
    for (idx, s) in steps.iter().enumerate() {
        let comma = if idx + 1 == steps.len() { "" } else { "," };
        let stack_elems: Vec<String> = s.stack.iter().map(tla_reftable).collect();
        let stack_expr = format!("<<{}>>", stack_elems.join(", "));
        let logical_refs = format!("[a |-> {:?}, b |-> {:?}]", s.logical_a, s.logical_b);
        let logical_logs = if s.logical_l1 { "{\"l1\"}" } else { "{}" };
        let pending_expr = tla_reftable(&s.pending);
        let _ = writeln!(
            out,
            "  [stack |-> {stack_expr}, logical_refs |-> {logical_refs}, logical_logs |-> {logical_logs}, state |-> {:?}, pending |-> {pending_expr}]{comma}",
            s.state,
        );
    }
    let _ = writeln!(out, ">>");
    let _ = writeln!(
        out,
        "======================================================================="
    );
    out
}

/// Format a `NativeMergeSequencer` trace sequence as TLA+ `NativeMergeSequencerTraceData.tla`.
#[must_use]
pub fn format_sequencer_trace_tla(steps: &[SequencerTraceState]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "----------------- MODULE NativeMergeSequencerTraceData -----------------"
    );
    let _ = writeln!(out, "Trace == <<");
    for (idx, s) in steps.iter().enumerate() {
        let comma = if idx + 1 == steps.len() { "" } else { "," };
        let _ = writeln!(
            out,
            "  [state |-> {:?}, pending_present |-> {}, before_durable |-> {}, conflict_present |-> {}, repo_view |-> {:?}, refs_published |-> {}, rr_cache_intact |-> {}, ops_appended |-> {}, steps_remaining |-> {}]{comma}",
            s.state,
            tla_bool(s.pending_present),
            tla_bool(s.before_durable),
            tla_bool(s.conflict_present),
            s.repo_view,
            tla_bool(s.refs_published),
            tla_bool(s.rr_cache_intact),
            s.ops_appended,
            s.steps_remaining,
        );
    }
    let _ = writeln!(out, ">>");
    let _ = writeln!(
        out,
        "========================================================================"
    );
    out
}

fn tla_reftable(t: &ReftableTraceTable) -> String {
    let logs = if t.has_l1 { "{\"l1\"}" } else { "{}" };
    format!(
        "[refs |-> [a |-> {:?}, b |-> {:?}], logs |-> {logs}]",
        t.ref_a, t.ref_b
    )
}

fn tla_int_set(items: &[usize]) -> String {
    let parts: Vec<String> = items.iter().map(ToString::to_string).collect();
    format!("{{{}}}", parts.join(", "))
}

fn tla_str_set(items: &[&str]) -> String {
    let parts: Vec<String> = items.iter().map(|s| format!("{s:?}")).collect();
    format!("{{{}}}", parts.join(", "))
}

const fn tla_bool(value: bool) -> &'static str {
    if value { "TRUE" } else { "FALSE" }
}
