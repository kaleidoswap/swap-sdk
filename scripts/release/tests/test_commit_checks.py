from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
spec = importlib.util.spec_from_file_location(
    "check_commit_checks", ROOT / "scripts/release/check_commit_checks.py"
)
checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checks)


def run(name, conclusion="success", status="completed", run_id=1, app="github-actions"):
    return {
        "name": name,
        "status": status,
        "conclusion": conclusion,
        "id": run_id,
        "app": {"slug": app},
    }


class CommitChecksTest(unittest.TestCase):
    def test_all_required_checks_green(self) -> None:
        runs = [run(name) for name in checks.REQUIRED_CHECKS]
        self.assertEqual(checks.failing_checks(runs), [])

    def test_missing_failed_and_unfinished_checks_are_named(self) -> None:
        runs = [run(name) for name in checks.REQUIRED_CHECKS[3:]]
        runs.append(run(checks.REQUIRED_CHECKS[1], conclusion="cancelled"))
        runs.append(
            run(checks.REQUIRED_CHECKS[2], conclusion=None, status="in_progress")
        )
        self.assertEqual(
            checks.failing_checks(runs),
            [
                f"{checks.REQUIRED_CHECKS[0]}: not run",
                f"{checks.REQUIRED_CHECKS[1]}: cancelled",
                f"{checks.REQUIRED_CHECKS[2]}: in_progress",
            ],
        )

    def test_newest_run_of_a_name_decides(self) -> None:
        runs = [run(name) for name in checks.REQUIRED_CHECKS]
        runs.append(run("Build", conclusion="failure", run_id=2))
        self.assertEqual(checks.failing_checks(runs), ["Build: failure"])

    def test_checks_from_another_app_do_not_count(self) -> None:
        runs = [run(name, app="someone-else") for name in checks.REQUIRED_CHECKS]
        self.assertEqual(len(checks.failing_checks(runs)), len(checks.REQUIRED_CHECKS))

    def test_optional_checks_are_ignored(self) -> None:
        runs = [run(name) for name in checks.REQUIRED_CHECKS]
        runs.append(run("Python wheel (macos-aarch64)", conclusion="cancelled"))
        self.assertEqual(checks.failing_checks(runs), [])


if __name__ == "__main__":
    unittest.main()
