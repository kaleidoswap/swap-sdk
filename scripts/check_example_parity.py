#!/usr/bin/env python3
"""Check that every language ships the same examples, under the same names.

A route shown in one language and missing from another reads as a missing
feature. Each language keeps `simple/` and `advanced/` folders with one file
per example; support files and the manual probes below are not examples.
"""

import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LANGUAGES = {
    "Rust": ("examples", ".rs"),
    "Python": ("bindings/python/examples", ".py"),
    "TypeScript": ("typescript-sdk/examples", ".ts"),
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
# Helpers, and probes of the maker or the SDK that only Rust has.
NOT_EXAMPLES = {
    "common",
    "kaleido",
    "signet_smoke",
    "kaleido_attribution_probe",
    "multiout_battletest",
}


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
