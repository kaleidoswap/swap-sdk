#!/usr/bin/env python3
"""Refuse internal details before they reach this public repository.

Checks the lines a change adds, its commit messages and, in CI, the pull
request title and body. Existing content is not checked.

    check_public_content.py --range BASE..HEAD   # added lines and commit messages
    check_public_content.py --text FILE          # free text, e.g. a PR body

Extra patterns, one regular expression per line, come from the
PUBLIC_CONTENT_DENYLIST environment variable and from the file named by
PUBLIC_CONTENT_DENYLIST_FILE (default ~/.config/kaleidoswap/public-content-denylist).
Keep that list private: it names what must not be published.

A line containing "public-content: allow" is skipped.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path

ALLOW_MARKER = "public-content: allow"
DEFAULT_DENYLIST = Path.home() / ".config/kaleidoswap/public-content-denylist"

RULES: list[tuple[str, re.Pattern[str]]] = [
    (
        "tailnet hostname",
        re.compile(r"\b[a-z0-9-]+(?:\.[a-z0-9-]+)*\.ts\.net\b", re.IGNORECASE),
    ),
    (
        "internal hostname",
        re.compile(r"\b[a-z0-9-]+\.int\.[a-z0-9-]+\.[a-z]{2,}\b", re.IGNORECASE),
    ),
    (
        "private IP address",
        re.compile(
            r"(?<![\d.])(?:10\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01])|192\.168"
            r"|100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7]))\.\d{1,3}\.\d{1,3}(?![\d.])"
        ),
    ),
    (
        "local user path",
        re.compile(r"(?:/Users|/home)/(?!runner/|you/|user/|<)[A-Za-z0-9._-]+/"),
    ),
    ("maker operator route", re.compile("/v2/" + "admin/")),
    ("AI session link", re.compile(r"claude\.ai/code/session_")),
    ("private key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
]


def load_denylist(environ: dict[str, str] = os.environ) -> list[re.Pattern[str]]:
    sources = [environ.get("PUBLIC_CONTENT_DENYLIST", "")]
    path = Path(environ.get("PUBLIC_CONTENT_DENYLIST_FILE", DEFAULT_DENYLIST))
    if path.is_file():
        sources.append(path.read_text())
    patterns = []
    for source in sources:
        for line in source.splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                patterns.append(re.compile(line, re.IGNORECASE))
    return patterns


def findings(
    lines: list[tuple[str, str]], denylist: list[re.Pattern[str]]
) -> list[tuple[str, str, str]]:
    """Return (where, rule, match) for every offending line."""
    found = []
    for where, line in lines:
        if ALLOW_MARKER in line:
            continue
        for name, pattern in RULES:
            if match := pattern.search(line):
                found.append((where, name, match.group(0)))
        for pattern in denylist:
            if pattern.search(line):
                # The match itself is not printed: the list is private.
                found.append((where, "private denylist", "(not shown)"))
    return found


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def added_lines(diff: str) -> list[tuple[str, str]]:
    lines, path, number = [], "?", 0
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else line[4:]
        elif line.startswith("@@"):
            number = int(re.search(r"\+(\d+)", line).group(1))
        elif line.startswith("+"):
            lines.append((f"{path}:{number}", line[1:]))
            number += 1
        elif not line.startswith("-"):
            number += 1
    return lines


def range_lines(revision_range: str) -> list[tuple[str, str]]:
    diff = git("diff", "--no-color", "--unified=0", "--no-ext-diff", revision_range)
    lines = added_lines(diff)
    log = git("log", "--format=%h%x00%B%x01", revision_range)
    for entry in log.split("\x01"):
        if "\x00" not in entry:
            continue
        commit, message = entry.strip("\n").split("\x00", 1)
        lines += [(f"commit {commit}", text) for text in message.splitlines()]
    return lines


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--range", help="revision range, e.g. origin/trunk..HEAD")
    group.add_argument("--text", type=Path, help="file with free text to check")
    parser.add_argument(
        "--label", default="text", help="name used for --text in output"
    )
    args = parser.parse_args(argv)

    if args.range:
        lines = range_lines(args.range)
    else:
        lines = [
            (f"{args.label}:{index}", line)
            for index, line in enumerate(args.text.read_text().splitlines(), 1)
        ]
    found = findings(lines, load_denylist())
    for where, rule, match in found:
        print(f"{where}: {rule}: {match}", file=sys.stderr)
    if found:
        print(
            f"\n{len(found)} finding(s). This repository is public: remove them, or add "
            f'"{ALLOW_MARKER}" to a line that is meant to be public.',
            file=sys.stderr,
        )
        return 1
    print("No internal details found.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
