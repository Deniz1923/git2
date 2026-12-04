#!/usr/bin/env bash
# Compare read-only git2 output and speed with git in the current repository.
# Reads one command per line, for example:
#   printf '%s\n' 'log --stat -20' 'diff HEAD~5 HEAD -- docs' | scripts/compare-git.sh
# GIT2_BIN selects the binary (default: target/release/git2 of this checkout). Never pass mutating commands.
set -uo pipefail
GIT2_BIN="${GIT2_BIN:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/target/release/git2}"
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT

while IFS= read -r line; do
  eval "set -- $line"
  t0=$(date +%s%N)
  "$GIT2_BIN" "$@" >"$out/git2" 2>"$out/err"; ours=$?
  t1=$(date +%s%N)
  git "$@" >"$out/git" 2>/dev/null; theirs=$?
  t2=$(date +%s%N)
  same=SAME
  cmp -s "$out/git2" "$out/git" || same=DIFF
  printf '%s exit %s/%s  %5sms / %sms  %s\n' "$same" "$ours" "$theirs" $(((t1 - t0) / 1000000)) $(((t2 - t1) / 1000000)) "$line"
  if [[ $same == DIFF ]]; then
    diff "$out/git" "$out/git2" | head -6
    head -c 300 "$out/err"
  fi
done
