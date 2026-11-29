#!/usr/bin/env bash
set -euo pipefail

root="$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)"
coverage_dir="$(realpath "$1")"
binary="$(realpath "$2")"
sysroot="$(rustc --print sysroot)"
tool_dir="$sysroot/lib/rustlib/$(rustc -vV | awk '/^host: / {print $2}')/bin"
profdata="$tool_dir/llvm-profdata"
cov="$tool_dir/llvm-cov"
report="$coverage_dir/coverage.json"
minimum="${DOCKER_WEB_E2E_MIN_LINE_COVERAGE:-84}"

if [ ! -x "$profdata" ] || [ ! -x "$cov" ]; then
    rustup component add llvm-tools-preview
fi
if [ ! -x "$profdata" ] || [ ! -x "$cov" ]; then
    echo "error: LLVM coverage tools are missing for $(rustc --version)" >&2
    exit 1
fi

shopt -s nullglob
profiles=("$coverage_dir"/*.profraw)
if [ "${#profiles[@]}" -eq 0 ]; then
    echo "error: no backend profraw files were produced in $coverage_dir" >&2
    exit 1
fi
"$profdata" merge -sparse "${profiles[@]}" -o "$coverage_dir/merged.profdata"
mapfile -t sources < <(find "$root/backend/src" -type f -name '*.rs' -printf '%P\n' | sort)
source_args=()
for source in "${sources[@]}"; do source_args+=(--sources="/src/src/$source"); done
"$cov" export --format=text --instr-profile="$coverage_dir/merged.profdata" \
    --object="$binary" "${source_args[@]}" > "$report"

python3 - "$report" "$minimum" "$root/backend/src" "${sources[@]}" <<'PY'
import json
import os
from pathlib import Path
import re
import sys

with open(sys.argv[1], encoding="utf-8") as report_file:
    report = json.load(report_file)
files = report["data"][0]["files"]
production_sources = set(sys.argv[4:])
prefix = "/src/src/"
source_files = [
    item for item in files
    if item["filename"].startswith(prefix)
    and item["filename"].removeprefix(prefix) in production_sources
]
present = {item["filename"].removeprefix(prefix) for item in source_files}
for filename in sorted(production_sources - present):
    text = (Path(sys.argv[3]) / filename).read_text(encoding="utf-8")
    # Declaration-only module roots do not produce an LLVM mapping. Fail on
    # other omissions rather than silently dropping new code from the floor.
    if any(line.strip() and not line.lstrip().startswith("//")
           and not re.fullmatch(r"\s*(?:pub\s+)?mod\s+\w+;\s*", line)
           for line in text.splitlines()):
        raise SystemExit(f"error: LLVM coverage omitted production source {filename}")
    source_files.append({
        "filename": prefix + filename,
        "segments": [],
        "summary": {
            "branches": {"count": 0, "covered": 0, "notcovered": 0, "percent": 0},
            "functions": {"count": 0, "covered": 0, "percent": 0},
            "instantiations": {"count": 0, "covered": 0, "percent": 0},
            "lines": {"count": 0, "covered": 0, "percent": 0},
            "mcdc": {"count": 0, "covered": 0, "notcovered": 0, "percent": 0},
            "regions": {"count": 0, "covered": 0, "notcovered": 0, "percent": 0},
        },
    })
covered = sum(item["summary"]["lines"]["covered"] for item in source_files)
total = sum(item["summary"]["lines"]["count"] for item in source_files)
if not total or not covered:
    raise SystemExit("error: no backend production lines were exercised")
percent = covered * 100 / total
try:
    minimum = int(sys.argv[2])
except ValueError:
    raise SystemExit("error: DOCKER_WEB_E2E_MIN_LINE_COVERAGE must be an integer")
if not 0 <= minimum <= 100:
    raise SystemExit("error: DOCKER_WEB_E2E_MIN_LINE_COVERAGE must be between 0 and 100")
report["data"][0]["files"] = source_files
report["data"][0]["totals"] = {
    "lines": {"covered": covered, "count": total, "percent": percent},
}
with open(sys.argv[1], "w", encoding="utf-8") as report_file:
    json.dump(report, report_file, separators=(",", ":"))
    report_file.write("\n")
message = f"Backend E2E source line coverage: {covered}/{total} ({percent:.2f}%; minimum {minimum}%)"
print(message)
print(f"Machine-readable report: {sys.argv[1]}")
if summary := os.getenv("GITHUB_STEP_SUMMARY"):
    with open(summary, "a", encoding="utf-8") as step_summary:
        step_summary.write(message + "\n")
if covered * 100 < total * minimum:
    print(f"::error title=Backend coverage::{message}")
    raise SystemExit(f"error: line coverage {percent:.2f}% is below minimum {minimum}%")
PY
