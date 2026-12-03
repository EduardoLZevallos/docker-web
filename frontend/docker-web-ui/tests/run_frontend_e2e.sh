#!/bin/bash
#
# Build the test UI and run Playwright against the isolated backend.
set -euo pipefail

script_dir="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
exec python3 -B "${script_dir}/../../../scripts/e2e_runner.py" frontend "$@"
