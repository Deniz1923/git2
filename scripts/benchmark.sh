#!/usr/bin/env bash
set -euo pipefail

# Lightweight baseline benchmark for git2 adopt, status, checkpoint, and sidecar footprint.
# Useful for comparing before/after numbers across storage (M28) and fsmonitor (M29) work.
#
# Environment knobs:
#   GIT2_BIN     Path to prebuilt git2 binary (defaults to target/release/git2, building if absent)
#   BENCH_FILES  Number of tracked files in the synthetic repository (default: 1000)
#   BENCH_BYTES  Bytes per synthetic file (default: 4096)
#   BENCH_ITERS  Iterations for median timings (default: 5)

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GIT2_BIN="${GIT2_BIN:-$ROOT_DIR/target/release/git2}"
BENCH_FILES="${BENCH_FILES:-1000}"
BENCH_BYTES="${BENCH_BYTES:-4096}"
BENCH_ITERS="${BENCH_ITERS:-5}"

if [[ ! -x "$GIT2_BIN" ]]; then
  echo "==> Building release binary ($GIT2_BIN not found)"
  cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" -p git2-cli
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

REPO="$TMP_DIR/bench-repo"
mkdir -p "$REPO"
cd "$REPO"

export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME="git2 Bench"
export GIT_AUTHOR_EMAIL="bench@example.invalid"
export GIT_COMMITTER_NAME="git2 Bench"
export GIT_COMMITTER_EMAIL="bench@example.invalid"

echo "==> Generating synthetic repo ($BENCH_FILES files x $BENCH_BYTES bytes)"
git init --quiet -b main
python3 - "$BENCH_FILES" "$BENCH_BYTES" <<'PY'
import os, sys
n = int(sys.argv[1])
size = int(sys.argv[2])
for i in range(n):
    subdir = f"pkg_{i // 100:03d}"
    os.makedirs(subdir, exist_ok=True)
    header = f"file {i:06d}\n".encode()
    body = (f"line-{i:06d}-".encode() * ((size // 12) + 2))[: max(0, size - len(header))]
    with open(os.path.join(subdir, f"mod_{i:06d}.txt"), "wb") as f:
        f.write(header + body)
PY
git add -A
git commit --quiet -m "baseline"

time_ms() {
  local start end
  start="$(date +%s%3N)"
  "$@" >/dev/null
  end="$(date +%s%3N)"
  echo $((end - start))
}

median_ms() {
  local iters="$1"
  shift
  local times=()
  local i
  for ((i = 0; i < iters; i++)); do
    times+=("$(time_ms "$@")")
  done
  printf '%s\n' "${times[@]}" | sort -n | awk -v n="$iters" 'NR == int((n + 1) / 2) { print $1 }'
}

echo "==> Measuring (median of $BENCH_ITERS runs where applicable)"
adopt_ms="$(time_ms "$GIT2_BIN" adopt)"
# Sleep past the 1s coarse-timestamp racy-clean window so statcache reuse is exercised cleanly.
sleep 1.1
git_status_clean_ms="$(median_ms "$BENCH_ITERS" git status --porcelain=v1)"
git2_status_clean_ms="$(median_ms "$BENCH_ITERS" "$GIT2_BIN" status)"
git2_ckpt_noop_ms="$(median_ms "$BENCH_ITERS" "$GIT2_BIN" checkpoint)"

# Measure single-file edit + checkpoint across iterations
dirty_times=()
for ((i = 1; i <= BENCH_ITERS; i++)); do
  printf 'edit iteration %d\n' "$i" >> pkg_000/mod_000000.txt
  dirty_times+=("$(time_ms "$GIT2_BIN" checkpoint)")
done
git2_ckpt_1file_ms="$(printf '%s\n' "${dirty_times[@]}" | sort -n | awk -v n="$BENCH_ITERS" 'NR == int((n + 1) / 2) { print $1 }')"

printf 'dirty status check\n' >> pkg_000/mod_000000.txt
git2_status_dirty_ms="$(median_ms "$BENCH_ITERS" "$GIT2_BIN" status)"

echo ""
echo "=== git2 benchmark summary ($BENCH_FILES files x $BENCH_BYTES B) ==="
printf "  %-32s %6d ms\n" "git2 adopt (cold):" "$adopt_ms"
printf "  %-32s %6d ms\n" "git  status (clean, reference):" "$git_status_clean_ms"
printf "  %-32s %6d ms\n" "git2 status (clean, warm):" "$git2_status_clean_ms"
printf "  %-32s %6d ms\n" "git2 status (1 dirty, warm):" "$git2_status_dirty_ms"
printf "  %-32s %6d ms\n" "git2 checkpoint (no-op, warm):" "$git2_ckpt_noop_ms"
printf "  %-32s %6d ms\n" "git2 checkpoint (1 edit, warm):" "$git2_ckpt_1file_ms"
echo ""
echo "=== sidecar storage footprint ==="
"$GIT2_BIN" storage --porcelain

echo ""
echo "=== Format 5 packed CAS multi-version compression benchmark (256 KiB payload x 5 edits) ==="
python3 -c '
import os
with open("large_asset.bin", "wb") as f:
    for i in range(256 * 1024 // 32):
        f.write(f"block-{i:05d}-payload-seed-data!\n".encode("ascii")[:32].ljust(32, b"X"))
'
"$GIT2_BIN" checkpoint -m "large baseline" >/dev/null
for v in 1 2 3 4 5; do
  python3 -c "
with open('large_asset.bin', 'r+b') as f:
    f.seek(128 * 1024)
    f.write(b'VERSION_${v}_PATCHED_WINDOW_')
"
  "$GIT2_BIN" checkpoint -m "large edit $v" >/dev/null
done
"$GIT2_BIN" gc --pack --porcelain
"$GIT2_BIN" storage --porcelain
