#!/usr/bin/env bash
# The build that `rust-anything app replay` runs.
#
# The recording of the original has nothing on standard error for a run
# that succeeds (see scripts/original.sh), so the port's start and end
# lines are switched off here.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
export TERRAGRUNT_ATLANTIS_CONFIG_QUIET=1
exec "$here/target/release/terragrunt-atlantis-config" "$@"
