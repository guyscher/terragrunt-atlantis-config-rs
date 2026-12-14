#!/usr/bin/env bash
# The build that `rust-anything app replay` runs.
#
# The recording is of the original's library engine, so the port is run
# with it too: on its own it would pick the cli engine where terragrunt is
# installed.
#
# Standard error is reduced the same way scripts/original.sh reduces the
# original's: no start and end lines, no deprecation notices and no
# "Skipping <config>" warnings.
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
export TERRAGRUNT_ATLANTIS_CONFIG_QUIET=1

log=$(mktemp)
trap 'rm -f "$log"' EXIT

"$here/target/release/terragrunt-atlantis-config" "$@" --engine library 2>"$log"
status=$?
if [ "$status" -ne 0 ]; then
  cat "$log" >&2
  exit 1
fi
grep -v -e 'deprecated' -e 'msg="Skipping ' "$log" >&2
exit 0
