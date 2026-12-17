from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import check_public_content as check

# Built from pieces so this file does not trip the check itself.
TAILNET = "edge.example" + ".ts.net"
INTERNAL = "api.int" + ".example.com"
ADMIN = "/v2/" + "admin/swaps"
SESSION = "https://claude.ai/code/" + "session_01abc"
KEY = "-----BEGIN EC " + "PRIVATE KEY-----"


def rules(text: str, denylist=()) -> list[str]:
    return [rule for _, rule, _ in check.findings([("t:1", text)], list(denylist))]


class RuleTests(unittest.TestCase):
    def test_internal_details_are_refused(self):
        for text, rule in [
            (f"open https://{TAILNET}:8444/", "tailnet hostname"),
            (f"curl https://{INTERNAL}/health", "internal hostname"),
            ("ssh to 100.101.12.4", "private IP address"),  # public-content: allow
            ("bind 10.0.3.7:9000", "private IP address"),  # public-content: allow
            ("gateway 192.168.0.20", "private IP address"),  # public-content: allow
            ("peer 172.20.0.2", "private IP address"),  # public-content: allow
            ("see /Users/alice/work/repo", "local user path"),  # public-content: allow
            ("in /home/bob/src", "local user path"),  # public-content: allow
            (f"GET {ADMIN}", "maker operator route"),
            (f"session: {SESSION}", "AI session link"),
            (KEY, "private key"),
        ]:
            with self.subTest(text=text):
                self.assertEqual(rules(text), [rule])

    def test_public_details_pass(self):
        for text in [
            "https://api.signet.kaleidoswap.com/v2/swap/reverse",
            "localhost 127.0.0.1:3000 and 0.0.0.0",
            "version 10.0.3 and 172.15.0.1 and 100.128.0.1",
            "/home/runner/work/x and /Users/you/project and /home/<user>/x",
            "-----BEGIN PUBLIC KEY-----",
        ]:
            with self.subTest(text=text):
                self.assertEqual(rules(text), [])

    def test_allow_marker_skips_a_line(self):
        self.assertEqual(rules(f"{TAILNET}  # public-content: allow"), [])

    def test_denylist_match_is_not_printed(self):
        found = check.findings(
            [("t:1", "uses project-x here")], [check.re.compile("project-x")]
        )
        self.assertEqual(found, [("t:1", "private denylist", "(not shown)")])

    def test_denylist_from_env_and_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "list"
            path.write_text("# comment\n\nfrom-file\n")
            patterns = check.load_denylist(
                {
                    "PUBLIC_CONTENT_DENYLIST": "from-env",
                    "PUBLIC_CONTENT_DENYLIST_FILE": str(path),
                }
            )
        self.assertEqual([p.pattern for p in patterns], ["from-env", "from-file"])


class DiffTests(unittest.TestCase):
    def test_added_lines_keep_file_and_line_numbers(self):
        diff = (
            "diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n"
            "@@ -1,0 +4,2 @@\n+first\n+second\n"
            "diff --git a/b.md b/b.md\n--- a/b.md\n+++ b/b.md\n@@ -9 +9 @@\n-old\n+new\n"
        )
        self.assertEqual(
            check.added_lines(diff),
            [("a.md:4", "first"), ("a.md:5", "second"), ("b.md:9", "new")],
        )

    def test_range_checks_added_lines_and_messages_only(self):
        with tempfile.TemporaryDirectory() as tmp:

            def git(*args):
                subprocess.run(
                    ["git", "-C", tmp, *args], check=True, capture_output=True
                )

            git("init", "-q")
            git("config", "user.email", "t@example.com")
            git("config", "user.name", "t")
            Path(tmp, "f.md").write_text(f"old {TAILNET}\n")
            git("add", ".")
            git("commit", "-qm", "base")
            Path(tmp, "f.md").write_text(f"old {TAILNET}\nnew line\n")
            git("commit", "-qam", f"mention {ADMIN}")
            result = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "scripts/check_public_content.py"),
                    "--range",
                    "HEAD~1..HEAD",
                ],
                check=False,
                cwd=tmp,
                capture_output=True,
                text=True,
                env={"PATH": "/usr/bin:/bin", "HOME": tmp},
            )
        self.assertEqual(result.returncode, 1)
        self.assertIn("maker operator route", result.stderr)
        self.assertNotIn("tailnet", result.stderr)


if __name__ == "__main__":
    unittest.main()
