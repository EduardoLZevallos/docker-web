#!/bin/bash
#
# Run the Vite demo against the disposable backend test fixture.
set -euo pipefail

script_dir="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
exec python3 -B "${script_dir}/../../../scripts/e2e_runner.py" demo "$@"
