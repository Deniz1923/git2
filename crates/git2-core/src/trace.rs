//! Zero-overhead protocol trace capture and TLA+ trace export.
//!
//! When inactive (the default in normal CLI and library execution), trace
//! emission checks one relaxed `AtomicBool` and allocates nothing. Integration
//! tests and `scripts/verify-tla.sh` enable tracing explicitly to verify real
//! failpoint/recover runs against the TLA+ specifications under `spec/tla/`.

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
}

impl TraceEvent {
    /// Encode one protocol event as canonical JSON.
    #[must_use]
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

const fn tla_bool(value: bool) -> &'static str {
    if value { "TRUE" } else { "FALSE" }
}
