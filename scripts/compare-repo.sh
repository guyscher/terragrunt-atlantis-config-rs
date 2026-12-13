#!/usr/bin/env bash
# Run the original and the port against a real repository and compare.
#
#   scripts/compare-repo.sh <repo> <go binary> <rust binary> <out dir> [generate flags...]
#
# Both binaries run from the repository root, like an Atlantis
# pre_workflow_hook does. Prints wall time for each and whether the two
# output files are identical.
set -uo pipefail

repo=$1
go_bin=$2
rust_bin=$3
out=$4
shift 4

mkdir -p "$out"
cd "$repo" || exit 2

run() {
  local label=$1 bin=$2 file=$3
  shift 3
  rm -f "$file"
  local start end status
  start=$(python3 -c 'import time; print(time.time())')
  "$bin" generate --output "$file" "$@" >"$file.log" 2>&1
  status=$?
  end=$(python3 -c 'import time; print(time.time())')
  python3 -c "print(f'$label: exit=$status wall={$end - $start:.2f}s')"
}

if [ "${SKIP_GO:-0}" != "1" ]; then
  run go "$go_bin" "$out/go.yaml" "$@"
fi
run rust "$rust_bin" "$out/rust.yaml" "$@"

if [ ! -e "$out/go.yaml" ] && [ ! -e "$out/rust.yaml" ]; then
  echo "BOTH FAILED without writing a file"
  echo "  go:   $(grep -v 'level=info' "$out/go.yaml.log" | tail -1 | cut -c1-300)"
  echo "  rust: $(tail -1 "$out/rust.yaml.log" | cut -c1-300)"
elif cmp -s "$out/go.yaml" "$out/rust.yaml"; then
  echo "IDENTICAL ($(grep -c '^  dir:' "$out/rust.yaml") projects, $(wc -c <"$out/rust.yaml" | tr -d ' ') bytes)"
else
  echo "DIFFERENT"
  diff "$out/go.yaml" "$out/rust.yaml" | head -40
  exit 1
fi
