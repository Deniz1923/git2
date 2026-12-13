#!/usr/bin/env bash
# Verify `crates/git2-kernel` with pinned Verus (deductive proofs) and Kani (bounded model checking).
#
# Usage:
#   scripts/verify-kernel.sh [--verus-only | --kani-only]
#
# Environment overrides:
#   VERUS_BIN   Path to an installed `verus` binary (version must match VERUS_VERSION)
#   VERUS_ZIP   Path to the pinned Verus x86_64 Linux zip archive (SHA-256 verified before unpack)
#   VERUS_DIR   Directory to unpack VERUS_ZIP into (default: /tmp/verus)
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
KERNEL_LIB="$ROOT/crates/git2-kernel/src/lib.rs"

VERUS_VERSION="0.2026.12.06.d8ac11a"
VERUS_ZIP_URL="https://github.com/verus-lang/verus/releases/download/release/${VERUS_VERSION}/verus-${VERUS_VERSION}-x86-linux.zip"
VERUS_ZIP_SHA256="48b15010f46aa5a8f9bf3452dd8729643db2b99bd536dc74367310e15a156d0e"
KANI_VERSION="0.68.0"

RUN_VERUS=1
RUN_KANI=1
case "${1:-}" in
  "") ;;
  --verus-only) RUN_KANI=0 ;;
  --kani-only) RUN_VERUS=0 ;;
  *)
    echo "usage: $0 [--verus-only | --kani-only]" >&2
    exit 2
    ;;
esac

resolve_verus() {
  if [[ -n "${VERUS_BIN:-}" && -x "$VERUS_BIN" ]]; then
    printf '%s\n' "$VERUS_BIN"
    return 0
  fi
  local zip_path="${VERUS_ZIP:-/tmp/verus-${VERUS_VERSION}-x86-linux.zip}"
  local unpack_dir="${VERUS_DIR:-/tmp/verus}"
  if [[ -f "$zip_path" ]]; then
    local actual_sha256
    actual_sha256="$(sha256sum "$zip_path" | awk '{print $1}')"
    if [[ "$actual_sha256" != "$VERUS_ZIP_SHA256" ]]; then
      echo "error: sha256 mismatch for $zip_path: got $actual_sha256 expected $VERUS_ZIP_SHA256" >&2
      exit 1
    fi
    mkdir -p "$unpack_dir"
    unzip -oq "$zip_path" -d "$unpack_dir"
    printf '%s\n' "$unpack_dir/verus-x86-linux/verus"
    return 0
  fi
  if command -v verus >/dev/null 2>&1; then
    command -v verus
    return 0
  fi
  for candidate in \
    "$HOME/.local/share/verus/verus-x86-linux/verus" \
    "/tmp/verus/verus-x86-linux/verus"
  do
    if [[ -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  echo "error: missing pinned Verus ${VERUS_VERSION}" >&2
  echo "Download ${VERUS_ZIP_URL}" >&2
  echo "and verify sha256 == ${VERUS_ZIP_SHA256}" >&2
  exit 1
}

if [[ "$RUN_VERUS" -eq 1 ]]; then
  VERUS="$(resolve_verus)"
  VERUS_VER_OUT="$("$VERUS" --version)"
  if ! grep -q "$VERUS_VERSION" <<<"$VERUS_VER_OUT"; then
    echo "error: expected Verus ${VERUS_VERSION}, got:" >&2
    echo "$VERUS_VER_OUT" >&2
    exit 1
  fi
  echo "==> Verus (${VERUS_VERSION}) verifying crates/git2-kernel"
  VERUS_OUT="$("$VERUS" --triggers-mode silent --crate-type=lib "$KERNEL_LIB")"
  echo "$VERUS_OUT"
  if ! grep -Eq 'verification results:: [1-9][0-9]* verified, 0 errors' <<<"$VERUS_OUT"; then
    echo "error: Verus verification did not report clean positive proof count" >&2
    exit 1
  fi
fi

if [[ "$RUN_KANI" -eq 1 ]]; then
  CARGO_KANI_BIN="$(command -v cargo-kani || true)"
  if [[ -z "$CARGO_KANI_BIN" && -x "$HOME/.cargo/bin/cargo-kani" ]]; then
    CARGO_KANI_BIN="$HOME/.cargo/bin/cargo-kani"
  fi
  if [[ -z "$CARGO_KANI_BIN" ]]; then
    echo "error: missing pinned kani-verifier ${KANI_VERSION}" >&2
    echo "Install with: cargo install --locked kani-verifier --version ${KANI_VERSION} && cargo kani setup" >&2
    exit 1
  fi
  KANI_VER_OUT="$("$CARGO_KANI_BIN" kani --version)"
  if ! grep -q "$KANI_VERSION" <<<"$KANI_VER_OUT"; then
    echo "error: expected Kani ${KANI_VERSION}, got: $KANI_VER_OUT" >&2
    exit 1
  fi
  echo "==> Kani (${KANI_VERSION}) model checking crates/git2-kernel"
  (
    cd "$ROOT"
    # Cap per-process virtual address space so CBMC can never exhaust host RAM.
    ulimit -v 6291456
    "$CARGO_KANI_BIN" kani -p git2-kernel --output-format=terse
  )
fi

echo "All git2-kernel Verus proofs and Kani harnesses passed."
