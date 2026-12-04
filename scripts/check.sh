#!/usr/bin/env bash
# Run the CI checks locally, isolated from your own Git configuration.
# usage: scripts/check.sh [full]    (full also builds docs and the release binary and runs the demo)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
HOME="$(mktemp -d)"
export HOME GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
trap 'rm -rf "$HOME"' EXIT

step() {
  echo "==> $*"
  if ! "$@" >"$HOME/log" 2>&1; then
    sed -n '/^failures:/,$p;/^error/p;/^warning/p' "$HOME/log" | tail -80
    echo "FAILED: $*" >&2
    exit 1
  fi
  grep -a '^test result' "$HOME/log" || true
}

step cargo fmt --all -- --check
step cargo clippy --workspace --all-targets -- -D warnings
step cargo test --workspace --all-targets
if [[ "${1:-}" == full ]]; then
  RUSTDOCFLAGS="-D warnings" step cargo doc --workspace --no-deps
  step cargo build --release --workspace
  GIT2_BIN="$PWD/target/release/git2" step bash scripts/demo.sh
fi
echo "All checks passed."
