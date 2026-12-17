from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_affected_tests as runner


REPO_ROOT = Path(__file__).resolve().parents[1]


class RunAffectedTestsTest(unittest.TestCase):
    def test_detect_vcs_respects_repo_metadata(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".git").mkdir()
            self.assertEqual(runner.detect_vcs(root), "git")

            (root / ".libra").mkdir()
            self.assertEqual(runner.detect_vcs(root), "libra")
            self.assertEqual(runner.detect_vcs(root, "git"), "git")

    def test_expand_braces(self):
        self.assertEqual(
            runner.expand_braces("src/internal/operation/{store,middleware}.rs"),
            [
                "src/internal/operation/store.rs",
                "src/internal/operation/middleware.rs",
            ],
        )

    def test_cli_init_and_util_changes_include_maintenance_and_init_test(self):
        commands, warnings = runner.build_test_commands(
            REPO_ROOT,
            [
                "src/cli.rs",
                "src/command/init.rs",
                "crates/libra-core/src/utils/util.rs",
                "tests/check_repository_schema.py",
            ],
            use_nextest=True,
            skip_lint=False,
        )
        labels = [label for label, _ in commands]
        self.assertIn("rustfmt", labels)
        self.assertIn("clippy", labels)
        self.assertIn("static-guard:maintenance", labels)
        self.assertIn("static-guard:serial-registry", labels)
        self.assertIn("python:check_repository_schema", labels)
        self.assertIn("command_test:command::init_test", labels)
        self.assertIn("command_test:command::upload_pack_test", labels)
        self.assertTrue(any("High-risk shared files" in w for w in warnings))


if __name__ == "__main__":
    unittest.main()
