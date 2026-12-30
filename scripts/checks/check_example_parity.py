#!/usr/bin/env python3
"""Check that every language ships the same examples, under the same names.

A route shown in one language and missing from another reads as a missing
feature. Each language keeps `simple/` and `advanced/` folders with one file
per example; support files named `common` are not examples.
"""

import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
LANGUAGES = {
    "Rust": ("examples", ".rs"),
    "Python": ("packages/python/examples", ".py"),
    "TypeScript": ("packages/typescript/examples", ".ts"),
    "React Native": ("packages/react-native/examples", ".ts"),
}
EXPECTED = {
    "simple": {"submarine", "reverse", "resume"},
    "advanced": {
        "pairs",
        "submarine",
        "reverse",
        "chain",
        "lusdt_submarine",
        "lusdt_reverse",
        "corridor",
        "rgb_htlc",
        "rgb_onchain",
    },
}
# Helpers shared by a language's examples. Rust's manual probes are in
# `examples/probes/`, outside the folders compared here.
NOT_EXAMPLES = {"common"}


def main() -> int:
    problems = []
    for language, (folder, suffix) in LANGUAGES.items():
        for group, expected in EXPECTED.items():
            path = ROOT / folder / group
            found = {file.stem for file in path.glob(f"*{suffix}")} - NOT_EXAMPLES
            for name in sorted(expected - found):
                problems.append(f"{language}: {folder}/{group}/{name}{suffix} is missing")
            for name in sorted(found - expected):
                problems.append(
                    f"{language}: {folder}/{group}/{name}{suffix} has no counterpart in "
                    "the other languages; add it to all of them, and to EXPECTED"
                )
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print(f"examples match in {len(LANGUAGES)} languages")
    return bool(problems)


if __name__ == "__main__":
    sys.exit(main())
