#!/usr/bin/env bash
# Run a binary over every fixture directory and write one output per
# fixture, to compare builds for different platforms with `diff -r`.
#
#   scripts/run-fixtures.sh <binary> <out dir>
#
# Run it from the repository root.
set -uo pipefail

bin=$1
out=$2
mkdir -p "$out"

for dir in test_examples/*/ test_examples_errors/*/; do
  name=$(basename "$dir")
  "$bin" generate --root "$dir" --autoplan --create-project-name \
    --output "$out/$name.yaml" 2>/dev/null
  echo "$?" >"$out/$name.status"
done
echo "ran $(ls "$out"/*.status | wc -l | tr -d ' ') fixtures"
