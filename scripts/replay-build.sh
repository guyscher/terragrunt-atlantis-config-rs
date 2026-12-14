#!/usr/bin/env bash
# The build that `rust-anything app replay` runs.
#
# Standard error is reduced the same way scripts/original.sh reduces the
# original's: no start and end lines, and no "Skipping <config>" warnings.
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
export TERRAGRUNT_ATLANTIS_CONFIG_QUIET=1

log=$(mktemp)
trap 'rm -f "$log"' EXIT

"$here/target/release/terragrunt-atlantis-config" "$@" 2>"$log"
status=$?
if [ "$status" -ne 0 ]; then
  cat "$log" >&2
  exit 1
fi
grep -v 'msg="Skipping ' "$log" >&2
exit 0
