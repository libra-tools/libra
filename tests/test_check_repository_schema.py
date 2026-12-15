from contextlib import closing
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest


GATE = Path(__file__).with_name("check_repository_schema.py")


class RepositorySchemaGateTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        common = root / "main" / ".libra"
        common.mkdir(parents=True)
        self.checkout = root / "linked"
        local = self.checkout / ".libra"
        local.mkdir(parents=True)
        (local / "commondir").write_text(str(common), encoding="utf-8")
        self.database = common / "libra.db"
        self.fixture = root / "fixture.db"
        for path in (self.database, self.fixture):
            with closing(sqlite3.connect(path)) as db:
                db.executescript("""
                    CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, name TEXT);
                    INSERT INTO schema_versions VALUES (2026111702, 'symbolic_ref');
                    CREATE TABLE existing (value INTEGER);
                """)

    def run_gate(self, path, sql, child_status=0, extra_env=None):
        env = os.environ.copy()
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(GATE), "--checkout", str(self.checkout), "--",
             sys.executable, "-c",
             "import sqlite3, sys; db = sqlite3.connect(sys.argv[1]); "
             "db.executescript(sys.argv[2]); db.close(); sys.exit(int(sys.argv[3]))",
             str(path), sql, str(child_status)],
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )

    def test_successful_child_that_upgrades_linked_common_database_fails(self):
        result = self.run_gate(self.database, """
            CREATE TABLE pseudo_reference (name TEXT);
            INSERT INTO schema_versions VALUES (2026120601, 'pseudo_reference');
        """)
        self.assertEqual(result.returncode, 1)
        self.assertIn(str(self.database), result.stderr)
        self.assertIn("2026120601", result.stderr)

    def test_unreceipted_ddl_fails(self):
        result = self.run_gate(self.database, "CREATE TABLE stray (value INTEGER)")
        self.assertEqual(result.returncode, 1)
        self.assertIn("Changed table: stray", result.stderr)

    def test_fixture_migration_and_repository_data_change_pass(self):
        result = self.run_gate(self.fixture, "CREATE TABLE fixture_only (value INTEGER)")
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.run_gate(self.database, "INSERT INTO existing VALUES (1)")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_child_failure_is_preserved_when_schema_is_unchanged(self):
        result = self.run_gate(self.fixture, "SELECT 1", child_status=7)
        self.assertEqual(result.returncode, 7, result.stderr)

    def test_wal_database_snapshot_does_not_touch_host_sidecars(self):
        # Keep an active WAL connection open so -wal and -shm sidecars remain present.
        with closing(sqlite3.connect(self.database)) as live_conn:
            live_conn.execute("PRAGMA journal_mode=WAL")
            live_conn.execute("PRAGMA wal_autocheckpoint=0")
            live_conn.execute("INSERT INTO existing VALUES (42)")
            live_conn.commit()

            wal_path = Path(f"{self.database}-wal")
            shm_path = Path(f"{self.database}-shm")
            self.assertTrue(wal_path.exists(), "active WAL connection must keep -wal sidecar")
            self.assertTrue(shm_path.exists(), "active WAL connection must keep -shm sidecar")

            files = [self.database, wal_path, shm_path]
            before = [
                (p.exists(), p.read_bytes() if p.exists() else None, p.stat().st_mtime_ns if p.exists() else None)
                for p in files
            ]
            result = self.run_gate(self.fixture, "SELECT 1")
            self.assertEqual(result.returncode, 0, result.stderr)
            after = [
                (p.exists(), p.read_bytes() if p.exists() else None, p.stat().st_mtime_ns if p.exists() else None)
                for p in files
            ]
            self.assertEqual(after, before)

            # Uncheckpointed DDL written to the active WAL must still be detected.
            ddl_result = self.run_gate(
                self.database,
                "PRAGMA wal_autocheckpoint=0; CREATE TABLE wal_only_table (id INTEGER)",
            )
            self.assertEqual(ddl_result.returncode, 1)
            self.assertIn("Changed table: wal_only_table", ddl_result.stderr)

    def test_capture_database_schema_change_fails(self):
        capture_dir = self.database.parent / "private"
        capture_dir.mkdir(parents=True, exist_ok=True)
        capture_db = capture_dir / "capture.db"
        with closing(sqlite3.connect(capture_db)) as db:
            db.executescript("""
                CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, name TEXT);
                INSERT INTO schema_versions VALUES (2026111601, 'capture_database');
            """)
        result = self.run_gate(capture_db, "CREATE TABLE capture_drift (id INTEGER)")
        self.assertEqual(result.returncode, 1)
        self.assertIn(str(capture_db), result.stderr)
        self.assertIn("Changed table: capture_drift", result.stderr)

    def test_additional_protected_storage_schema_change_fails(self):
        extra_storage = self.database.parent.parent / "extra" / ".libra"
        extra_storage.mkdir(parents=True)
        extra_db = extra_storage / "libra.db"
        with closing(sqlite3.connect(extra_db)) as db:
            db.executescript("""
                CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, name TEXT);
                INSERT INTO schema_versions VALUES (2026111702, 'symbolic_ref');
            """)
        result = self.run_gate(
            extra_db,
            "CREATE TABLE extra_drift (id INTEGER)",
            extra_env={"LIBRA_PROTECTED_REPO_STORAGE": str(extra_storage)},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn(str(extra_db), result.stderr)
        self.assertIn("Changed table: extra_drift", result.stderr)

    def test_checkout_symlink_retarget_fails(self):
        root = self.checkout.parent
        alt_checkout = root / "alt_checkout"
        alt_libra = alt_checkout / ".libra"
        alt_libra.mkdir(parents=True)
        alt_db = alt_libra / "libra.db"
        with closing(sqlite3.connect(alt_db)) as db:
            db.executescript("""
                CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, name TEXT);
                INSERT INTO schema_versions VALUES (2026111702, 'symbolic_ref');
            """)
        link = root / "checkout_link"
        link.symlink_to(self.checkout)
        result = subprocess.run(
            [
                sys.executable,
                str(GATE),
                "--checkout",
                str(link),
                "--",
                sys.executable,
                "-c",
                "import os, sys; os.unlink(sys.argv[1]); os.symlink(sys.argv[2], sys.argv[1])",
                str(link),
                str(alt_checkout),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn(str(alt_db), result.stderr)


if __name__ == "__main__":
    unittest.main()
