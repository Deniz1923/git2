#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
TLA_DIR="$ROOT/spec/tla"
JAR="${TLA2TOOLS_JAR:-/tmp/tla2tools.jar}"
EXPECTED_SHA256="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
TLC_METADIR="${TLC_METADIR:-/tmp/tlc-states}"

if [[ ! -f "$JAR" ]]; then
  echo "error: missing tla2tools.jar at $JAR" >&2
  echo "Download pinned TLA+ v1.7.4 release and verify sha256 == $EXPECTED_SHA256" >&2
  exit 1
fi

ACTUAL_SHA256="$(sha256sum "$JAR" | awk '{print $1}')"
if [[ "$ACTUAL_SHA256" != "$EXPECTED_SHA256" ]]; then
  echo "error: sha256 mismatch for $JAR: got $ACTUAL_SHA256 expected $EXPECTED_SHA256" >&2
  exit 1
fi

mkdir -p "$TLC_METADIR"

run_tlc() {
  local spec="$1"
  local cfg="$2"
  echo "==> TLC checking $spec ($cfg)"
  java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
    -cleanup \
    -metadir "$TLC_METADIR" \
    -workers auto \
    -config "$cfg" \
    "$spec"
}

(
  cd "$TLA_DIR"
  run_tlc PendingTransaction.tla PendingTransaction.cfg
  run_tlc DelegatedHistory.tla DelegatedHistory.cfg
  run_tlc GcHorizon.tla GcHorizon.cfg
  run_tlc LockConcurrency.tla LockConcurrency.cfg
  run_tlc ReftableStack.tla ReftableStack.cfg
  run_tlc SparseTreeRetention.tla SparseTreeRetention.cfg
  run_tlc ShallowRetention.tla ShallowRetention.cfg
  run_tlc SidecarMigrate.tla SidecarMigrate.cfg
  run_tlc PackedCasGc.tla PackedCasGc.cfg
  run_tlc NativeMergeSequencer.tla NativeMergeSequencer.cfg
)

TRACE_TMP="$(mktemp -d)"
trap 'rm -rf "$TRACE_TMP"' EXIT

echo "==> Exporting runtime trace from protocol_traces"
GIT2_EXPORT_TRACE_DIR="$TRACE_TMP" cargo test -p git2-core --test integration \
  protocol_traces::pending_transaction_failpoints_and_trace_export -- --exact

cp "$TLA_DIR/PendingTransaction.tla" "$TRACE_TMP/PendingTransaction.tla"
cp "$TLA_DIR/PendingTransactionTrace.tla" "$TRACE_TMP/PendingTransactionTrace.tla"
cp "$TLA_DIR/PendingTransactionTrace.cfg" "$TRACE_TMP/PendingTransactionTrace.cfg"

(
  cd "$TRACE_TMP"
  run_tlc PendingTransactionTrace.tla PendingTransactionTrace.cfg
)

echo "All TLA+ specifications and runtime trace checks passed."
