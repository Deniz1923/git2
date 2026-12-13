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

echo "==> Exporting runtime traces from protocol_traces (all 6 protocols)"
GIT2_EXPORT_TRACE_DIR="$TRACE_TMP" cargo test -p git2-core --test integration \
  protocol_traces::

for pair in \
  "PendingTransaction PendingTransactionTrace" \
  "GcHorizon GcHorizonTrace" \
  "SidecarMigrate SidecarMigrateTrace" \
  "PackedCasGc PackedCasGcTrace" \
  "ReftableStack ReftableStackTrace" \
  "NativeMergeSequencer NativeMergeSequencerTrace"
do
  read -r base trace_mod <<<"$pair"
  cp "$TLA_DIR/${base}.tla" "$TRACE_TMP/${base}.tla"
  cp "$TLA_DIR/${trace_mod}.tla" "$TRACE_TMP/${trace_mod}.tla"
  cp "$TLA_DIR/${trace_mod}.cfg" "$TRACE_TMP/${trace_mod}.cfg"
done

(
  cd "$TRACE_TMP"
  run_tlc PendingTransactionTrace.tla PendingTransactionTrace.cfg
  run_tlc GcHorizonTrace.tla GcHorizonTrace.cfg
  run_tlc SidecarMigrateTrace.tla SidecarMigrateTrace.cfg
  run_tlc PackedCasGcTrace.tla PackedCasGcTrace.cfg
  run_tlc ReftableStackTrace.tla ReftableStackTrace.cfg
  run_tlc NativeMergeSequencerTrace.tla NativeMergeSequencerTrace.cfg
)

echo "All TLA+ specifications and all 6 runtime trace checks passed."
