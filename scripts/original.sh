#!/usr/bin/env bash
# Runs the original Go binary for `rust-anything app record`.
#
# The original is run with its library engine, which is the one this port
# reproduces (its other engine drives the terragrunt binary and watches a
# different set of files).
#
# Standard error is reduced to what the port is expected to match:
#   - the per-project info lines are dropped (timestamps, goroutine order);
#   - the notice that the library engine is deprecated is dropped;
#   - "Skipping <config>" warnings are dropped: the port decides that some
#     configs are not projects without evaluating them, where the original
#     evaluates, fails and warns. scripts/check-flags.py checks that the
#     port warns when it does skip a config;
#   - when the run fails, the original's error output is passed through.
#
#   ORIGINAL_BIN=/path/to/go/terragrunt-atlantis-config scripts/original.sh generate ...
set -uo pipefail

: "${ORIGINAL_BIN:?set ORIGINAL_BIN to the original terragrunt-atlantis-config binary}"

log=$(mktemp)
trap 'rm -f "$log"' EXIT

"$ORIGINAL_BIN" "$@" --engine library 2>"$log"
status=$?
grep 'level=warning' "$log" | grep -v -e 'deprecated' -e 'msg="Skipping ' |
  sed -E 's/^time="[^"]*" //' >&2
if [ "$status" -ne 0 ]; then
  cat "$log" >&2
  # The original exits 2 when its runtime aborts; this port reports every
  # failure as 1.
  exit 1
fi
