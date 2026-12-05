#!/bin/bash
#
# Build the suite image and run backend tests in private Docker fixtures.
set -euo pipefail

script_dir="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
exec python3 -B "${script_dir}/../../scripts/e2e_runner.py" backend "$@"
