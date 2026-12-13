#!/usr/bin/env bash
# Runs the original Go binary for `rust-anything app record`.
#
# The original logs one line per project to standard error, with a
# timestamp, in whatever order its goroutines finish. That logging is not
# part of what this port reproduces, so it is dropped when the run succeeds.
# When the run fails, the original's error output is passed through.
#
#   ORIGINAL_BIN=/path/to/go/terragrunt-atlantis-config scripts/original.sh generate ...
set -uo pipefail

: "${ORIGINAL_BIN:?set ORIGINAL_BIN to the original terragrunt-atlantis-config binary}"

log=$(mktemp)
trap 'rm -f "$log"' EXIT

"$ORIGINAL_BIN" "$@" 2>"$log"
status=$?
# Warnings are part of the behaviour; only their timestamp is dropped.
grep 'level=warning' "$log" | sed -E 's/^time="[^"]*" //' >&2
if [ "$status" -ne 0 ]; then
  cat "$log" >&2
  # The original exits 2 when its runtime aborts; this port reports every
  # failure as 1.
  exit 1
fi
