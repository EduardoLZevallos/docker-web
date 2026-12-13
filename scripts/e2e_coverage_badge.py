"""Render a badge from the backend and frontend E2E line coverage reports."""

import argparse
import json
from pathlib import Path


def checked_counts(covered, total):
    if type(covered) is not int or type(total) is not int or not 0 <= covered <= total or total == 0:
        raise ValueError("expected valid covered and total executable line counts")
    return covered, total


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend_report", type=Path)
    parser.add_argument("frontend_report", type=Path)
    args = parser.parse_args()

    backend = json.loads(args.backend_report.read_text(encoding="utf-8"))
    frontend = json.loads(args.frontend_report.read_text(encoding="utf-8"))
    if frontend["metric"] != "line":
        raise ValueError("the frontend report must measure line coverage")
    backend_lines = backend["data"][0]["totals"]["lines"]
    backend_covered, backend_total = checked_counts(backend_lines["covered"], backend_lines["count"])
    frontend_covered, frontend_total = checked_counts(frontend["covered"], frontend["total"])
    percent = f"{100 * (backend_covered + frontend_covered) / (backend_total + frontend_total):.2f}%"

    print(f'''<svg xmlns="http://www.w3.org/2000/svg" width="165" height="20" role="img" aria-labelledby="title">
  <title id="title">{percent} E2E line coverage</title>
  <rect width="165" height="20" rx="3" fill="#24292f"/>
  <path d="M112 0h50a3 3 0 0 1 3 3v14a3 3 0 0 1-3 3h-50z" fill="#0969da"/>
  <g fill="#fff" font-family="Verdana, sans-serif" font-size="11" text-anchor="middle">
    <text x="56" y="14">E2E line coverage</text>
    <text x="138.5" y="14">{percent}</text>
  </g>
</svg>''')


if __name__ == "__main__":
    main()
