#!/usr/bin/env python3
"""Require the trunk checks to have passed on a commit before it is released."""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request

# The checks branch protection requires on trunk. The macOS arm64 jobs are left
# out: hosted runners for them are often unavailable, and the release builds
# those artifacts itself.
REQUIRED_CHECKS = (
    "Build",
    "Build as wasm dependency",
    "rust fmt",
    "Generated artifacts",
    "Run tests",
    "Run regtest tests",
    "TypeScript package",
    "Python wheel (linux-x86_64)",
    "Python sdist",
)
ACTIONS_APP = "github-actions"
PAGE_SIZE = 100
MAX_PAGES = 20


def fetch_check_runs(
    repository: str, commit: str, token: str, api_url: str
) -> list[dict]:
    runs: list[dict] = []
    for page in range(1, MAX_PAGES + 1):
        request = urllib.request.Request(
            f"{api_url}/repos/{repository}/commits/{commit}/check-runs"
            f"?filter=latest&per_page={PAGE_SIZE}&page={page}",
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        with urllib.request.urlopen(request, timeout=30) as response:
            batch = json.load(response)["check_runs"]
        runs.extend(batch)
        if len(batch) < PAGE_SIZE:
            return runs
    raise ValueError(f"{commit} has more than {MAX_PAGES * PAGE_SIZE} check runs")


def failing_checks(
    runs: list[dict], required: tuple[str, ...] = REQUIRED_CHECKS
) -> list[str]:
    """Names the required checks that did not pass, with what was found."""
    latest: dict[str, dict] = {}
    for run in runs:
        if (run.get("app") or {}).get("slug") != ACTIONS_APP:
            continue
        name = run["name"]
        if name not in latest or run["id"] > latest[name]["id"]:
            latest[name] = run
    problems = []
    for name in required:
        run = latest.get(name)
        if run is None:
            problems.append(f"{name}: not run")
        elif run["status"] != "completed":
            problems.append(f"{name}: {run['status']}")
        elif run["conclusion"] != "success":
            problems.append(f"{name}: {run['conclusion']}")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--report-only",
        action="store_true",
        help="print the result without failing; proves the API is readable",
    )
    parser.add_argument("commit")
    args = parser.parse_args()
    try:
        runs = fetch_check_runs(
            os.environ["GITHUB_REPOSITORY"],
            args.commit,
            os.environ["GH_TOKEN"],
            os.environ.get("GITHUB_API_URL", "https://api.github.com"),
        )
        problems = failing_checks(runs)
    except (KeyError, ValueError, urllib.error.URLError) as error:
        print(
            f"error: cannot read the checks of {args.commit}: {error!r}",
            file=sys.stderr,
        )
        return 1
    if not problems:
        print(f"All {len(REQUIRED_CHECKS)} required checks passed on {args.commit}")
        return 0
    print(f"Required checks did not pass on {args.commit}:", file=sys.stderr)
    for problem in problems:
        print(f"  {problem}", file=sys.stderr)
    return 0 if args.report_only else 1


if __name__ == "__main__":
    raise SystemExit(main())
