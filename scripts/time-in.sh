#!/usr/bin/env bash
# Run a command from another directory and report time and resource use.
#
#   scripts/time-in.sh <dir> <command...>
set -euo pipefail
dir=$1
shift
cd "$dir"
exec /usr/bin/time -l "$@"
