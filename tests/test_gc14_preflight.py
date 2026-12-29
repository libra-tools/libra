"""GC-14 preflight guard tests (SQR-470 / SQR-471).

Run with ``pytest -v tests/test_gc14_preflight.py``.  The guard is
``tests/gc14_preflight.py``; ``python3 tests/test_gc14_preflight.py
--workflow-cases --<group>`` forwards its arguments to it, and invoked with
no arguments the file runs these tests under pytest.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tests" / "gc14_preflight.py"
sys.path.insert(0, str(SCRIPT.parent))
from test_approved_source_distinction import recipe_mutations
import gc14_preflight as pf  # noqa: E402

SHA = "a" * 40
HOST_HOME = Path(pwd.getpwuid(os.getuid()).pw_dir)
RELEASE_YML = ROOT / ".github" / "workflows" / "release.yml"
BASE_YML = ROOT / ".github" / "workflows" / "base.yml"
RUNBOOK = ROOT / "tests" / "harness" / "release-runbook.sh"


def run(*argv: str, env=None) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(SCRIPT), *argv], capture_output=True, text=True, env=env)


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def by_check(result: subprocess.CompletedProcess) -> dict:
    return {r["check"]: r for r in json.loads(result.stdout)["results"]}


def freeze(root: Path, test: unittest.TestCase) -> None:
    """Make a clone effectively read-only for this identity.

    Every file becomes ``0o444`` and every directory ``0o555``; the cleanup
    restores ``0o755`` on the directories (top-down) BEFORE the scratch
    TemporaryDirectory is removed, otherwise the cleanup itself would fail.
    """
    dirs: list = []
    for current, names, files in os.walk(str(root)):
        dirs.append(Path(current))
        for name in files:
            (Path(current) / name).chmod(0o444)
    for directory in reversed(dirs):
        directory.chmod(0o555)

    def thaw() -> None:
        for directory in sorted(dirs, key=lambda d: len(d.parts)):
            directory.chmod(0o755)

    test.addCleanup(thaw)


def make_writable(path: Path) -> None:
    """Open one path (file 0o644 / dir 0o755) without touching the rest."""
    path.chmod(0o755 if path.is_dir() else 0o644)


def job_header(text: str, job: str) -> int:
    match = re.search(rf"^  {re.escape(job)}:$", text, re.M)
    assert match, job
    return match.start()


def insert_step(text: str, job: str, step_yaml: str) -> str:
    """Insert ``step_yaml`` (6-space indented) as the first step of ``job``."""
    start = job_header(text, job)
    anchor = "    steps:\n"
    offset = text.index(anchor, start) + len(anchor)
    return text[:offset] + step_yaml + text[offset:]


def remove_job(text: str, job: str) -> str:
    start = job_header(text, job)
    following = re.search(r"^  [A-Za-z0-9_-]+:$", text[start + 1 :], re.M)
    end = start + 1 + following.start() if following else len(text)
    return text[:start] + text[end:]


def step_run_block(text: str, step_name: str) -> str:
    """The literal script of a ``run: |`` step (block indentation stripped)."""
    anchor = f"      - name: {step_name}\n"
    assert text.count(anchor) == 1, step_name
    after = text.split(anchor, 1)[1].split("        run: |\n", 1)[1]
    lines = []
    for line in after.splitlines():
        if line.startswith("          "):
            lines.append(line[10:])
        elif line.strip() == "":
            lines.append("")
        else:
            break
    return "\n".join(lines) + "\n"


class Sandbox:
    def __init__(self, test: unittest.TestCase) -> None:
        # The isolation check rejects TMPDIR under a system temp root and
        # under the host home, so the scratch tree lives in a dedicated
        # directory beside the guard (removed again on cleanup).
        base = Path(os.environ.get("GC14_TEST_SCRATCH") or (ROOT / "tests" / ".gc14-preflight-scratch"))
        base.mkdir(parents=True, exist_ok=True)

        def remove_base() -> None:
            # Registered first so it runs LAST (cleanups are LIFO), after the
            # scratch directory itself has been removed.
            if base.exists() and not any(base.iterdir()):
                base.rmdir()

        test.addCleanup(remove_base)
        self.scratch = tempfile.TemporaryDirectory(prefix="gc14-preflight-", dir=str(base))
        test.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.home = self.root / "home"
        self.home.mkdir()
        (self.home / pf.HOME_MARKER).write_text("gc14\n")
        self.tmp = self.root / "tmp"
        self.tmp.mkdir()
        self.target = self.root / "target"
        self.target.mkdir()
        self.repo = self.root / "repo"
        self.repo.mkdir()

    def acceptance(self, *argv, env=None):
        fake_host = self.root / "fake-host"
        libra = fake_host / ".libra"
        if not libra.exists():
            libra.mkdir(parents=True)
            libra.chmod(0o555)
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(pf, "host_home", return_value=fake_host), mock.patch.dict(os.environ, env or self.env(), clear=True):
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = pf.run(["--repo-root", str(self.repo), *argv])
        return subprocess.CompletedProcess(argv, code, out.getvalue(), err.getvalue())

    def env(self, **overrides) -> dict:
        base = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "CARGO_TARGET_DIR": str(self.target),
        }
        for key, value in overrides.items():
            if value is None:
                base.pop(key, None)
            else:
                base[key] = value
        return base


class IsolationTest(unittest.TestCase):
    def setUp(self):
        self.sb = Sandbox(self)

    def preflight(self, env, *extra) -> subprocess.CompletedProcess:
        return run("--repo-root", str(self.sb.repo), "--home-marker", pf.HOME_MARKER, "--host-home-mode", "report", "--json", "--diagnostic-no-ro", *extra, env=env)

    def failed(self, result) -> dict:
        return {r["check"]: r for r in json.loads(result.stdout)["results"] if not r["ok"]}

    def test_isolated_environment_passes(self):
        result = self.preflight(self.sb.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_source_alias_uses_filesystem_identity(self):
        alias = self.sb.repo.with_name(self.sb.repo.name.upper())
        alias.mkdir(exist_ok=True)
        same = os.path.samefile(alias, self.sb.repo)
        existing = alias / "existing"
        existing.mkdir()
        for target in (existing, existing / "absent"):
            with self.subTest(target=target, same=same):
                self.assertEqual(pf.is_within(target, self.sb.repo), same)
                result = self.preflight(self.sb.env(CARGO_TARGET_DIR=str(target)))
                self.assertEqual("cargo_target_dir" in self.failed(result), same, result.stdout)
        self.assertEqual(pf.is_within(existing / "absent" / "child", self.sb.repo), same)

    def test_host_home_rejected(self):
        result = self.preflight(self.sb.env(HOME=str(HOST_HOME)))
        self.assertEqual(result.returncode, 3)
        self.assertIn("home_not_host", self.failed(result))

    def test_unmarked_home_rejected_even_when_dedicated(self):
        plain = self.sb.root / "plain-home"
        plain.mkdir()
        result = self.preflight(self.sb.env(HOME=str(plain)))
        self.assertEqual(result.returncode, 3)
        self.assertIn("home_marker", self.failed(result))

    def test_home_inside_repo_rejected(self):
        inside = self.sb.repo / "home"
        inside.mkdir()
        (inside / pf.HOME_MARKER).write_text("x")
        result = self.preflight(self.sb.env(HOME=str(inside)))
        self.assertEqual(result.returncode, 3)
        self.assertIn("home_not_repo", self.failed(result))

    def test_system_tmpdir_rejected(self):
        system_tmp = "/tmp"  # the host's public temp dir
        result = self.preflight(self.sb.env(TMPDIR=system_tmp))
        self.assertEqual(result.returncode, 3)
        self.assertIn("tmpdir_not_system", self.failed(result))

    def test_unset_tmpdir_or_cargo_target_dir_rejected(self):
        result = self.preflight(self.sb.env(TMPDIR=None))
        self.assertEqual(result.returncode, 3)
        self.assertIn("tmpdir_set", self.failed(result))
        result = self.preflight(self.sb.env(CARGO_TARGET_DIR=None))
        self.assertEqual(result.returncode, 3)
        self.assertIn("cargo_target_dir", self.failed(result))

    def test_in_tree_cargo_target_dir_rejected(self):
        result = self.preflight(self.sb.env(CARGO_TARGET_DIR=str(self.sb.repo / "target")))
        self.assertEqual(result.returncode, 3)
        self.assertIn("cargo_target_dir", self.failed(result))
        result = self.preflight(self.sb.env(CARGO_TARGET_DIR="relative/target"))
        self.assertEqual(result.returncode, 3)

    def test_config_override_pointing_at_host_rejected(self):
        result = self.preflight(self.sb.env(LIBRA_CONFIG_GLOBAL_DB=str(HOST_HOME / ".libra" / "global.db")))
        self.assertEqual(result.returncode, 3)
        self.assertIn("env_LIBRA_CONFIG_GLOBAL_DB_inside_home", self.failed(result))
        result = self.preflight(self.sb.env(LIBRA_CONFIG_GLOBAL_DB=str(self.sb.home / "global.db")))
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_home_libra_symlink_to_host_rejected(self):
        (self.sb.home / ".libra").symlink_to(HOST_HOME / ".libra", target_is_directory=True)
        result = self.preflight(self.sb.env())
        self.assertEqual(result.returncode, 3)
        self.assertIn("home_libra_not_symlink", self.failed(result))

    def test_credentials_or_backend_overrides_in_env_rejected(self):
        for var, value in (("GH_TOKEN", "ghp_x"), ("GITHUB_TOKEN", "t"), ("LIBRA_BACKEND_CHECKOUT", "/x"), ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "t")):
            result = self.preflight(self.sb.env(**{var: value}))
            self.assertEqual(result.returncode, 3, var)
            self.assertIn("env_no_credentials", self.failed(result))
        result = self.preflight(self.sb.env(CUSTOM_SECRET="s"), "--forbid-env", "CUSTOM_SECRET")
        self.assertEqual(result.returncode, 3)

    def test_host_home_unwritable_mode_reports_current_identity(self):
        """On this host the identity owns ~/.libra, so the strict default must fail closed."""
        if not (HOST_HOME / ".libra").exists():
            self.skipTest("no host ~/.libra to probe")
        result = run("--repo-root", str(self.sb.repo), "--json", "--diagnostic-no-ro", env=self.sb.env())
        self.assertEqual(result.returncode, 3)
        self.assertIn("host_libra_unwritable", self.failed(result))


class ReadOnlyManifestTest(unittest.TestCase):
    def setUp(self):
        self.sb = Sandbox(self)
        self.ro = self.sb.root / "ro-clone"
        (self.ro / "docs").mkdir(parents=True)
        (self.ro / "README.md").write_text("readme\n")
        (self.ro / "docs" / "plan.md").write_text("plan\n")
        self.manifest = self.sb.root / "manifest.txt"
        self.manifest.write_text(f"{sha256(self.ro / 'README.md')}  README.md\n{sha256(self.ro / 'docs' / 'plan.md')}  docs/plan.md\n")

    def check(self, *extra) -> subprocess.CompletedProcess:
        return run("--skip-isolation", "--diagnostic-no-ro", "--ro-repo", str(self.ro), "--ro-manifest", str(self.manifest), "--json", *extra)

    def acceptance(self, *extra) -> subprocess.CompletedProcess:
        """A full acceptance run (isolated environment + read-only baseline)."""
        return self.sb.acceptance("--json", "--ro-repo", str(self.ro), "--ro-manifest", str(self.manifest), *extra)

    def test_unchanged_clone_passes(self):
        self.assertEqual(self.check().returncode, 0)

    def test_modified_read_only_file_rejected(self):
        (self.ro / "README.md").write_text("tampered\n")
        result = self.check()
        self.assertEqual(result.returncode, 3)
        self.assertIn("README.md", by_check(result)["ro_manifest_entries"]["detail"]["modified"])

    def test_missing_file_rejected(self):
        (self.ro / "docs" / "plan.md").unlink()
        result = self.check()
        self.assertEqual(result.returncode, 3)
        self.assertEqual(by_check(result)["ro_manifest_entries"]["detail"]["missing"], ["docs/plan.md"])

    def test_added_file_rejected_only_in_strict_listing(self):
        (self.ro / "notes.txt").write_text("x")
        self.assertEqual(self.check().returncode, 0)
        result = self.check("--strict-ro-listing")
        self.assertEqual(result.returncode, 3)
        self.assertEqual(by_check(result)["ro_listing_exact"]["detail"]["added"], ["notes.txt"])
        result = self.check("--strict-ro-listing", "--ro-ignore", "notes.txt")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(by_check(result)["ro_no_symlinks"]["detail"], {"symlinks": []})

    def test_empty_manifest_is_not_a_pass(self):
        self.manifest.write_text("\n")
        result = self.check()
        self.assertEqual(result.returncode, 4)
        self.assertIn("empty", result.stderr)

    def test_json_manifest_supported(self):
        self.manifest.write_text(json.dumps({"files": {"README.md": sha256(self.ro / "README.md"), "docs/plan.md": sha256(self.ro / "docs" / "plan.md")}}))
        self.assertEqual(self.check("--strict-ro-listing").returncode, 0)
        self.manifest.write_text(json.dumps([{"path": "README.md", "sha256": sha256(self.ro / "README.md")}, {"path": "docs/plan.md", "sha256": sha256(self.ro / "docs" / "plan.md")}]))
        self.assertEqual(self.check("--strict-ro-listing").returncode, 0)

    def test_require_ro_readonly_rejects_writable_clone(self):
        result = self.check("--require-ro-readonly")
        self.assertEqual(result.returncode, 3, "the synthetic clone is writable by this identity")
        detail = by_check(result)["ro_not_writable"]["detail"]
        self.assertIn(".", detail["writable_directories"])
        self.assertIn("docs", detail["writable_directories"])

    # SQR-470 ER-05 P1-04: the read-only proof covers every directory and every
    # monitored file, not just the clone root.
    def frozen_clone(self, *, extra: tuple = ()) -> subprocess.CompletedProcess:
        freeze(self.ro, self)
        return self.check("--require-ro-readonly", *extra)

    def test_fully_frozen_clone_passes(self):
        result = self.frozen_clone()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        detail = by_check(result)["ro_not_writable"]["detail"]
        self.assertEqual((detail["writable_directories"], detail["writable_files"]), ([], []))
        self.assertEqual(detail["files_checked"], 2)

    def test_writable_nested_file_under_frozen_root_rejected(self):
        result = self.frozen_clone()
        self.assertEqual(result.returncode, 0)
        make_writable(self.ro / "docs" / "plan.md")
        result = self.check("--require-ro-readonly")
        self.assertEqual(result.returncode, 3)
        detail = by_check(result)["ro_not_writable"]["detail"]
        self.assertEqual(detail["writable_files"], ["docs/plan.md"])
        self.assertEqual(detail["writable_directories"], [])

    def test_writable_subdirectory_under_frozen_root_rejected(self):
        self.frozen_clone()
        make_writable(self.ro / "docs")
        result = self.check("--require-ro-readonly")
        self.assertEqual(result.returncode, 3)
        self.assertEqual(by_check(result)["ro_not_writable"]["detail"]["writable_directories"], ["docs"])

    def test_writable_config_db_under_frozen_root_rejected(self):
        config = self.ro / ".libra" / "config.db"
        config.parent.mkdir()
        config.write_bytes(b"sqlite")
        self.manifest.write_text(f"{sha256(self.ro / 'README.md')}  README.md\n{sha256(self.ro / 'docs' / 'plan.md')}  docs/plan.md\n{sha256(config)}  .libra/config.db\n")
        result = self.frozen_clone(extra=("--strict-ro-listing",))
        self.assertEqual(result.returncode, 0, result.stdout)
        make_writable(config)
        result = self.check("--require-ro-readonly", "--strict-ro-listing")
        self.assertEqual(result.returncode, 3)
        self.assertEqual(by_check(result)["ro_not_writable"]["detail"]["writable_files"], [".libra/config.db"])

    # P2-01: duplicate JSON object keys and duplicate list paths are rejected.
    def test_json_duplicate_object_key_rejected(self):
        digest = sha256(self.ro / "README.md")
        # Written raw: json.dumps would collapse the duplicate key silently.
        self.manifest.write_text('{"files": {"README.md": "' + digest + '", "docs/plan.md": "' + sha256(self.ro / "docs" / "plan.md") + '", "README.md": "' + digest + '"}}')
        result = self.check()
        self.assertEqual(result.returncode, 4)
        self.assertIn("repeats the key 'README.md'", result.stderr)

    def test_json_duplicate_list_path_rejected(self):
        digest = sha256(self.ro / "README.md")
        self.manifest.write_text(json.dumps([{"path": "README.md", "sha256": digest}, {"path": "docs/plan.md", "sha256": sha256(self.ro / "docs" / "plan.md")}, {"path": "./README.md", "sha256": digest}]))
        result = self.check()
        self.assertEqual(result.returncode, 4)
        self.assertIn("more than once", result.stderr)

    # SQR-470 P1-06: dotfiles are preserved and escaping / duplicate / symlink
    # entries are refused instead of being silently normalised.
    def test_dotfile_entry_keeps_its_leading_dot(self):
        config = self.ro / ".libra" / "config.db"
        config.parent.mkdir()
        config.write_bytes(b"sqlite")
        self.manifest.write_text(f"{sha256(config)}  ./.libra/config.db\n")
        self.assertEqual(pf.parse_manifest(self.manifest), {".libra/config.db": sha256(config)})
        self.manifest.write_text(json.dumps({"files": {"./.libra/config.db": sha256(config)}}))
        self.assertEqual(pf.parse_manifest(self.manifest), {".libra/config.db": sha256(config)})
        self.assertEqual(self.check().returncode, 0)
        config.write_bytes(b"tampered")
        result = self.check()
        self.assertEqual(result.returncode, 3)
        self.assertEqual(by_check(result)["ro_manifest_entries"]["detail"]["modified"], [".libra/config.db"])

    def test_escaping_empty_and_absolute_paths_rejected(self):
        digest = sha256(self.ro / "README.md")
        for bad in ("../escape", "docs/../../escape", "./../escape", "docs/..", "/etc/passwd", "docs//plan.md", "", "./."):
            with self.subTest(path=bad):
                self.manifest.write_text(f"{digest}  {bad}\n")
                result = self.check()
                self.assertEqual(result.returncode, 4, bad)
                self.assertIn("input error", result.stderr)
        self.manifest.write_text(json.dumps({"files": {"docs/../../../escape": digest}}))
        self.assertEqual(self.check().returncode, 4)

    def test_duplicate_entry_rejected(self):
        digest = sha256(self.ro / "README.md")
        self.manifest.write_text(f"{digest}  README.md\n{digest}  ./README.md\n")
        self.assertEqual(self.check().returncode, 4)
        self.manifest.write_text(json.dumps({"files": [{"path": "README.md", "sha256": digest}, {"path": "./README.md", "sha256": digest}]}))
        self.assertEqual(self.check().returncode, 4)

    def test_symlink_escape_rejected(self):
        outside = self.sb.root / "outside"
        outside.mkdir()
        (outside / "plan.md").write_text((self.ro / "docs" / "plan.md").read_text())
        (self.ro / "docs" / "plan.md").unlink()
        (self.ro / "docs" / "plan.md").symlink_to(outside / "plan.md")
        result = self.check()
        self.assertEqual(result.returncode, 3, "a symlink whose digest matches is still an escape")
        self.assertEqual(by_check(result)["ro_manifest_paths"]["detail"]["symlink_or_outside"], ["docs/plan.md"])
        self.assertFalse(by_check(result)["ro_manifest_paths"]["ok"])
        result = self.check("--strict-ro-listing")
        self.assertEqual(by_check(result)["ro_no_symlinks"]["detail"], {"symlinks": ["docs/plan.md"]})
        (self.ro / "docs" / "plan.md").unlink()
        (self.ro / "docs" / "plan.md").write_text("plan\n")
        (self.ro / "linked").symlink_to(outside, target_is_directory=True)
        result = self.check("--strict-ro-listing")
        self.assertEqual(result.returncode, 3)
        self.assertEqual(by_check(result)["ro_no_symlinks"]["detail"]["symlinks"], ["linked"])

    def test_default_acceptance_mode_requires_read_only_baseline(self):
        """SQR-470 P1-05: without --ro-repo/--ro-manifest the default mode refuses."""
        result = run("--skip-isolation", "--json")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.returncode, 4)
        self.assertIn("requires --ro-repo and --ro-manifest", result.stderr)
        result = run("--skip-isolation", "--json", "--ro-repo", str(self.ro))
        self.assertEqual(result.returncode, 4)
        # Supplying the baseline applies strict listing and the read-only check.
        result = run("--skip-isolation", "--json", "--ro-repo", str(self.ro), "--ro-manifest", str(self.manifest))
        self.assertEqual(result.returncode, 3, "the synthetic clone is writable, so acceptance fails closed")
        self.assertIn("ro_not_writable", by_check(result))
        self.assertIn("ro_listing_exact", by_check(result))
        # P1-03: --skip-isolation is diagnostic-only even with the baseline.
        self.assertIs(json.loads(result.stdout)["diagnostic_only"], True)
        result = self.acceptance()
        self.assertEqual(result.returncode, 3, "the synthetic clone is writable, so acceptance fails closed")
        self.assertIs(json.loads(result.stdout)["diagnostic_only"], False)
        self.assertIn("ro_not_writable", by_check(result))
        (self.ro / "notes.txt").write_text("x")
        result = run("--skip-isolation", "--json", "--ro-repo", str(self.ro), "--ro-manifest", str(self.manifest))
        self.assertEqual(by_check(result)["ro_listing_exact"]["detail"]["added"], ["notes.txt"])

    def test_diagnostic_no_ro_is_marked_and_cannot_consume(self):
        result = run("--skip-isolation", "--json", "--diagnostic-no-ro", "--consume-permit", "--permit-ledger", str(self.sb.root / "none.json"), "--permit-id", "p", "--permit-version", "1", "--permit-target-sha", SHA, "--permit-action-kind", "tag-create")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.returncode, 4)
        self.assertIn("--consume-permit cannot be combined with --diagnostic-no-ro --skip-isolation", result.stderr)
        self.assertFalse((self.sb.root / "none.json").exists())
        result = run("--skip-isolation", "--json", "--diagnostic-no-ro")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIs(json.loads(result.stdout)["diagnostic_only"], True)
        self.assertEqual(json.loads(result.stdout)["results"], [])

    def test_skip_isolation_alone_is_diagnostic_only(self):
        """P1-03: --skip-isolation with the read-only baseline still proves the clone, but is never an acceptance run."""
        result = run("--skip-isolation", "--ro-repo", str(self.ro), "--ro-manifest", str(self.manifest), env=self.sb.env())
        self.assertEqual(result.returncode, 3, "the synthetic clone is writable")
        self.assertIn("PREFLIGHT DIAGNOSTIC ONLY (isolation checks skipped (--skip-isolation))", result.stdout)
        freeze(self.ro, self)
        result = run("--skip-isolation", "--json", "--ro-repo", str(self.ro), "--ro-manifest", str(self.manifest))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIs(json.loads(result.stdout)["diagnostic_only"], True)
        self.assertIn("isolation checks skipped (--skip-isolation)", json.loads(result.stdout)["diagnostic_reasons"])
        # The isolated run of the same frozen clone is a full acceptance run.
        result = self.acceptance()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIs(json.loads(result.stdout)["diagnostic_only"], False)


class SourceScanTest(unittest.TestCase):
    def setUp(self):
        self.sb = Sandbox(self)
        self.scan = self.sb.root / "write-set"
        (self.scan / "src").mkdir(parents=True)
        (self.scan / "src" / "lib.rs").write_text(
            "fn a() -> u8 {\n    let v: Option<u8> = Some(1);\n    v.unwrap() // INVARIANT: always Some\n}\n"
            "fn b(x: Option<u8>) -> u8 {\n    x.unwrap()\n}\n"
            "fn c() {\n    let _ = std::process::Command::new(\"ls\").spawn().expect(\"spawn\");\n}\n"
        )
        (self.scan / "tests").mkdir()
        (self.scan / "tests" / "lib_test.rs").write_text("fn t() { let v: Option<u8> = None; v.unwrap(); }\n")
        (self.scan / "docs").mkdir()
        # Built at runtime so the fixture token never appears literally in this file.
        (self.scan / "docs" / "notes.md").write_text("token " + "ghp_" + "A" * 36 + " in docs\n")
        (self.scan / "blob.bin").write_bytes(b"\x00\x01unwrap()\x00")

    def findings(self, *extra) -> subprocess.CompletedProcess:
        return run("--skip-isolation", "--diagnostic-no-ro", "--scan-path", str(self.scan), *extra)

    def test_unwrap_without_invariant_and_secrets_are_flagged(self):
        result = self.findings()
        self.assertEqual(result.returncode, 3)
        out = result.stdout
        self.assertIn("src/lib.rs:6: unapproved unwrap()/expect()", out)
        self.assertIn("src/lib.rs:9: unapproved", out)
        self.assertIn("docs/notes.md:1: secret-like ghp_token", out)
        self.assertNotIn("src/lib.rs:3", out, "INVARIANT-commented unwrap is approved")
        self.assertNotIn("tests/lib_test.rs", out, "test modules may unwrap")
        self.assertNotIn("blob.bin", out, "binary files are skipped")

    def test_allowlist_approves_specific_sites(self):
        allow = self.sb.root / "allow.txt"
        allow.write_text("# approved\nsrc/lib.rs:6\nsrc/lib.rs:9\n")
        result = self.findings("--unwrap-allowlist", str(allow))
        self.assertEqual(result.returncode, 3, "the secret is still flagged")
        self.assertNotIn("src/lib.rs", result.stdout)

    def test_unwrap_allowlist_file_scope(self):
        allow = self.sb.root / "allow-file.txt"
        allow.write_text("src/lib.rs\n")
        (self.scan / "docs" / "notes.md").write_text("clean\n")
        self.assertEqual(self.findings("--unwrap-allowlist", str(allow)).returncode, 0)

    def test_missing_scan_path_fails(self):
        self.assertEqual(self.findings().returncode, 3)
        result = run("--skip-isolation", "--diagnostic-no-ro", "--scan-path", str(self.sb.root / "nope"))
        self.assertEqual(result.returncode, 3)

    def test_write_set_of_this_task_is_clean(self):
        result = run("--skip-isolation", "--diagnostic-no-ro", "--scan-path", str(ROOT / "tests" / "test_gc14_release_permits.py"), "--scan-path", str(ROOT / "tests" / "test_approved_source_distinction.py"), "--scan-path", str(ROOT / "tests" / "test_gc14_preflight.py"), "--scan-path", str(ROOT / "tests" / "gc14_preflight.py"), "--scan-path", str(ROOT / "tests" / "check_sqr472_source.py"), "--scan-path", str(ROOT / "tests" / "test_sqr472_source.py"))
        self.assertEqual(result.returncode, 0, result.stdout)


class PermitIntegrationTest(unittest.TestCase):
    """SQR-470 ER-05 P1-02 / P1-03 / P1-10: permits only flow through a full acceptance run."""

    SCOPE = "libra/releases/v1.0.0/libra-darwin-arm64"

    def setUp(self):
        self.sb = Sandbox(self)
        self.ledger = self.sb.root / "ledger.json"
        self.assertEqual(
            subprocess.run([sys.executable, str(ROOT / "tests" / "gc14_release_permits.py"), "issue", "--ledger", str(self.ledger), "--permit-id", "rel", "--version", "1.0.0", "--target-sha", SHA, "--action-kind", "release-publish", "--channel", "stable", "--scope", self.SCOPE, "--issued-by", "ctl"]).returncode,
            0,
        )
        self.head = self.ledger_head()
        self.permit_args = ("--permit-ledger", str(self.ledger), "--permit-id", "rel", "--permit-version", "1.0.0", "--permit-target-sha", SHA, "--permit-action-kind", "release-publish", "--permit-channel", "stable", "--permit-scope", self.SCOPE, "--permit-expect-head", self.head)
        # SQR-470 P1-05 / ER-05 P1-04: the default acceptance mode requires a
        # read-only baseline, so every permit run carries a fully frozen clone
        # (0o444 files, 0o555 directories) and its manifest.
        self.ro = self.sb.root / "ro-clone"
        (self.ro / "docs").mkdir(parents=True)
        (self.ro / "README.md").write_text("readme\n")
        (self.ro / "docs" / "plan.md").write_text("plan\n")
        self.ro_manifest = self.sb.root / "manifest.txt"
        self.ro_manifest.write_text(f"{sha256(self.ro / 'README.md')}  README.md\n{sha256(self.ro / 'docs' / 'plan.md')}  docs/plan.md\n")
        freeze(self.ro, self)
        self.ro_args = ("--ro-repo", str(self.ro), "--ro-manifest", str(self.ro_manifest))

    def ledger_head(self) -> str:
        import gc14_release_permits as permits

        with permits.ledger_lock(self.ledger, exclusive=False):
            doc = permits.read_ledger(self.ledger)
        return doc["entries"][-1]["digest"]

    def preflight(self, *argv: str, env=None) -> subprocess.CompletedProcess:
        return self.sb.acceptance(*argv, env=env)

    def test_writable_host_refuses_consumption(self):
        host_store = self.sb.root / "fake-host" / ".libra"
        host_store.mkdir(parents=True)
        host_store.chmod(0o755)
        result = self.preflight(*self.ro_args, *self.permit_args, "--consume-permit", "--json")
        self.assertEqual(result.returncode, 3)
        self.assertFalse(by_check(result)["host_libra_unwritable"]["ok"])
        self.assertEqual(self.ledger_head(), self.head)

    def test_weakened_isolation_is_diagnostic_only(self):
        for flags in [("--skip-cargo-target-dir",), ("--host-home-mode", "report")]:
            with self.subTest(flags=flags):
                result = run(*self.ro_args, *self.permit_args, "--consume-permit", *flags, env=self.sb.env())
                self.assertEqual(result.returncode, 4)
                self.assertIn(flags[0], result.stderr)
                report = json.loads(self.preflight(*self.ro_args, *flags, "--json").stdout)
                self.assertTrue(report["diagnostic_only"])
                self.assertIn(flags[0], " ".join(report["diagnostic_reasons"]))
                self.assertEqual(self.ledger_head(), self.head)

    def test_override_requires_matching_effective_environment(self):
        for var in ("HOME", "TMPDIR", "CARGO_TARGET_DIR"):
            flag = "--" + var.lower().replace("_", "-")
            for effective in (None, str(self.sb.root)):
                with self.subTest(var=var, effective=effective):
                    env = self.sb.env(**{var: effective})
                    args = (*self.ro_args, *self.permit_args, "--consume-permit", "--json", flag, self.sb.env()[var])
                    for result in (run("--repo-root", str(self.sb.repo), *args, env=env), self.preflight(*args, env=env)):
                        self.assertEqual(result.returncode, 3, result.stdout)
                        report = json.loads(result.stdout)
                        self.assertTrue(report["diagnostic_only"])
                        self.assertIn(flag, " ".join(report["diagnostic_reasons"]))
                        self.assertFalse(by_check(result)[var.lower() + "_matches_effective_env"]["ok"])
                        self.assertFalse(by_check(result)["permit_consume"]["ok"])
                        self.assertEqual(self.ledger_head(), self.head)

    def test_absolute_overrides_cannot_mask_relative_paths(self):
        variables = ("HOME", "TMPDIR", "CARGO_TARGET_DIR")
        absolute = self.sb.env()
        for group in [(var,) for var in variables] + [variables]:
            env = self.sb.env(**{var: os.path.relpath(absolute[var]) for var in group})
            flags = [arg for var in group for arg in ("--" + var.lower().replace("_", "-"), absolute[var])]
            for consume in ((), (*self.permit_args, "--consume-permit")):
                with self.subTest(group=group, consume=bool(consume)):
                    result = self.preflight(*self.ro_args, *flags, *consume, "--json", env=env)
                    self.assertEqual(result.returncode, 3, result.stdout)
                    report = json.loads(result.stdout)
                    self.assertTrue(report["diagnostic_only"])
                    checks = by_check(result)
                    for var in group:
                        self.assertIn(f"effective {var} {env[var]!r} is relative", " ".join(report["diagnostic_reasons"]))
                        self.assertFalse(checks[var.lower() + "_matches_effective_env"]["ok"])
                        key = var.lower() + ("_set" if var != "CARGO_TARGET_DIR" else "")
                        self.assertFalse(checks[key]["ok"])
                    if consume:
                        self.assertFalse(checks["permit_consume"]["ok"])
                    self.assertEqual(self.ledger_head(), self.head)

    def test_isolated_environment_of_the_sandbox_is_accepted(self):
        result = self.preflight(*self.ro_args, "--json")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIs(json.loads(result.stdout)["diagnostic_only"], False)

    def test_verify_only_does_not_consume(self):
        result = self.preflight(*self.ro_args, *self.permit_args)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("not consumed", result.stdout)
        self.assertEqual(self.ledger_head(), self.head)

    def test_consume_once_then_fail_closed(self):
        first = self.preflight(*self.ro_args, *self.permit_args, "--consume-permit", "--json",
                               "--home", str(self.sb.home) + "/.", "--tmpdir", str(self.sb.tmp),
                               "--cargo-target-dir", str(self.sb.target))
        self.assertEqual(first.returncode, 0, first.stdout)
        self.assertEqual(by_check(first)["permit_consume"]["ok"], True)
        self.assertNotEqual(self.ledger_head(), self.head)
        second = self.preflight(*self.ro_args, *self.permit_args, "--consume-permit")
        self.assertEqual(second.returncode, 3)
        self.assertIn("not consumable", second.stdout)

    def test_consume_refused_when_earlier_check_failed(self):
        result = self.preflight("--json", *self.ro_args, *self.permit_args, "--consume-permit", env=self.sb.env(HOME=str(self.sb.root / "fake-host")))
        self.assertEqual(result.returncode, 3)
        self.assertIn("not consumed: earlier checks failed", result.stdout)
        self.assertIn("home_not_host", [r["check"] for r in json.loads(result.stdout)["results"] if not r["ok"]])
        result = self.preflight(*self.ro_args, *self.permit_args)
        self.assertEqual(result.returncode, 0, "permit must still be unconsumed: " + result.stdout)

    def test_consume_refused_when_read_only_baseline_is_not_proven(self):
        make_writable(self.ro / "README.md")
        result = self.preflight("--json", *self.ro_args, *self.permit_args, "--consume-permit")
        self.assertEqual(result.returncode, 3)
        self.assertIn("not consumed: earlier checks failed", result.stdout)
        self.assertEqual(by_check(result)["ro_not_writable"]["detail"]["writable_files"], ["README.md"])

    def test_mismatched_sha_rejected_before_consume(self):
        args = list(self.permit_args)
        args[args.index("--permit-target-sha") + 1] = "b" * 40
        self.assertEqual(self.preflight(*self.ro_args, *args, "--consume-permit").returncode, 3)
        self.assertEqual(self.preflight(*self.ro_args, *self.permit_args).returncode, 0)

    # P1-02: every binding field is required, nothing is inferred.
    def test_incomplete_permit_args_are_usage_errors(self):
        self.assertEqual(run("--skip-isolation", "--diagnostic-no-ro", "--permit-ledger", str(self.ledger)).returncode, 4)
        required = ("--permit-ledger", str(self.ledger)), ("--permit-id", "rel"), ("--permit-version", "1.0.0"), ("--permit-target-sha", SHA), ("--permit-action-kind", "release-publish"), ("--permit-channel", "stable"), ("--permit-scope", self.SCOPE)
        for drop in required:
            with self.subTest(missing=drop[0]):
                args = [arg for pair in required for arg in pair]
                index = args.index(drop[0])
                del args[index : index + 2]
                result = run("--skip-isolation", "--diagnostic-no-ro", *args, "--permit-expect-head", self.head)
                self.assertEqual(result.returncode, 4, drop)
                self.assertIn(drop[0], result.stderr)

    def test_consume_permit_alone_or_without_ledger_or_id_or_head_fails_closed(self):
        base: list = []
        for label, args in (
            ("alone", ["--consume-permit"]),
            ("no ledger", ["--consume-permit", "--permit-id", "rel", "--permit-version", "1.0.0", "--permit-target-sha", SHA, "--permit-action-kind", "release-publish", "--permit-channel", "stable", "--permit-scope", self.SCOPE, "--permit-expect-head", self.head]),
            ("no id", ["--consume-permit", "--permit-ledger", str(self.ledger), "--permit-version", "1.0.0", "--permit-target-sha", SHA, "--permit-action-kind", "release-publish", "--permit-channel", "stable", "--permit-scope", self.SCOPE, "--permit-expect-head", self.head]),
            ("no expect-head", ["--consume-permit", "--permit-ledger", str(self.ledger), "--permit-id", "rel", "--permit-version", "1.0.0", "--permit-target-sha", SHA, "--permit-action-kind", "release-publish", "--permit-channel", "stable", "--permit-scope", self.SCOPE]),
        ):
            with self.subTest(case=label):
                result = run(*base, *args, env=self.sb.env())
                self.assertEqual(result.returncode, 4, label + ": " + result.stderr)
                self.assertIn("permit integration requires", result.stderr)
        # A complete --consume-permit with --skip-isolation is rejected before anything runs.
        result = run("--skip-isolation", *self.permit_args, "--consume-permit")
        self.assertEqual(result.returncode, 4)
        self.assertIn("--consume-permit cannot be combined with --skip-isolation", result.stderr)
        self.assertEqual(self.ledger_head(), self.head, "no rejected run may touch the ledger")

    def test_consume_permit_refuses_diagnostic_and_audit_modes(self):
        for flag in ("--workflow-cases", "--audit-launchers", "--skip-isolation", "--diagnostic-no-ro"):
            with self.subTest(flag=flag):
                result = run(flag, *self.ro_args, *self.permit_args, "--consume-permit", env=self.sb.env())
                self.assertEqual(result.returncode, 4, result.stderr)
                self.assertIn(f"--consume-permit cannot be combined with {flag}", result.stderr)
        self.assertEqual(self.ledger_head(), self.head)

    # P1-10: the controller-recorded ledger head pins BOTH verify and consume.
    def test_expect_head_drift_between_verify_and_consume_fails_closed(self):
        drifted = list(self.permit_args)
        drifted[drifted.index("--permit-expect-head") + 1] = "f" * 64
        result = self.preflight(*self.ro_args, *drifted, "--consume-permit")
        self.assertEqual(result.returncode, 3, result.stdout)
        self.assertIn("not consumable", result.stdout)
        self.assertIn("!= controller-recorded head", result.stdout)
        self.assertEqual(self.ledger_head(), self.head, "a head mismatch must leave the ledger untouched")
        # Without the head pin the drift would be invisible; with the right head the permit consumes once.
        result = self.preflight(*self.ro_args, *self.permit_args, "--consume-permit")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotEqual(self.ledger_head(), self.head)

    def test_verify_without_matching_head_is_rejected(self):
        args = list(self.permit_args)
        args[args.index("--permit-expect-head") + 1] = "0" * 64
        result = self.preflight(*self.ro_args, *args)
        self.assertEqual(result.returncode, 3, result.stdout)
        self.assertEqual(self.ledger_head(), self.head)

class WorkflowCasesTest(unittest.TestCase):
    def setUp(self):
        # The synthetic isolation case must run outside the system temp roots.
        scratch = Sandbox(self)
        tmp = mock.patch.dict(os.environ, {"TMPDIR": str(scratch.tmp)})
        tmp.start()
        self.addCleanup(tmp.stop)

    def test_every_group_passes_against_the_real_workflows(self):
        result = run("--workflow-cases")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for group in pf.CASES:
            self.assertIn(f"PASS case={group}", result.stdout)

    def test_single_group_flag_from_the_plan_spelling(self):
        for group in ("stable-post", "beta-post", "reject-permit", "trigger-once", "script-puts", "takeover", "first-roster", "objects", "isolation"):
            result = run("--workflow-cases", f"--{group}")
            self.assertEqual(result.returncode, 0, group + result.stdout)
            self.assertIn(f"PASS case={group}", result.stdout)
            self.assertNotIn("PASS case=objects", result.stdout.replace(f"PASS case={group}", "") if group != "objects" else "", "only the requested group runs")

    def test_isolation_case_detects_new_regression_in_synthetic_workflow(self):
        with tempfile.TemporaryDirectory(prefix="gc14-wf-") as scratch:
            wf = Path(scratch)
            base = (ROOT / ".github" / "workflows" / "base.yml").read_text()
            release = (ROOT / ".github" / "workflows" / "release.yml").read_text()
            (wf / "base.yml").write_text(base)
            (wf / "release.yml").write_text(release)
            self.assertEqual(run("--workflow-cases", "--isolation", "--workflows-dir", str(wf)).returncode, 0)
            regressions = {
                "test-upgrade": release + "  bad-job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build --features test-upgrade\n",
                "base-id-token": base + "  signing-job:\n    permissions:\n      id-token: write\n",
                "missing-job": "\n".join(line for line in release.splitlines() if not line.startswith("  request-beta-manifest:")) + "\n",
                "cycle": release + "  loop-a:\n    needs: loop-b\n  loop-b:\n    needs: loop-a\n",
            }
            for name, text in regressions.items():
                (wf / "release.yml" if name != "base-id-token" else wf / "base.yml").write_text(text)
                result = run("--workflow-cases", "--isolation", "--workflows-dir", str(wf))
                self.assertEqual(result.returncode, 3, name)
                self.assertIn("regressions", result.stdout)

    def test_missing_workflows_is_input_error(self):
        with tempfile.TemporaryDirectory(prefix="gc14-empty-") as scratch:
            self.assertEqual(run("--workflow-cases", "--workflows-dir", scratch).returncode, 4)

    def test_isolation_case_rejects_cargo_test_inside_the_id_token_job(self):
        """P1-03 / ER-05 P1-06: the privileged upload job never compiles or tests; the real layout must pass."""
        self.assertEqual(pf.static_workflow_checks(pf.load_workflows(ROOT / ".github" / "workflows")), [])
        release = pf.Workflow(RELEASE_YML.read_text())
        self.assertEqual(release.needs("build-and-upload"), ["windows-regression-test", "build-candidates"])
        self.assertEqual(release.needs("build-candidates"), ["windows-regression-test"])
        self.assertFalse(release.has_cargo_build("build-and-upload"))
        self.assertFalse(release.has_cargo_test("build-and-upload"))
        self.assertFalse(release.has_checkout("build-and-upload"))
        self.assertTrue(release.has_id_token_write("build-and-upload"))
        self.assertTrue(release.has_environment("build-and-upload"))
        self.assertTrue(release.has_cargo_test("windows-regression-test"))
        self.assertFalse(release.has_id_token_write("windows-regression-test"))
        self.assertFalse(release.has_environment("windows-regression-test"))
        self.assertEqual(release.permissions("windows-regression-test"), {"contents": "read"})
        self.assertEqual(release.permissions("build-candidates"), {"contents": "read"})
        self.assertEqual(release.permissions("build-and-upload"), {"contents": "read", "id-token": "write"})
        self.assertTrue(release.has_checkout("build-candidates"))
        with tempfile.TemporaryDirectory(prefix="gc14-wf-") as scratch:
            wf = Path(scratch)
            (wf / "base.yml").write_text(BASE_YML.read_text())
            text = RELEASE_YML.read_text()
            sneaky = "      - name: Sneaky test\n        run: cargo test --lib\n"
            (wf / "release.yml").write_text(insert_step(text, "build-and-upload", sneaky))
            result = run("--workflow-cases", "--isolation", "--workflows-dir", str(wf))
            self.assertEqual(result.returncode, 3, result.stdout)
            self.assertIn("build-and-upload both holds id-token: write and runs cargo tests", result.stdout)
            self.assertIn("only the read-only windows-regression-test job may", result.stdout)
            # A test step in the unprivileged build job is refused as well.
            (wf / "release.yml").write_text(insert_step(text, "build-candidates", sneaky))
            result = run("--workflow-cases", "--isolation", "--workflows-dir", str(wf))
            self.assertEqual(result.returncode, 3, result.stdout)
            self.assertIn("build-candidates runs cargo tests (only windows-regression-test may)", result.stdout)

    def test_channel_contract(self):
        original = RELEASE_YML.read_text()
        for label, mutated in recipe_mutations(original):
            with self.subTest(label=label):
                self.assertNotEqual(original, mutated)
                failures = pf.static_workflow_checks({"base.yml": pf.Workflow(BASE_YML.read_text()),
                                                      "release.yml": pf.Workflow(mutated)})
                self.assertTrue(failures, label)

    def test_official_release_flag_is_required_per_platform(self):
        original = RELEASE_YML.read_text()
        flag = '          LIBRA_OFFICIAL_RELEASE_BUILD: "1"\n'
        self.assertEqual(original.count(flag), 2)
        for platform, mutated in (("Unix", original.replace(flag, "", 1)),
                                  ("Windows", "".join(original.rsplit(flag, 1)))):
            with self.subTest(platform=platform):
                failures = pf.static_workflow_checks({"base.yml": pf.Workflow(BASE_YML.read_text()),
                                                      "release.yml": pf.Workflow(mutated)})
                self.assertEqual([reason for reason in failures if "LIBRA_OFFICIAL_RELEASE_BUILD" in reason],
                                 [f"release.yml: Build Dual-Channel Binaries ({platform}) "
                                  'expected exactly one LIBRA_OFFICIAL_RELEASE_BUILD: "1" in step env'])

    def test_regression_comments_and_continuations(self):
        text = RELEASE_YML.read_text().replace(
            "cargo test --locked", "cargo test `\n              --locked", 1
        ).replace("--exact --nocapture)", "--exact --nocapture) # capture output", 1)
        self.assertEqual(pf._check_test_job(pf.Workflow(text)), [])

    def test_mandatory_regression_and_upload_steps(self):
        text = RELEASE_YML.read_text()
        regression = "      - name: Run Windows pinned-workdir regression test"
        verify = "      - name: Verify release candidates"
        changes = [
            ('@("storage-sqlite", "storage-redb,storage-queue")', '@("storage-sqlite,storage-redb,storage-queue")'),
            ("cargo test --locked", "cargo test"),
            ("--no-default-features --features $features", "--features $features"),
            ("--exact", ""), ("--lib $testName", "--lib"), ("-p libra-core", "-p libra"),
            ("test result: ok", "result"), ("$out = (& cargo test", "# $out = (& cargo test"),
            ("$out = (& cargo test", 'Write-Output "cargo test'),
            ("needs: build-and-upload", "needs: build-candidates"),
            ("needs: update-homebrew-tap", "needs: build-and-upload"),
            ('[ "$actual" = "$expected" ]', ''), ('sha256sum "$f"', 'true'),
            ('cmp "$dir/libra-windows-amd64"', ''), ('cmp "$dir/libra-windows-amd64.sha256"', ''),
            ("verify_dir build-beta", "echo verify_dir build-beta"),
            ("actions/download-artifact@", "actions/checkout@"),
            ("Verify Windows suffixless object\n        if: matrix.target.os == 'windows'",
             "Verify Windows suffixless object\n        if: false"),
        ]
        loop = 'foreach ($features in @("storage-sqlite", "storage-redb,storage-queue")) {'
        cargo = next(row.strip() for row in text.splitlines() if "$out = (& cargo test" in row)
        changes.extend([
            (loop, "return\n          " + loop),
            (loop, "exit 0\n          " + loop),
            (loop, loop + '\n            if ($features -ne "storage-sqlite") { continue }'),
            (loop, "if ($false) {\n          " + loop),
            (loop, loop + "\n            break"),
            (cargo, "if ($false) { " + cargo + " }"),
            (cargo, cargo + " || true"),
            ('$ErrorActionPreference = "Stop"', '$ErrorActionPreference = "Continue"'),
            ("$PSNativeCommandUseErrorActionPreference = $true", ""),
            ('throw "Windows regression test', 'return # "Windows regression test'),
            ("verify_dir build-beta", "verify_dir build-beta || true"),
            ("verify_dir build-beta", "if false; then\n            verify_dir build-beta\n          fi"),
            ("verify_dir build-stable", "exit 0\n          verify_dir build-stable"),
            ("fail() {", "set +e\n          fail() {"),
            ("fail() {", "fail() { return 0; } #"),
            ('[ -s "$f" ]', '[ -s "$f" ] || :'),
            ("for dir in build-stable build-beta; do", "for dir in build-stable build-beta; do\n            continue"),
        ])
        for suffix in ("", ".sha256"):
            cmp = f'cmp "$dir/libra-windows-amd64{suffix}" "$dir/libra-windows-amd64.exe{suffix}"'
            changes.append((cmp + " \\\n" + text.split(cmp, 1)[1].splitlines()[1],
                            cmp + " || true"))
        for anchor, indent in [("  windows-regression-test:", 4), (regression, 8), (verify, 8)]:
            for gate in ("if: false", "continue-on-error: true", "if: github.ref"):
                changes.append((anchor, anchor + "\n" + " " * indent + gate))
        for anchor in (regression, verify, "      - name: Verify Windows suffixless object"):
            for gate in ("if : false", '"if": false', "'if' : false", "continue-on-error : true",
                         "'continue-on-error': true", '"continue-on-error" : true',
                         'continue-on-error: false\n        "continue-on-error" : false'):
                changes.append((anchor, anchor + "\n        " + gate))
        changes.append((verify, verify + "\n        'name' : Verify release candidates"))
        for old, new in changes:
            with self.subTest(old=old, new=new):
                mutated = text.replace(old, new, 1)
                self.assertNotEqual(mutated, text)
                self.assertTrue(pf.static_workflow_checks({"base.yml": pf.Workflow(BASE_YML.read_text()),
                                                           "release.yml": pf.Workflow(mutated)}))

    def test_workflow_negative_controls(self):
        """ER-05 P1-05 / P1-06 / P1-09: every documented property of the split is enforced (static API, fast)."""
        text = RELEASE_YML.read_text()
        windows_recipe = '@("storage-sqlite", "storage-redb,storage-queue")'
        self.assertEqual(text.count(windows_recipe), 1)
        stable_build = "RUSTFLAGS=\"-C strip=symbols\" cargo build --locked --release --target-dir target-stable --no-default-features --features storage-sqlite,keyring --bin libra"
        self.assertEqual(text.count(stable_build), 1)
        controls = {
            "deleted-windows-regression-test": (remove_job(text, "windows-regression-test"), "missing jobs ['windows-regression-test']"),
            "windows-regression-test-without-permissions": (text.replace("    runs-on: windows-latest\n    permissions:\n      contents: read\n", "    runs-on: windows-latest\n"), "windows-regression-test has no explicit permissions block"),
            "windows-regression-test-with-id-token": (text.replace("    runs-on: windows-latest\n    permissions:\n      contents: read\n", "    runs-on: windows-latest\n    permissions:\n      contents: read\n      id-token: write\n"), "windows-regression-test holds id-token: write"),
            "windows-regression-test-in-environment": (text.replace("    runs-on: windows-latest\n", "    runs-on: windows-latest\n    environment: release-artifacts-windows-amd64\n"), "windows-regression-test declares a release environment"),
            "windows-one-recipe-missing": (text.replace(windows_recipe, '@("storage-sqlite")'), "does not run the ['storage-queue', 'storage-redb'] test recipe"),
            "build-candidates-needs-test-job": (text.replace("    needs: [windows-regression-test]\n", ""), "build-candidates must need windows-regression-test"),
            "build-candidates-id-token": (text.replace("      contents: read\n    strategy:", "      contents: read\n      id-token: write\n    strategy:"), "build-candidates holds id-token: write (only build-and-upload may)"),
            "build-candidates-environment": (text.replace("    permissions:\n      contents: read\n    strategy:\n      fail-fast: true", "    permissions:\n      contents: read\n    environment: release-candidates\n    strategy:\n      fail-fast: true"), "build-candidates declares a release environment"),
            "quoted-test-upgrade": (text.replace(stable_build, 'RUSTFLAGS="-C strip=symbols" cargo build --locked --release --target-dir target-stable --no-default-features --features "storage-sqlite,keyring,test-upgrade" --bin libra'), "builds with test-upgrade"),
            "single-quoted-test-upgrade": (text.replace(stable_build, "RUSTFLAGS=\"-C strip=symbols\" cargo build --locked --release --target-dir target-stable --no-default-features --features='storage-sqlite,keyring,test-upgrade' --bin libra"), "builds with test-upgrade"),
            "short-flag-test-upgrade": (text.replace(stable_build, "RUSTFLAGS=\"-C strip=symbols\" cargo build --locked --release --target-dir target-stable --no-default-features -F storage-sqlite,test-upgrade --bin libra"), "builds with test-upgrade"),
            "all-features": (text.replace(stable_build, "RUSTFLAGS=\"-C strip=symbols\" cargo build --locked --release --target-dir target-stable --all-features --bin libra"), "builds with --all-features"),
            "unresolved-github-expression": (text.replace(stable_build, "RUSTFLAGS=\"-C strip=symbols\" cargo build --locked --release --target-dir target-stable --no-default-features --features ${{ matrix.features }} --bin libra"), "unresolved"),
            "unresolved-shell-variable": (text.replace(stable_build, "RUSTFLAGS=\"-C strip=symbols\" cargo build --locked --release --target-dir target-stable --no-default-features --features $RELEASE_FEATURES --bin libra"), "unresolved"),
            "unapproved-feature": (text.replace("--features storage-sqlite,storage-redb,storage-queue,keyring --bin libra", "--features storage-sqlite,storage-redb,storage-queue,keyring,fastcdc --bin libra", 1), "outside the approved set"),
            "upload-needs-no-build-job": (text.replace("    needs: [windows-regression-test, build-candidates]\n", "    needs: [windows-regression-test]\n"), "build-and-upload must need build-candidates"),
            "upload-needs-no-test-job": (text.replace("    needs: [windows-regression-test, build-candidates]\n", "    needs: [build-candidates]\n"), "build-and-upload must need windows-regression-test"),
            "upload-with-cargo-build": (insert_step(text, "build-and-upload", "      - name: Sneaky build\n        run: cargo build --release\n"), "build-and-upload runs a cargo build (compilation must live in build-candidates)"),
            "upload-with-cargo-test": (insert_step(text, "build-and-upload", "      - name: Sneaky test\n        run: cargo nextest run\n"), "build-and-upload both holds id-token: write and runs cargo tests"),
            "upload-with-checkout": (insert_step(text, "build-and-upload", "      - name: Sneaky checkout\n        uses: actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5\n"), "build-and-upload must not check out source"),
            "upload-without-id-token": (text.replace("      contents: read\n      id-token: write # only to obtain short-term upload URLs from the broker\n    # Per-leg environments", "      contents: read\n    # Per-leg environments"), "build-and-upload must hold id-token: write"),
            "upload-without-environment": (text.replace("    environment: release-artifacts-${{ matrix.target.os }}-${{ matrix.target.arch }}\n    strategy:", "    strategy:"), "build-and-upload must run in its per-leg release environment"),
            "upload-without-verification": (text.replace("              [ \"$got\" = \"$want\" ] || fail \"$f size $got != sidecar $want\"\n", ""), "does not verify the byte-size sidecars"),
            "upload-without-sha-verification": (text.replace("              expected=\"$(tr -d '[:space:]' < \"$f.sha256\")\"\n", ""), "does not verify the sha256 sidecars"),
        }
        for name, (mutated, needle) in controls.items():
            with self.subTest(control=name):
                self.assertNotEqual(mutated, text, f"{name}: mutation did not apply")
                with tempfile.TemporaryDirectory(prefix="gc14-wf-") as scratch:
                    wf = Path(scratch)
                    (wf / "base.yml").write_text(BASE_YML.read_text())
                    (wf / "release.yml").write_text(mutated)
                    workflows = pf.load_workflows(wf)
                    failures = pf.static_workflow_checks(workflows)
                    self.assertTrue(any(needle in f for f in failures), f"{name}: expected {needle!r} in {failures}")
                    if name in ("upload-with-cargo-build", "deleted-windows-regression-test", "quoted-test-upgrade"):
                        result = run("--workflow-cases", "--isolation", "--workflows-dir", str(wf))
                        self.assertEqual(result.returncode, 3, name + result.stdout)

    def test_command_positions(self):
        for separator in (";", "&&", "||", "|"):
            script = f'echo "log {separator} cargo build" {separator} FOO="x y" cargo +nightly build -Ftest-upgrade'
            self.assertEqual(list(pf.contract.cargo_commands(script)), [("build", ["-Ftest-upgrade"])])
        for line in ('throw "stable cargo build failed"', 'Write-Output "abc; cargo test"',
                     'echo cargo build', 'echo x # cargo test', '# & cargo test', 'echo "x | cargo rustc"'):
            self.assertEqual(list(pf.contract.cargo_commands(line)), [], line)

    def test_feature_recipe_parser_shapes(self):
        """P1-09: quoted, =-joined, -F, variable-bound and unresolved recipes are all parsed."""
        release = pf.Workflow(RELEASE_YML.read_text())
        self.assertEqual(sorted(release.build_features("build-candidates")), ["keyring", "storage-queue", "storage-redb", "storage-sqlite"])
        body = (
            "  job:\n    steps:\n      - run: |\n          cargo build --no-default-features --features 'a,b'\n"
            "          cargo build --no-default-features --features=\"c\"\n"
            "          cargo build --no-default-features -F d\n"
            "          $recipe = \"e,f\"\n          cargo build --no-default-features --features $recipe\n"
            "          cargo build --no-default-features --features ${{ matrix.features }}\n"
            "          cargo build --no-default-features --features $UNSET_VAR\n"
            "          # cargo build --features commented-out\n"
            "          cargo build --no-default-features --features g \\\n            --bin libra\n"
        )
        wf = pf.Workflow("jobs:\n" + body)
        recipes = wf.feature_recipes("job")
        self.assertEqual([sorted(r["features"]) for r in recipes if not r["unresolved"]], [["a", "b"], ["c"], ["d"], ["e", "f"], ["g"]])
        self.assertEqual(sum(r["unresolved"] for r in recipes), 2)
        self.assertEqual(len(wf.cargo_commands("job")), 7)
        self.assertEqual(pf._resolve_feature_value("$features", release.jobs["windows-regression-test"]), ["storage-sqlite", "storage-redb,storage-queue"])

    def test_audit_launchers_reports_env_clear_without_home(self):
        with tempfile.TemporaryDirectory(prefix="gc14-launch-") as scratch:
            root = Path(scratch)
            (root / "good.rs").write_text('Command::new("libra").env_clear().env("HOME", home);\n')
            (root / "bad.rs").write_text('Command::new("libra").env_clear();\n')
            findings, entries = pf.audit_launchers(root, fallback=True)
            self.assertEqual(entries, 2)
            self.assertEqual([f.split(": ")[0] for f in findings], [f"{root.name}/bad.rs:1"])
            self.assertIn("env_clear() without a private HOME", findings[0])
            expected = 4 if pf.launcher_audit_module() is None else 3  # fail closed without the module, fail on the finding with it
            self.assertEqual(run("--workflow-cases", "--audit-launchers", "--launcher-scan", str(root), "--isolation").returncode, expected)
            self.assertEqual(run("--workflow-cases", "--audit-launchers", "--strict-launchers", "--launcher-scan", str(root), "--isolation").returncode, expected)

    def test_audit_launchers_scope_is_the_enclosing_fn_not_the_file(self):
        """P1-04: HOME in another function, a comment or a literal does not excuse a site."""
        with tempfile.TemporaryDirectory(prefix="gc14-launch-") as scratch:
            root = Path(scratch)
            good = (
                "fn spawn(home: &Path) {\n"
                "    let status = std::process::Command::new(\"libra\").env_clear().env(\"HOME\", home).status();\n"
                "    let _ = status;\n}\n"
            )
            # HOME appears in the file, but only in a different function.
            bad = good + 'fn launch(cmd: &mut std::process::Command) {\n    cmd.env_clear();\n    cmd.env("PATH", "/usr/bin");\n}\n'
            # Delegating to the shared isolated environment is accepted.
            delegate = 'impl Gc14TestEnv { fn apply_isolated_env(&self, cmd: &mut Command) { cmd.env_clear(); cmd.env("HOME", &self.home); cmd.env("PATH", gc14::PATH); } }\nfn call(env: &Gc14TestEnv, cmd: &mut Command) { env.apply_isolated_env(cmd); }\n'
            # Commented / string-literal occurrences are not code.
            noise = (
                "// cmd.env_clear(); then .env(\"HOME\", x) somewhere\n"
                "fn writes() { std::fs::write(\"f.rs\", \"cmd.env_clear(); cmd.env(\\\"HOME\\\", 1);\").unwrap(); }\n"
                "fn not_code() { let s = r#\"env_clear()\"#; let _ = s; }\n"
            )
            for name, text, expected in (("good", good, []), ("bad", bad, ["bad/fixture.rs:6"]), ("delegate", delegate, []), ("noise", noise, [])):
                with self.subTest(file=name):
                    case_dir = root / name
                    case_dir.mkdir()
                    (case_dir / "fixture.rs").write_text(text)
                    findings, _entries = pf.audit_launchers(root, fallback=True)
                    self.assertEqual([f.split(": ")[0] for f in findings], [f"{root.name}/{e}" for e in expected])
                shutil.rmtree(root / name)
            findings, entries = pf.audit_launchers(root, fallback=True)
            self.assertEqual((findings, entries), ([], 0))
            self.assertEqual(run("--audit-launchers", "--launcher-scan", str(root)).returncode, 3 if pf.launcher_audit_module() else 4, "no launch site found is never a pass; a missing module fails closed")
            empty = root / "empty"
            empty.mkdir()
            self.assertEqual(run("--audit-launchers", "--launcher-scan", str(empty)).returncode, 3 if pf.launcher_audit_module() else 4)
            self.assertEqual(run("--audit-launchers", "--launcher-scan", str(root / "missing")).returncode, 4)

    def test_standalone_audit_launchers_scans_tests_and_fails_closed(self):
        module = pf.launcher_audit_module()
        result = run("--audit-launchers")
        structured = run("--audit-launchers", "--json")
        if module is None:
            # P1-07 wiring: without tests/gc14_launcher_audit.py the standalone audit is a closed failure.
            self.assertEqual(result.returncode, 4, result.stdout + result.stderr)
            self.assertIn("gc14_launcher_audit.py is missing", result.stdout)
            self.assertIn("FAIL audit-launchers", result.stdout)
            self.assertEqual(structured.returncode, 4)
            return
        verdict = "PASS audit-launchers" if result.returncode == 0 else "FAIL audit-launchers"
        self.assertIn(verdict, result.stdout)
        self.assertIn("case=audit-launchers scan=tests", result.stdout)
        self.assertEqual(structured.returncode, result.returncode)
        report = json.loads(structured.stdout)
        self.assertEqual(report["scan_root"], "tests")
        self.assertGreater(report["entries"], 0)
        for key in ("entries", "libra_launches_checked", "env_clear_sites_checked"):
            self.assertIn(key, report)
        self.assertIs(report["diagnostic_only"], False)
        self.assertEqual(result.returncode, 0 if not report["findings"] else 3)
        for finding in report["findings"]:
            self.assertRegex(finding, r"^tests/[^:]+:\d+: (?:env_clear\(\) "
                             r"(?:without a private HOME|HOME points at a system temp root|HOME is copied from the ambient environment)"
                             r"|direct Libra launch Command::new\(.+\) "
                             r"(?:without a private HOME|with HOME at a system temp root|with HOME copied from the ambient environment))")
        diagnostic = run("--audit-launchers", "--json", "--diagnostic-launchers")
        self.assertEqual(diagnostic.returncode, 0, diagnostic.stdout)
        self.assertIs(json.loads(diagnostic.stdout)["diagnostic_only"], True)
        self.assertEqual(json.loads(diagnostic.stdout)["findings"], report["findings"])

    def test_launcher_audit_delegates_to_the_module_when_present(self):
        """P1-07: the module is the single implementation; tuple and dict results are normalised."""
        with tempfile.TemporaryDirectory(prefix="gc14-launch-") as scratch:
            root = Path(scratch)
            (root / "good.rs").write_text('fn a(h: &Path) { std::process::Command::new("libra").env_clear().env("HOME", h); }\n')
            fake = types.ModuleType("gc14_launcher_audit")
            calls = []

            def tuple_scan(scan_root):
                calls.append(scan_root)
                return ["x/good.rs:9: env_clear() without a private HOME"], 3

            fake.audit_launchers = tuple_scan
            previous = sys.modules.get("gc14_launcher_audit")
            sys.modules["gc14_launcher_audit"] = fake
            try:
                self.assertIs(pf.launcher_audit_module(), fake)
                self.assertEqual(pf.audit_launchers(root), (["x/good.rs:9: env_clear() without a private HOME"], 3))
                self.assertEqual(calls, [root])
                report = pf.run_launcher_audit(root)
                self.assertEqual((report["entries"], report["findings"], report["ok"]), (3, ["x/good.rs:9: env_clear() without a private HOME"], False))
                self.assertIsNone(report["libra_launches_checked"])
                self.assertIsNone(report["env_clear_sites_checked"])
                self.assertEqual(pf.run(["--audit-launchers", "--launcher-scan", str(root), "--json"]), 3)
                self.assertEqual(pf.run(["--audit-launchers", "--launcher-scan", str(root), "--json", "--diagnostic-launchers"]), 0)
                fake.audit_launchers = lambda scan_root: (["x/good.rs:9: direct Libra launch"], {"entries": 2, "libra_launches_checked": 1, "env_clear_sites_checked": 1})
                report = pf.run_launcher_audit(root)
                self.assertEqual((report["entries"], report["ok"], report["libra_launches_checked"], report["env_clear_sites_checked"]), (2, False, 1, 1))
                fake.audit_launchers = lambda scan_root: {"findings": [], "entries": 2, "libra_launches_checked": 1, "env_clear_sites_checked": 1}
                report = pf.run_launcher_audit(root)
                self.assertEqual((report["ok"], report["libra_launches_checked"], report["env_clear_sites_checked"]), (True, 1, 1))
                fake.audit_launchers = lambda scan_root: "unexpected"
                with self.assertRaises(pf.CheckFailed):
                    pf.audit_launchers(root)
            finally:
                if previous is None:
                    sys.modules.pop("gc14_launcher_audit", None)
                else:
                    sys.modules["gc14_launcher_audit"] = previous
            if pf.launcher_audit_module() is None:
                with self.assertRaises(pf.CheckFailed):
                    pf.audit_launchers(root)  # no fallback: closed failure
                findings, entries = pf.audit_launchers(root, fallback=True)
                self.assertEqual((findings, entries), ([], 1))
                stats = pf.local_launcher_stats(findings, entries, root)
                self.assertEqual((stats["libra_launches_checked"], stats["env_clear_sites_checked"]), (1, 1))

    def test_direct_script_entry_points(self):
        """``tests/gc14_preflight.py`` and ``tests/test_gc14_preflight.py --workflow-cases`` forward to the guard."""
        wrapper = subprocess.run([sys.executable, str(ROOT / "tests" / "gc14_preflight.py"), "--workflow-cases", "--trigger-once"], capture_output=True, text=True)
        self.assertEqual(wrapper.returncode, 0, wrapper.stdout + wrapper.stderr)
        self.assertIn("PASS case=trigger-once", wrapper.stdout)
        run_workflow_wrapper = subprocess.run([sys.executable, str(ROOT / "tests" / "test_gc14_preflight.py"), "--workflow-cases", "--trigger-once"], capture_output=True, text=True)
        self.assertEqual(run_workflow_wrapper.returncode, 0, run_workflow_wrapper.stdout)


class ReleaseRunbookJobSetTest(unittest.TestCase):
    """P1-01: the runbook's EXPECTED_JOBS is exactly the 14-job expansion of release.yml."""

    @staticmethod
    def expected_jobs_from_runbook() -> list:
        text = RUNBOOK.read_text()
        match = re.search(r"local EXPECTED_JOBS='(.*?)'", text, re.S)
        assert match, "EXPECTED_JOBS not found in release-runbook.sh"
        return json.loads(match.group(1))

    @staticmethod
    def expanded_jobs_from_workflow() -> list:
        names = []
        for job, lines in pf.Workflow(RELEASE_YML.read_text()).jobs.items():
            body = "\n".join(lines)
            template = re.search(r"^    name: (.+)$", body, re.M)
            if job not in ("build-candidates", "build-and-upload"):
                names.append(template[1] if template else job)
                continue
            assert template
            matrix = body.split("      matrix:\n", 1)[1].split("\n    steps:", 1)[0]
            components = re.search(r"component: \[(.+)\]", matrix)[1].split(",")
            targets = [dict(field.strip().split(": ", 1) for field in row.split(","))
                       for row in re.findall(r"^          - \{ (.+) \}$", matrix, re.M)]
            assert any(t["os"] == "windows" and t.get("toolchain") == "nightly" for t in targets)
            for component in components:
                for target in targets:
                    values = {"component": component.strip(), **{"target." + k: v for k, v in target.items()}}
                    names.append(re.sub(r"\$\{\{ matrix\.([\w.]+) \}\}", lambda m: values[m[1]], template[1]))
        return names

    def test_runbook_conclusions(self):
        # Execute the actual shell branch and jq filters, isolated from gh and publishing.
        text = RUNBOOK.read_text()
        gate = text[text.index("  local tap_exception="):text.index("  jq -r '[.jobs[].name] | sort | .[]'")]
        gate = gate.replace("/tmp/issue-vg/vg09/run.json", "run.json")
        script = 'set -eu\nfail() { echo "$*" >&2; exit 1; }\ncheck() {\n' + gate + "\n}\ncheck"
        expected = self.expected_jobs_from_runbook()
        tap = {"update-homebrew-tap": "failure", "verify-homebrew-formula": "skipped"}
        with tempfile.TemporaryDirectory() as scratch:
            for conclusion, changes, allow, success in [
                ("success", {}, "0", True),
                ("success", {expected[0]: "skipped"}, "0", False),
                ("success", {expected[1]: "neutral"}, "1", False),
                ("failure", tap, "0", False),
                ("failure", tap, "1", True),
                ("failure", {**tap, expected[5]: "cancelled"}, "1", False),
            ]:
                with self.subTest(changes=changes, allow=allow):
                    run = dict(status="completed", conclusion=conclusion, event="push", headBranch="v1.0.0",
                               headSha=SHA, jobs=[dict(name=n, conclusion=changes.get(n, "success")) for n in expected])
                    Path(scratch, "run.json").write_text(json.dumps(run))
                    env = dict(os.environ, V="1.0.0", SHA=SHA, LIBRA_ALLOW_TAP_ONLY_FAILURE=allow)
                    result = subprocess.run(["bash", "-c", script], env=env, cwd=scratch, capture_output=True)
                    self.assertEqual(result.returncode, 0 if success else 1, result.stderr)

    def test_runbook_job_set_matches_the_workflow_expansion(self):
        expected = self.expected_jobs_from_runbook()
        expanded = self.expanded_jobs_from_workflow()
        self.assertEqual(len(expanded), 14, expanded)
        self.assertEqual(sorted(expected), sorted(expanded))
        self.assertEqual(len(expected), 14)
        for name in ("windows-regression-test", "upload-install-scripts", "update-homebrew-tap", "verify-homebrew-formula", "request-stable-manifest", "request-beta-manifest"):
            self.assertIn(name, expected)
        self.assertEqual(sum(name.startswith("build-candidates (") for name in expected), 4)
        self.assertEqual(sum(name.startswith("build-and-upload (") for name in expected), 4)

    def test_runbook_diagnostic_and_syntax(self):
        text = RUNBOOK.read_text()
        self.assertNotIn("nine", text)
        self.assertIn("expected the 14 documented jobs", text)
        self.assertIn("fourteen-job set", text)
        self.assertEqual(subprocess.run(["bash", "-n", str(RUNBOOK)]).returncode, 0)

    def test_runbook_jq_gate_rejects_a_job_set_drift(self):
        """The exact jq filter the runbook applies, against synthetic run.json files."""
        if shutil.which("jq") is None:
            self.skipTest("jq not installed")
        expected = self.expected_jobs_from_runbook()
        runbook = RUNBOOK.read_text()
        match = re.search(r"jq -e --argjson exp \"\$EXPECTED_JOBS\" \\\n\s*'\[\.jobs\[\]\.name\] \| sort == \(\$exp \| sort\)'", runbook)
        self.assertIsNotNone(match, "the runbook's job-set jq filter changed; keep this test in sync")
        filt = "[.jobs[].name] | sort == ($exp | sort)"
        with tempfile.TemporaryDirectory(prefix="gc14-runbook-") as scratch:
            run_json = Path(scratch) / "run.json"
            run_json.write_text(json.dumps({"jobs": [{"name": n} for n in expected]}))
            ok = subprocess.run(["jq", "-e", "--argjson", "exp", json.dumps(expected), filt, str(run_json)], capture_output=True, text=True)
            self.assertEqual(ok.returncode, 0, ok.stderr)
            # The pre-split nine-job set (no build-candidates) must fail the gate.
            nine = [n for n in expected if not n.startswith("build-candidates (")]
            run_json.write_text(json.dumps({"jobs": [{"name": n} for n in nine]}))
            drifted = subprocess.run(["jq", "-e", "--argjson", "exp", json.dumps(expected), filt, str(run_json)], capture_output=True, text=True)
            self.assertNotEqual(drifted.returncode, 0)
            extra = expected + ["build-and-upload (libra, extra, os, arch, runner)"]
            run_json.write_text(json.dumps({"jobs": [{"name": n} for n in extra]}))
            self.assertNotEqual(subprocess.run(["jq", "-e", "--argjson", "exp", json.dumps(expected), filt, str(run_json)], capture_output=True).returncode, 0)


class ReleaseVerifyStepTest(unittest.TestCase):
    """The trusted upload job's verification script really verifies (executed locally)."""

    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="gc14-verify-")
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        # macOS has no sha256sum: shim it to shasum so the Linux script runs here.
        if shutil.which("sha256sum") is None:
            shim = self.bin / "sha256sum"
            shim.write_text('#!/usr/bin/env bash\nshasum -a 256 "$@"\n')
            shim.chmod(0o755)
            self.addCleanup(os.environ.__setitem__, "PATH", os.environ["PATH"])
            os.environ["PATH"] = f"{self.bin}:{os.environ['PATH']}"

    def stage(self, name: str, channel: str, content: bytes, *, sha=None, size=None, exe_copy=None) -> Path:
        directory = self.root / f"build-{channel}"
        directory.mkdir(exist_ok=True)
        payload = directory / name
        payload.write_bytes(content)
        payload.chmod(0o755)
        digest = sha or hashlib.sha256(content).hexdigest()
        (directory / f"{name}.sha256").write_text(digest)
        (directory / f"{name}.size").write_text(str(size if size is not None else len(content)))
        if exe_copy is not None:
            (directory / f"{name}.exe").write_bytes(exe_copy)
            (directory / f"{name}.exe.sha256").write_text(digest)
            (directory / f"{name}.exe.size").write_text(str(len(exe_copy)))
        return payload

    def verify(self, windows: bool = False) -> subprocess.CompletedProcess:
        script = step_run_block(RELEASE_YML.read_text(), "Verify release candidates")
        windows_script = step_run_block(RELEASE_YML.read_text(), "Verify Windows suffixless object")
        self.assertIn("cmp \"$dir/libra-windows-amd64\" \"$dir/libra-windows-amd64.exe\"", windows_script)
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}")
        combined = script + (windows_script if windows else "")
        return subprocess.run(["bash", "-c", combined], cwd=str(self.root), capture_output=True, text=True, env=env)

    def test_unix_candidates_pass(self):
        self.stage("libra-darwin-arm64", "stable", b"stable-binary")
        self.stage("libra-darwin-arm64", "beta", b"beta-binary")
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("verified build-stable/libra-darwin-arm64 (13 bytes", result.stdout)

    def test_windows_candidates_pass_with_byte_identical_exe(self):
        for channel in ("stable", "beta"):
            self.stage("libra-windows-amd64", channel, b"pe-binary", exe_copy=b"pe-binary")
        result = self.verify(windows=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_tampered_payload_rejected(self):
        self.stage("libra-linux-amd64", "stable", b"original")
        self.stage("libra-linux-amd64", "beta", b"beta")
        payload = self.root / "build-stable" / "libra-linux-amd64"
        payload.write_bytes(b"tampered!!")
        result = self.verify()
        self.assertEqual(result.returncode, 1)
        self.assertIn("sha256", result.stdout)

    def test_size_drift_rejected(self):
        self.stage("libra-linux-amd64", "stable", b"abc", size=4)
        self.stage("libra-linux-amd64", "beta", b"beta")
        result = self.verify()
        self.assertEqual(result.returncode, 1)
        self.assertIn("size 3 != sidecar 4", result.stdout)

    def test_empty_payload_missing_sidecar_and_divergent_exe_rejected(self):
        self.stage("libra-linux-amd64", "stable", b"")
        self.stage("libra-linux-amd64", "beta", b"beta")
        result = self.verify()
        self.assertEqual(result.returncode, 1)
        self.assertIn("is empty", result.stdout)
        (self.root / "build-stable" / "libra-linux-amd64").write_bytes(b"x")
        (self.root / "build-stable" / "libra-linux-amd64.size").unlink()
        result = self.verify()
        self.assertEqual(result.returncode, 1)
        self.assertIn(".size sidecar is missing", result.stdout)
        (self.root / "build-stable" / "libra-linux-amd64.size").write_text("1")
        (self.root / "build-stable" / "libra-linux-amd64.sha256").write_text(hashlib.sha256(b"x").hexdigest())
        (self.root / "build-stable" / "libra-linux-amd64.exe").write_bytes(b"y")
        (self.root / "build-stable" / "libra-linux-amd64.exe.sha256").write_text(hashlib.sha256(b"y").hexdigest())
        (self.root / "build-stable" / "libra-linux-amd64.exe.size").write_text("1")
        result = self.verify(windows=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("not byte-identical", result.stdout)

    def test_missing_candidate_directory_rejected(self):
        self.stage("libra-darwin-arm64", "stable", b"s")
        result = self.verify()
        self.assertEqual(result.returncode, 1)
        self.assertIn("build-beta is missing", result.stdout)


class EvidenceDocCliReferencesTest(unittest.TestCase):
    """P2-03 (synthetic): evidence docs must run the guard, never the test wrapper with --workflow-cases.

    The repository evidence file itself is owned by the coordinator; this
    test only pins the rule on synthetic markdown so the helper can be reused.
    """

    @staticmethod
    def cli_references(markdown: str) -> list:
        return re.findall(r"tests/(?:test_)?gc14_preflight\.py[^`|)\]\n]*", markdown)

    @staticmethod
    def wrapper_with_cases(markdown: str) -> list:
        return [ref for ref in EvidenceDocCliReferencesTest.cli_references(markdown) if ref.startswith("tests/test_gc14_preflight.py") and "--workflow-cases" in ref]

    def test_guard_invocations_are_accepted_and_wrapper_invocations_flagged(self):
        good = "| SQR-470 | run `python3 -B tests/gc14_preflight.py --workflow-cases --isolation` and `tests/gc14_preflight.py --audit-launchers` |\n"
        bad = "4. `python3 tests/test_gc14_preflight.py --workflow-cases`, launcher audit (`tests/gc14_preflight.py --audit-launchers`)\n"
        self.assertEqual(self.wrapper_with_cases(good), [])
        self.assertEqual(len(self.cli_references(good)), 2)
        self.assertEqual(self.wrapper_with_cases(bad), ["tests/test_gc14_preflight.py --workflow-cases"])
        self.assertEqual(len(self.cli_references(bad)), 2)

    def test_wave1_evidence_doc_uses_guard_not_test_wrapper_for_workflow_cases(self):
        evidence = ROOT / "docs" / "development" / "plan" / "sqr-evidence" / "wave-0-1-foundation.md"
        text = evidence.read_text(encoding="utf-8")
        self.assertEqual(self.wrapper_with_cases(text), [])
        self.assertGreaterEqual(len(self.cli_references(text)), 2)


class ReceiptModelTest(unittest.TestCase):
    def test_pre_and_post_receipts_must_pair_per_attempt(self):
        jobs = ["build-and-upload", "upload-install-scripts"]
        good = [(j, s, "run-1", "1") for j in jobs for s in ("pre", "post")]
        self.assertTrue(pf.verify_receipts(good, jobs))
        self.assertFalse(pf.verify_receipts([r for r in good if r != ("upload-install-scripts", "post", "run-1", "1")], jobs))
        self.assertFalse(pf.verify_receipts(good + [("build-and-upload", "post", "run-1", "2")], jobs))


class RealSandboxSmokeTest(unittest.TestCase):
    """Check the supplied sandbox without provisioning a controller marker."""

    def test_sandbox_home_tmpdir_and_target(self):
        env = dict(os.environ)
        result = run("--repo-root", str(ROOT), "--json", "--diagnostic-no-ro", env=env)
        report = json.loads(result.stdout)
        failed = [r for r in report["results"] if not r["ok"]]
        marked = (Path(env["HOME"]) / pf.HOME_MARKER).is_file()
        self.assertEqual(by_check(result)["home_marker"]["ok"], marked)
        if not marked:
            self.assertEqual(result.returncode, pf.EXIT_FAILED)
            self.assertFalse(report["ok"])
            self.assertIn("home_marker", {r["check"] for r in failed})
        allowed = {"home_marker", "cargo_target_dir", "host_libra_unwritable"}
        if os.path.samefile(env["HOME"], HOST_HOME):
            self.assertEqual(result.returncode, pf.EXIT_FAILED)
            self.assertFalse(by_check(result)["home_not_host"]["ok"])
            allowed.add("home_not_host")
        if env.get("TMPDIR") and any(Path(root).resolve() in Path(env["TMPDIR"]).resolve().parents
                                     for root in pf.SYSTEM_TEMP_ROOTS):
            self.assertEqual(result.returncode, pf.EXIT_FAILED)
            self.assertFalse(by_check(result)["tmpdir_not_system"]["ok"])
            allowed.add("tmpdir_not_system")
        self.assertTrue(all(r["check"] in allowed for r in failed), failed)


def main(argv: list) -> int:
    """``--workflow-cases ...`` forwards to the guard; no arguments runs this suite."""
    if "--workflow-cases" in argv:
        return subprocess.run([sys.executable, str(SCRIPT), *argv]).returncode
    if argv:
        return subprocess.run([sys.executable, str(SCRIPT), *argv]).returncode
    try:
        import pytest  # type: ignore

        return pytest.main([__file__, "-v"])
    except ImportError:
        return 0 if unittest.main(verbosity=2, exit=False).result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
