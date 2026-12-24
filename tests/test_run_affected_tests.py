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

    def test_test_source_changes_select_registered_targets(self):
        cases = {
            "tests/agent_import_test.rs": "agent_ai_suite",
            "tests/agent_bridge_suite/protocol_test.rs": "agent_ai_suite",
            "tests/harness/agent_local_capture.rs": "agent_ai_suite",
            "tests/db_migration_test.rs": "storage_core_suite",
            "tests/db_migration/configuration_barrier.rs": "storage_core_suite",
            "tests/db_migration/role_scope.rs": "storage_core_suite",
            "tests/code_cli_dispatch_test.rs": "misc_core_suite",
            "tests/compat/stash_subcommand_surface.rs": "compat_suite",
            "tests/compat/matrix_alignment.rs": "compat_matrix_alignment",
            "tests/agent_rpc_span_test.rs": "agent_rpc_span_test",
            "tests/managed_cloud_sync.rs": "managed_cloud_sync",
        }
        for use_nextest in (False, True):
            for source, expected in cases.items():
                with self.subTest(source=source, nextest=use_nextest):
                    commands, _ = runner.build_test_commands(
                        REPO_ROOT, [source], use_nextest=use_nextest, skip_lint=True
                    )
                    selections = {
                        args[args.index("--test") + 1]
                        for label, args in commands
                        if label.startswith("integration:")
                    }
                    self.assertEqual(selections - {"compat_suite", expected}, set())
                    self.assertIn(expected, selections)

    def test_gated_source_prompts_for_explicit_feature_without_running_it(self):
        commands, warnings = runner.build_test_commands(
            REPO_ROOT, ["tests/media_fastcdc_test.rs"], use_nextest=True, skip_lint=True
        )
        self.assertNotIn("integration:media_fastcdc_test", {label for label, _ in commands})
        self.assertTrue(any("media_fastcdc_test" in w and "--features fastcdc" in w for w in warnings))


if __name__ == "__main__":
    unittest.main()
