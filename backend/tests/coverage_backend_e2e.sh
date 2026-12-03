#!/bin/bash
#
# Export LLVM coverage for backend production sources and check the line floor.
set -euo pipefail

if (($# != 2)); then
  echo 'usage: coverage_backend_e2e.sh <profiles-dir> <backend-binary>' >&2
  exit 2
fi

script_dir="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
source_dir="${script_dir}/../src"
coverage_dir="$(realpath -- "$1")"
binary="$(realpath -- "$2")"
sysroot="$(rustc --print sysroot)"
host="$(rustc -vV | awk '/^host: / {print $2}')"
tool_dir="${sysroot}/lib/rustlib/${host}/bin"
profdata="${tool_dir}/llvm-profdata"
cov="${tool_dir}/llvm-cov"
merged="${coverage_dir}/merged.profdata"
report="${coverage_dir}/coverage.json"
minimum="${DOCKER_WEB_E2E_MIN_LINE_COVERAGE:-83}"

if [[ ! -x "${profdata}" || ! -x "${cov}" ]]; then
  rustup component add llvm-tools-preview
fi
if [[ ! -x "${profdata}" || ! -x "${cov}" ]]; then
  echo "error: LLVM coverage tools are missing for $(rustc --version)" >&2
  exit 1
fi

shopt -s nullglob
profiles=("${coverage_dir}/"*.profraw)
if ((${#profiles[@]} == 0)); then
  echo "error: no backend profraw files were produced in ${coverage_dir}" >&2
  exit 1
fi
"${profdata}" merge -sparse "${profiles[@]}" -o "${merged}"

# Capture the pipeline status before turning its output into an argument list.
source_files="$(
  find "${source_dir}" -type f -name '*.rs' -printf '%P\n' \
    | sort
)"
if [[ -z "${source_files}" ]]; then
  echo "error: no backend Rust sources were found in ${source_dir}" >&2
  exit 1
fi
mapfile -t sources <<<"${source_files}"
source_args=()
for source in "${sources[@]}"; do
  source_args+=(--sources="/src/src/${source}")
done
"${cov}" export --format=text --instr-profile="${merged}" \
  --object="${binary}" "${source_args[@]}" >"${report}"

exec python3 -B "${script_dir}/backend_coverage_report.py" \
  "${report}" "${minimum}" "${source_dir}" "${sources[@]}"
