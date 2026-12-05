#!/bin/bash
#
# Smoke-test a source build or a prebuilt bundle inside private Docker.
set -euo pipefail

script_dir="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
exec python3 -B "${script_dir}/production_smoke.py" "$@"
