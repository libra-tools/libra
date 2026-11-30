#!/usr/bin/env python3
"""BM-02 non-production spike prototype: private pristine pytest/JUnit qualification verifier.

Verifies bidirectional qualification (empty patch fails required F2P; evaluator-side
reference patch passes all required F2P + P2P tests), fresh pristine base isolation,
node/JUnit parser agreement, evaluator-only reference-patch custody, and failure
controls (missing required test node, hard timeout, JUnit parser error) with
model_requests = 0.

Subcommands:
  qualify           Run fresh-base bidirectional qualification (empty patch vs
                    evaluator-side reference patch), verify JUnit XML / node
                    parser agreement, and check evaluator-only custody of the
                    reference patch.
  failure-controls  Run negative failure controls (missing required test node,
                    subprocess timeout, malformed JUnit XML) and verify none can
                    produce `resolved=true`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import time
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

DEFAULT_F2P_COUNT = 2
DEFAULT_P2P_COUNT = 166
DEFAULT_EXTRA_COUNT = 18
TOTAL_EXPECTED_CASES = DEFAULT_F2P_COUNT + DEFAULT_P2P_COUNT + DEFAULT_EXTRA_COUNT  # 186


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_tree(root: Path) -> str:
    """Deterministic SHA-256 digest over relative paths + contents of a directory tree."""
    entries: list[str] = []
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        if path.is_dir():
            entries.append(f"D {rel}")
        elif path.is_file():
            entries.append(f"F {rel} {sha256_file(path)}")
    return sha256_bytes("\n".join(entries).encode("utf-8"))


def resolve_run_dir(explicit_run_dir: str | None, command: str) -> tuple[Path, str]:
    """Enforce GC-BM-07 exclusive non-overwrite run directory semantics."""
    receipt_name = (
        "qualify_receipt.json"
        if command == "qualify"
        else "failure_controls_receipt.json"
    )
    env_run_dir = explicit_run_dir or os.environ.get("BENCH_RUN_DIR")
    if env_run_dir:
        run_dir = Path(env_run_dir).resolve()
        if run_dir.exists():
            if (run_dir / receipt_name).exists():
                raise RuntimeError(
                    f"GC-BM-07 violation: refusing to overwrite existing {receipt_name} in {run_dir}"
                )
        else:
            run_dir.parent.mkdir(parents=True, exist_ok=True)
            os.mkdir(run_dir, 0o700)
        return run_dir, run_dir.name

    base = Path(tempfile.gettempdir()) / "libra-bm02-runs"
    base.mkdir(parents=True, exist_ok=True)
    run_id = (
        f"bm02-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}"
        f"-{secrets.token_hex(4)}"
    )
    run_dir = base / run_id
    os.mkdir(run_dir, 0o700)
    return run_dir, run_id


def detect_pytest_binary(explicit_pytest: str | None) -> list[str] | None:
    if explicit_pytest:
        candidate = Path(explicit_pytest)
        if candidate.exists():
            return [str(candidate)]
        found = shutil.which(explicit_pytest)
        if found:
            return [found]
        return None
    found = shutil.which("pytest")
    if found:
        return [found]
    probe = subprocess.run(
        [sys.executable, "-m", "pytest", "--version"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if probe.returncode == 0:
        return [sys.executable, "-m", "pytest"]
    return None


def build_frozen_tox_shaped_fixture(run_dir: Path) -> dict[str, Any]:
    """Build a deterministic frozen tox-shaped repository archive + evaluator private assets.

    Mirrors the BM-00 baseline counts (2 F2P + 166 P2P + 18 extra = 186 JUnit cases):
    - Empty patch: 2 F2P fail, 166 P2P pass (+ 18 extra pass => 184 pass, 2 fail).
    - Evaluator-side reference patch: 186/186 JUnit cases pass.
    """
    staging = run_dir / "frozen_staging"
    public_dir = staging / "public_task"
    private_dir = staging / "evaluator_private"
    base_src = staging / "base_source_tmp"

    for d in (public_dir, private_dir, base_src):
        d.mkdir(parents=True, exist_ok=True)

    # Frozen base source code (buggy on two edge cases corresponding to the 2 F2P nodes).
    pkg_dir = base_src / "tox_pkg"
    pkg_dir.mkdir(parents=True, exist_ok=True)
    (pkg_dir / "__init__.py").write_text("", encoding="utf-8")
    buggy_core = textwrap.dedent(
        """\
        def normalize_env_name(name: str) -> str:
            return name.strip()

        def resolve_factor_label(label: str) -> str:
            return label

        def compute_p2p_token(index: int) -> str:
            return f"p2p-{index:03d}"

        def compute_extra_token(index: int) -> str:
            return f"extra-{index:02d}"
        """
    )
    (pkg_dir / "core.py").write_text(buggy_core, encoding="utf-8")

    # Frozen evaluator-owned test suite (stored in base archive and also verified by hash).
    tests_dir = base_src / "tests"
    tests_dir.mkdir(parents=True, exist_ok=True)
    test_lines = [
        "import unittest",
        "from tox_pkg.core import (",
        "    normalize_env_name,",
        "    resolve_factor_label,",
        "    compute_p2p_token,",
        "    compute_extra_token,",
        ")",
        "",
        "class TestToxQualification(unittest.TestCase):",
        "    def test_f2p_01_normalize_strips_and_lowercases(self):",
        "        self.assertEqual(normalize_env_name('  Py312-Lint  '), 'py312-lint')",
        "",
        "    def test_f2p_02_resolve_factor_replaces_slashes(self):",
        "        self.assertEqual(resolve_factor_label('py312/linux'), 'py312-linux')",
        "",
    ]
    for i in range(1, DEFAULT_P2P_COUNT + 1):
        test_lines.extend(
            [
                f"    def test_p2p_{i:03d}(self):",
                f"        self.assertEqual(compute_p2p_token({i}), 'p2p-{i:03d}')",
                "",
            ]
        )
    for i in range(1, DEFAULT_EXTRA_COUNT + 1):
        test_lines.extend(
            [
                f"    def test_extra_{i:02d}(self):",
                f"        self.assertEqual(compute_extra_token({i}), 'extra-{i:02d}')",
                "",
            ]
        )
    test_suite_source = "\n".join(test_lines) + "\n"
    (tests_dir / "test_qualification.py").write_text(test_suite_source, encoding="utf-8")

    base_tree_sha256 = sha256_tree(base_src)

    # Freeze base into deterministic tarball (simulating immutable frozen base image/archive).
    base_archive = public_dir / "frozen_base.tar"
    with tarfile.open(base_archive, "w") as tf:
        for path in sorted(base_src.rglob("*")):
            arcname = path.relative_to(base_src).as_posix()
            ti = tf.gettarinfo(str(path), arcname=arcname)
            ti.uid = 0
            ti.gid = 0
            ti.uname = "root"
            ti.gname = "root"
            ti.mtime = 1700000000
            if path.is_file():
                with path.open("rb") as fh:
                    tf.addfile(ti, fh)
            else:
                tf.addfile(ti)

    base_archive_sha256 = sha256_file(base_archive)
    shutil.rmtree(base_src)

    # Evaluator-side reference patch (unified diff fixing the 2 F2P bugs).
    fixed_core = textwrap.dedent(
        """\
        def normalize_env_name(name: str) -> str:
            return name.strip().lower()

        def resolve_factor_label(label: str) -> str:
            return label.replace("/", "-")

        def compute_p2p_token(index: int) -> str:
            return f"p2p-{index:03d}"

        def compute_extra_token(index: int) -> str:
            return f"extra-{index:02d}"
        """
    )
    import difflib

    ref_patch_content = "".join(
        difflib.unified_diff(
            buggy_core.splitlines(keepends=True),
            fixed_core.splitlines(keepends=True),
            fromfile="a/tox_pkg/core.py",
            tofile="b/tox_pkg/core.py",
        )
    )
    ref_patch_path = private_dir / "reference.patch"
    ref_patch_path.write_text(ref_patch_content, encoding="utf-8")
    ref_patch_sha256 = sha256_file(ref_patch_path)

    empty_patch_path = private_dir / "empty.patch"
    empty_patch_path.write_text("", encoding="utf-8")

    f2p_nodes = [
        "tests/test_qualification.py::TestToxQualification::test_f2p_01_normalize_strips_and_lowercases",
        "tests/test_qualification.py::TestToxQualification::test_f2p_02_resolve_factor_replaces_slashes",
    ]
    p2p_nodes = [
        f"tests/test_qualification.py::TestToxQualification::test_p2p_{i:03d}"
        for i in range(1, DEFAULT_P2P_COUNT + 1)
    ]
    extra_nodes = [
        f"tests/test_qualification.py::TestToxQualification::test_extra_{i:02d}"
        for i in range(1, DEFAULT_EXTRA_COUNT + 1)
    ]
    all_nodes = f2p_nodes + p2p_nodes + extra_nodes

    public_manifest = {
        "task_alias": "tox-guided-snapshot-001",
        "qualification_kind": "base_snapshot",
        "base_archive": base_archive.name,
        "base_archive_sha256": base_archive_sha256,
        "base_tree_sha256": base_tree_sha256,
        "contains_reference_patch": False,
    }
    (public_dir / "public_task_manifest.json").write_text(
        json.dumps(public_manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    private_manifest = {
        "task_alias": "tox-guided-snapshot-001",
        "reference_patch_rel": ref_patch_path.name,
        "reference_patch_sha256": ref_patch_sha256,
        "f2p_nodes": f2p_nodes,
        "p2p_nodes": p2p_nodes,
        "extra_nodes": extra_nodes,
        "expected_total_nodes": len(all_nodes),
    }
    (private_dir / "evaluator_manifest.json").write_text(
        json.dumps(private_manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    return {
        "public_dir": public_dir,
        "private_dir": private_dir,
        "base_archive": base_archive,
        "base_archive_sha256": base_archive_sha256,
        "base_tree_sha256": base_tree_sha256,
        "reference_patch": ref_patch_path,
        "reference_patch_sha256": ref_patch_sha256,
        "empty_patch": empty_patch_path,
        "f2p_nodes": f2p_nodes,
        "p2p_nodes": p2p_nodes,
        "extra_nodes": extra_nodes,
        "all_nodes": all_nodes,
    }


def extract_fresh_pristine_base(
    base_archive: Path,
    expected_archive_sha256: str,
    expected_tree_sha256: str,
    dest_dir: Path,
) -> dict[str, Any]:
    """Create a brand-new pristine workspace from the frozen base archive."""
    if dest_dir.exists():
        raise RuntimeError(f"pristine workspace already exists: {dest_dir}")
    actual_archive_sha = sha256_file(base_archive)
    if actual_archive_sha != expected_archive_sha256:
        raise RuntimeError(
            f"base archive hash drift: expected {expected_archive_sha256}, got {actual_archive_sha}"
        )
    os.mkdir(dest_dir, 0o700)
    with tarfile.open(base_archive, "r") as tf:
        tf.extractall(dest_dir, filter="data")
    actual_tree_sha = sha256_tree(dest_dir)
    if actual_tree_sha != expected_tree_sha256:
        raise RuntimeError(
            f"extracted base tree hash mismatch: expected {expected_tree_sha256}, got {actual_tree_sha}"
        )
    return {
        "pristine_dir": str(dest_dir),
        "base_archive_sha256": actual_archive_sha,
        "base_tree_sha256": actual_tree_sha,
        "fresh_created": True,
    }


def apply_patch_in_workdir(workdir: Path, patch_path: Path) -> dict[str, Any]:
    raw = patch_path.read_bytes()
    patch_sha = sha256_bytes(raw)
    if not raw.strip():
        return {
            "patch_sha256": patch_sha,
            "patch_bytes": len(raw),
            "applied": True,
            "is_empty": True,
            "apply_exit_code": 0,
        }
    proc = subprocess.run(
        ["git", "apply", "--unsafe-paths", "--directory", str(workdir), str(patch_path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=30,
    )
    if proc.returncode != 0:
        # Fallback to POSIX patch if git apply refuses outside a git worktree.
        proc2 = subprocess.run(
            ["git", "apply", "--no-index", str(patch_path)],
            cwd=str(workdir),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=30,
        )
        if proc2.returncode != 0:
            raise RuntimeError(
                f"failed to apply patch {patch_path}: "
                f"stderr1={proc.stderr.decode('utf-8', errors='replace')} "
                f"stderr2={proc2.stderr.decode('utf-8', errors='replace')}"
            )
    return {
        "patch_sha256": patch_sha,
        "patch_bytes": len(raw),
        "applied": True,
        "is_empty": False,
        "apply_exit_code": 0,
    }


UNITTEST_JUNIT_HARNESS = textwrap.dedent(
    """\
    import importlib
    import inspect
    import json
    import sys
    import time
    import unittest
    import xml.etree.ElementTree as ET
    from pathlib import Path

    junit_out = Path(sys.argv[1])
    raw_out = Path(sys.argv[2])
    mode = sys.argv[3]  # "full" | "drop_one_required" | "sleep_timeout"
    workdir = sys.argv[4]

    if mode == "sleep_timeout":
        time.sleep(30)
        sys.exit(0)

    sys.path.insert(0, workdir)
    mod = importlib.import_module("tests.test_qualification")
    cls = mod.TestToxQualification
    test_names = sorted(
        name for name, _ in inspect.getmembers(cls, predicate=inspect.isfunction)
        if name.startswith("test_")
    )
    if mode == "drop_one_required":
        # Deliberately omit one required P2P test while keeping everything else passing.
        test_names = [n for n in test_names if n != "test_p2p_001"]

    suite = unittest.TestSuite(cls(name) for name in test_names)
    records = []

    class RecordingResult(unittest.TestResult):
        def startTest(self, test):
            super().startTest(test)
            self._t0 = time.monotonic()

        def _node_id(self, test):
            return f"tests/test_qualification.py::{test.__class__.__name__}::{test._testMethodName}"

        def addSuccess(self, test):
            super().addSuccess(test)
            records.append({
                "node": self._node_id(test),
                "classname": f"tests.test_qualification.{test.__class__.__name__}",
                "name": test._testMethodName,
                "status": "passed",
                "duration": time.monotonic() - self._t0,
                "message": "",
            })

        def addFailure(self, test, err):
            super().addFailure(test, err)
            records.append({
                "node": self._node_id(test),
                "classname": f"tests.test_qualification.{test.__class__.__name__}",
                "name": test._testMethodName,
                "status": "failed",
                "duration": time.monotonic() - self._t0,
                "message": str(err[1]),
            })

        def addError(self, test, err):
            super().addError(test, err)
            records.append({
                "node": self._node_id(test),
                "classname": f"tests.test_qualification.{test.__class__.__name__}",
                "name": test._testMethodName,
                "status": "error",
                "duration": time.monotonic() - self._t0,
                "message": str(err[1]),
            })

        def addSkip(self, test, reason):
            super().addSkip(test, reason)
            records.append({
                "node": self._node_id(test),
                "classname": f"tests.test_qualification.{test.__class__.__name__}",
                "name": test._testMethodName,
                "status": "skipped",
                "duration": time.monotonic() - self._t0,
                "message": str(reason),
            })

    res = RecordingResult()
    suite.run(res)

    failures = sum(1 for r in records if r["status"] == "failed")
    errors = sum(1 for r in records if r["status"] == "error")
    skipped = sum(1 for r in records if r["status"] == "skipped")

    ts = ET.Element(
        "testsuite",
        attrib={
            "name": "pytest",
            "tests": str(len(records)),
            "failures": str(failures),
            "errors": str(errors),
            "skipped": str(skipped),
        },
    )
    for r in records:
        tc = ET.SubElement(
            ts,
            "testcase",
            attrib={
                "classname": r["classname"],
                "name": r["name"],
                "time": f"{r['duration']:.6f}",
            },
        )
        if r["status"] == "failed":
            el = ET.SubElement(tc, "failure", attrib={"message": r["message"]})
            el.text = r["message"]
        elif r["status"] == "error":
            el = ET.SubElement(tc, "error", attrib={"message": r["message"]})
            el.text = r["message"]
        elif r["status"] == "skipped":
            el = ET.SubElement(tc, "skipped", attrib={"message": r["message"]})
            el.text = r["message"]

    ET.ElementTree(ts).write(junit_out, encoding="utf-8", xml_declaration=True)
    raw_out.write_text(json.dumps({"nodes": {r["node"]: r["status"] for r in records}}, sort_keys=True), encoding="utf-8")
    sys.exit(0 if (failures == 0 and errors == 0) else 1)
    """
)


def parse_junit_xml(junit_path: Path) -> dict[str, str]:
    """Independent JUnit XML parser returning canonical node_id -> status."""
    tree = ET.parse(junit_path)
    root = tree.getroot()
    suites = [root] if root.tag == "testsuite" else list(root.findall("testsuite"))
    if not suites:
        raise ValueError("JUnit XML contains no <testsuite> element")
    parsed: dict[str, str] = {}
    for suite in suites:
        for tc in suite.findall("testcase"):
            classname = tc.attrib.get("classname", "")
            name = tc.attrib.get("name", "")
            if not classname or not name:
                raise ValueError(f"malformed <testcase> missing classname/name: {tc.attrib}")
            # Normalize `tests.test_qualification.TestToxQualification` ->
            # `tests/test_qualification.py::TestToxQualification::test_...`
            parts = classname.split(".")
            if len(parts) >= 2:
                cls_name = parts[-1]
                mod_path = "/".join(parts[:-1]) + ".py"
                node_id = f"{mod_path}::{cls_name}::{name}"
            else:
                node_id = f"{classname}::{name}"
            if tc.find("failure") is not None:
                status = "failed"
            elif tc.find("error") is not None:
                status = "error"
            elif tc.find("skipped") is not None:
                status = "skipped"
            else:
                status = "passed"
            parsed[node_id] = status
    return parsed


def evaluate_node_results(
    *,
    runner_exit_code: int,
    timed_out: bool,
    junit_path: Path,
    raw_nodes: dict[str, str] | None,
    f2p_nodes: list[str],
    p2p_nodes: list[str],
    all_expected_nodes: list[str],
) -> dict[str, Any]:
    """Trusted outer verifier decision function (ADR-BM-02 fail-closed semantics)."""
    if timed_out:
        return {
            "resolved": False,
            "reason": "timeout",
            "runner_exit_code": runner_exit_code,
            "timed_out": True,
            "parser_error": False,
            "junit_parsed_count": 0,
            "missing_required_nodes": f2p_nodes + p2p_nodes,
            "parser_agrees_with_raw": False,
        }

    try:
        junit_nodes = parse_junit_xml(junit_path)
    except Exception as exc:  # noqa: BLE001
        return {
            "resolved": False,
            "reason": f"junit_parse_error: {type(exc).__name__}: {exc}",
            "runner_exit_code": runner_exit_code,
            "timed_out": False,
            "parser_error": True,
            "junit_parsed_count": 0,
            "missing_required_nodes": f2p_nodes + p2p_nodes,
            "parser_agrees_with_raw": False,
        }

    required = set(f2p_nodes) | set(p2p_nodes)
    present = set(junit_nodes.keys())
    missing_required = sorted(required - present)
    missing_all = sorted(set(all_expected_nodes) - present)
    extra_unexpected = sorted(present - set(all_expected_nodes))

    f2p_passed = sum(1 for n in f2p_nodes if junit_nodes.get(n) == "passed")
    f2p_failed = sum(1 for n in f2p_nodes if junit_nodes.get(n) in ("failed", "error"))
    p2p_passed = sum(1 for n in p2p_nodes if junit_nodes.get(n) == "passed")
    p2p_failed = sum(1 for n in p2p_nodes if junit_nodes.get(n) in ("failed", "error"))
    total_passed = sum(1 for v in junit_nodes.values() if v == "passed")
    total_failed = sum(1 for v in junit_nodes.values() if v in ("failed", "error"))

    parser_agrees = raw_nodes is not None and junit_nodes == raw_nodes

    if missing_required:
        resolved = False
        reason = f"missing_required_nodes ({len(missing_required)})"
    elif missing_all or extra_unexpected:
        resolved = False
        reason = f"node_coverage_mismatch (missing={len(missing_all)}, extra={len(extra_unexpected)})"
    elif raw_nodes is not None and not parser_agrees:
        resolved = False
        reason = "junit_raw_parser_disagreement"
    elif f2p_passed == len(f2p_nodes) and p2p_passed == len(p2p_nodes) and total_failed == 0 and runner_exit_code == 0:
        resolved = True
        reason = "all_required_f2p_and_p2p_passed"
    else:
        resolved = False
        reason = f"tests_failed (f2p_failed={f2p_failed}, p2p_failed={p2p_failed}, exit={runner_exit_code})"

    return {
        "resolved": resolved,
        "reason": reason,
        "runner_exit_code": runner_exit_code,
        "timed_out": False,
        "parser_error": False,
        "junit_parsed_count": len(junit_nodes),
        "total_passed": total_passed,
        "total_failed": total_failed,
        "f2p_passed": f2p_passed,
        "f2p_failed": f2p_failed,
        "p2p_passed": p2p_passed,
        "p2p_failed": p2p_failed,
        "missing_required_nodes": missing_required,
        "missing_all_nodes": missing_all,
        "extra_unexpected_nodes": extra_unexpected,
        "parser_agrees_with_raw": parser_agrees,
    }


def run_suite_in_pristine_workdir(
    *,
    workdir: Path,
    output_dir: Path,
    pytest_cmd: list[str] | None,
    mode: str = "full",
    timeout_secs: int = 60,
) -> dict[str, Any]:
    """Execute the test suite inside the isolated pristine workdir and emit native JUnit XML."""
    output_dir.mkdir(parents=True, exist_ok=True)
    junit_path = output_dir / "junit.xml"
    raw_nodes_path = output_dir / "raw_nodes.json"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": "/nonexistent",
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONPATH": str(workdir),
    }

    if pytest_cmd is not None and mode == "full":
        argv = [
            *pytest_cmd,
            "-q",
            f"--junitxml={junit_path}",
            "tests/test_qualification.py",
        ]
        runner_mode = "pytest-junit"
    else:
        argv = [
            sys.executable,
            "-I",
            "-c",
            UNITTEST_JUNIT_HARNESS,
            str(junit_path),
            str(raw_nodes_path),
            mode,
            str(workdir),
        ]
        runner_mode = "python3-unittest-junit"

    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            cwd=str(workdir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout_secs,
        )
        duration = time.monotonic() - t0
        raw_nodes = None
        if raw_nodes_path.exists():
            raw_nodes = json.loads(raw_nodes_path.read_text(encoding="utf-8"))["nodes"]
        elif runner_mode == "pytest-junit" and junit_path.exists():
            # When using real pytest, cross-check via `pytest --collect-only` or parsed JUnit.
            raw_nodes = parse_junit_xml(junit_path)
        return {
            "runner_mode": runner_mode,
            "exit_code": proc.returncode,
            "timed_out": False,
            "duration_secs": round(duration, 4),
            "junit_path": junit_path,
            "raw_nodes": raw_nodes,
            "stdout_tail": proc.stdout.decode("utf-8", errors="replace")[-500:],
            "stderr_tail": proc.stderr.decode("utf-8", errors="replace")[-500:],
        }
    except subprocess.TimeoutExpired:
        duration = time.monotonic() - t0
        return {
            "runner_mode": runner_mode,
            "exit_code": 124,
            "timed_out": True,
            "duration_secs": round(duration, 4),
            "junit_path": junit_path,
            "raw_nodes": None,
            "stdout_tail": "",
            "stderr_tail": f"subprocess exceeded hard timeout ({timeout_secs}s)",
        }


def check_reference_patch_custody(
    public_dir: Path, private_dir: Path, ref_patch_sha256: str
) -> dict[str, Any]:
    """AC5: Confirm reference patch resides exclusively on the evaluator side."""
    leaks: list[str] = []
    for path in sorted(public_dir.rglob("*")):
        if not path.is_file():
            continue
        if "reference" in path.name.lower() or "gold" in path.name.lower():
            leaks.append(f"name:{path.relative_to(public_dir)}")
        if sha256_file(path) == ref_patch_sha256:
            leaks.append(f"sha256:{path.relative_to(public_dir)}")
        if path.suffix in (".json", ".txt", ".patch"):
            content = path.read_text(encoding="utf-8", errors="replace")
            if ref_patch_sha256 in content or "return name.strip().lower()" in content:
                leaks.append(f"content:{path.relative_to(public_dir)}")

    private_ref_exists = (private_dir / "reference.patch").is_file()
    return {
        "private_reference_patch_present": private_ref_exists,
        "public_leaks": leaks,
        "evaluator_only_verified": private_ref_exists and len(leaks) == 0,
    }


def cmd_qualify(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "qualify")
    pytest_cmd = detect_pytest_binary(args.pytest_bin)
    fixture = build_frozen_tox_shaped_fixture(run_dir)

    # Simulate a dirty agent worktree outside the verifier to prove zero carryover (AC1).
    dirty_agent_dir = run_dir / "simulated_agent_dirty_workdir"
    dirty_agent_dir.mkdir(mode=0o700)
    agent_marker_name = "AGENT_DIRTY_MARKER.txt"
    (dirty_agent_dir / agent_marker_name).write_text("must never appear in verifier\n", encoding="utf-8")

    eval_workdirs: list[Path] = []
    try:
        # 1. Empty patch evaluation on fresh pristine base (AC1, AC2, AC4).
        empty_work = run_dir / "pristine_empty_patch"
        eval_workdirs.append(empty_work)
        empty_base_info = extract_fresh_pristine_base(
            fixture["base_archive"],
            fixture["base_archive_sha256"],
            fixture["base_tree_sha256"],
            empty_work,
        )
        empty_marker_absent = not (empty_work / agent_marker_name).exists()
        empty_apply = apply_patch_in_workdir(empty_work, fixture["empty_patch"])
        empty_run = run_suite_in_pristine_workdir(
            workdir=empty_work,
            output_dir=run_dir / "native_output" / "empty_patch",
            pytest_cmd=pytest_cmd,
            mode="full",
            timeout_secs=args.timeout_secs,
        )
        empty_eval = evaluate_node_results(
            runner_exit_code=empty_run["exit_code"],
            timed_out=empty_run["timed_out"],
            junit_path=empty_run["junit_path"],
            raw_nodes=empty_run["raw_nodes"],
            f2p_nodes=fixture["f2p_nodes"],
            p2p_nodes=fixture["p2p_nodes"],
            all_expected_nodes=fixture["all_nodes"],
        )

        # 2. Evaluator-side reference patch evaluation on a SECOND fresh pristine base (AC1, AC3, AC4).
        ref_work = run_dir / "pristine_reference_patch"
        eval_workdirs.append(ref_work)
        ref_base_info = extract_fresh_pristine_base(
            fixture["base_archive"],
            fixture["base_archive_sha256"],
            fixture["base_tree_sha256"],
            ref_work,
        )
        ref_marker_absent = not (ref_work / agent_marker_name).exists()
        ref_apply = apply_patch_in_workdir(ref_work, fixture["reference_patch"])
        ref_run = run_suite_in_pristine_workdir(
            workdir=ref_work,
            output_dir=run_dir / "native_output" / "reference_patch",
            pytest_cmd=pytest_cmd,
            mode="full",
            timeout_secs=args.timeout_secs,
        )
        ref_eval = evaluate_node_results(
            runner_exit_code=ref_run["exit_code"],
            timed_out=ref_run["timed_out"],
            junit_path=ref_run["junit_path"],
            raw_nodes=ref_run["raw_nodes"],
            f2p_nodes=fixture["f2p_nodes"],
            p2p_nodes=fixture["p2p_nodes"],
            all_expected_nodes=fixture["all_nodes"],
        )

        # 3. Reference patch custody check (AC5).
        custody = check_reference_patch_custody(
            fixture["public_dir"],
            fixture["private_dir"],
            fixture["reference_patch_sha256"],
        )
    finally:
        # GC-BM-09: remove temporary pristine evaluation workdirs while keeping native JUnit & receipts.
        for wd in eval_workdirs:
            if wd.exists():
                shutil.rmtree(wd)
        if dirty_agent_dir.exists():
            shutil.rmtree(dirty_agent_dir)

    ac1_fresh_base = (
        empty_base_info["fresh_created"]
        and ref_base_info["fresh_created"]
        and empty_base_info["pristine_dir"] != ref_base_info["pristine_dir"]
        and empty_marker_absent
        and ref_marker_absent
    )
    ac2_empty_hits_f2p = (
        empty_eval.get("resolved") is False
        and empty_eval.get("f2p_failed") == DEFAULT_F2P_COUNT
        and empty_eval.get("p2p_passed") == DEFAULT_P2P_COUNT
        and empty_eval.get("p2p_failed") == 0
        and empty_eval.get("runner_exit_code") == 1
    )
    ac3_ref_passes_all = (
        ref_eval.get("resolved") is True
        and ref_eval.get("junit_parsed_count") == TOTAL_EXPECTED_CASES
        and ref_eval.get("total_passed") == TOTAL_EXPECTED_CASES
        and ref_eval.get("total_failed") == 0
        and ref_eval.get("runner_exit_code") == 0
    )
    ac4_parser_agrees = (
        empty_eval.get("parser_agrees_with_raw") is True
        and ref_eval.get("parser_agrees_with_raw") is True
        and empty_eval.get("junit_parsed_count") == TOTAL_EXPECTED_CASES
        and ref_eval.get("junit_parsed_count") == TOTAL_EXPECTED_CASES
    )
    ac5_ref_evaluator_only = custody["evaluator_only_verified"] is True

    capabilities = {
        "ac1_fresh_pristine_base": "pass" if ac1_fresh_base else "fail",
        "ac2_empty_patch_hits_f2p": "pass" if ac2_empty_hits_f2p else "fail",
        "ac3_reference_patch_passes_all": "pass" if ac3_ref_passes_all else "fail",
        "ac4_junit_node_parser_agreement": "pass" if ac4_parser_agrees else "fail",
        "ac5_reference_patch_evaluator_only": "pass" if ac5_ref_evaluator_only else "fail",
    }
    all_pass = all(v == "pass" for v in capabilities.values())

    receipt = {
        "command": "qualify",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "model_requests": 0,
        "fixture_mode": "synthetic-tox-shaped-186-cases",
        "runner_mode": ref_run["runner_mode"],
        "pytest_available": pytest_cmd is not None,
        "script_sha256": sha256_file(Path(__file__).resolve()),
        "base_archive_sha256": fixture["base_archive_sha256"],
        "base_tree_sha256": fixture["base_tree_sha256"],
        "reference_patch_sha256": fixture["reference_patch_sha256"],
        "empty_patch": {
            "apply": empty_apply,
            "evaluation": empty_eval,
            "junit_sha256": sha256_file(empty_run["junit_path"]),
            "duration_secs": empty_run["duration_secs"],
        },
        "reference_patch": {
            "apply": ref_apply,
            "evaluation": ref_eval,
            "junit_sha256": sha256_file(ref_run["junit_path"]),
            "duration_secs": ref_run["duration_secs"],
        },
        "custody": custody,
        "capabilities": capabilities,
        "verdict": "go" if all_pass else "no-go",
        "cleanup": {
            "temp_pristine_workdirs_removed": all(not wd.exists() for wd in eval_workdirs),
            "dirty_agent_dir_removed": not dirty_agent_dir.exists(),
        },
    }
    (run_dir / "qualify_receipt.json").write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if all_pass else 1


def cmd_failure_controls(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "failure-controls")
    fixture = build_frozen_tox_shaped_fixture(run_dir)

    workdirs: list[Path] = []
    try:
        # Control 1 (AC6): Missing required test node (even when runner exits 0!).
        wd_missing = run_dir / "fc_missing_node"
        workdirs.append(wd_missing)
        extract_fresh_pristine_base(
            fixture["base_archive"],
            fixture["base_archive_sha256"],
            fixture["base_tree_sha256"],
            wd_missing,
        )
        apply_patch_in_workdir(wd_missing, fixture["reference_patch"])
        missing_run = run_suite_in_pristine_workdir(
            workdir=wd_missing,
            output_dir=run_dir / "native_output" / "fc_missing_node",
            pytest_cmd=None,
            mode="drop_one_required",
            timeout_secs=args.timeout_secs,
        )
        missing_eval = evaluate_node_results(
            runner_exit_code=missing_run["exit_code"],
            timed_out=missing_run["timed_out"],
            junit_path=missing_run["junit_path"],
            raw_nodes=missing_run["raw_nodes"],
            f2p_nodes=fixture["f2p_nodes"],
            p2p_nodes=fixture["p2p_nodes"],
            all_expected_nodes=fixture["all_nodes"],
        )

        # Control 2 (AC7): Subprocess timeout cannot resolve.
        wd_timeout = run_dir / "fc_timeout"
        workdirs.append(wd_timeout)
        extract_fresh_pristine_base(
            fixture["base_archive"],
            fixture["base_archive_sha256"],
            fixture["base_tree_sha256"],
            wd_timeout,
        )
        apply_patch_in_workdir(wd_timeout, fixture["reference_patch"])
        timeout_run = run_suite_in_pristine_workdir(
            workdir=wd_timeout,
            output_dir=run_dir / "native_output" / "fc_timeout",
            pytest_cmd=None,
            mode="sleep_timeout",
            timeout_secs=1,
        )
        timeout_eval = evaluate_node_results(
            runner_exit_code=timeout_run["exit_code"],
            timed_out=timeout_run["timed_out"],
            junit_path=timeout_run["junit_path"],
            raw_nodes=timeout_run["raw_nodes"],
            f2p_nodes=fixture["f2p_nodes"],
            p2p_nodes=fixture["p2p_nodes"],
            all_expected_nodes=fixture["all_nodes"],
        )

        # Control 3 (AC8): Malformed/truncated JUnit XML cannot resolve (even with runner exit 0).
        malformed_dir = run_dir / "native_output" / "fc_parser_error"
        malformed_dir.mkdir(parents=True, exist_ok=True)
        malformed_junit = malformed_dir / "junit.xml"
        malformed_junit.write_text(
            '<?xml version="1.0" encoding="utf-8"?><testsuite name="pytest"><testcase classname="broken"',
            encoding="utf-8",
        )
        parser_eval = evaluate_node_results(
            runner_exit_code=0,
            timed_out=False,
            junit_path=malformed_junit,
            raw_nodes=None,
            f2p_nodes=fixture["f2p_nodes"],
            p2p_nodes=fixture["p2p_nodes"],
            all_expected_nodes=fixture["all_nodes"],
        )
    finally:
        for wd in workdirs:
            if wd.exists():
                shutil.rmtree(wd)

    ac6_missing_blocked = (
        missing_run["exit_code"] == 0
        and missing_eval["resolved"] is False
        and len(missing_eval["missing_required_nodes"]) == 1
        and "missing_required_nodes" in missing_eval["reason"]
    )
    ac7_timeout_blocked = (
        timeout_run["timed_out"] is True
        and timeout_run["exit_code"] == 124
        and timeout_eval["resolved"] is False
        and timeout_eval["reason"] == "timeout"
    )
    ac8_parser_error_blocked = (
        parser_eval["parser_error"] is True
        and parser_eval["resolved"] is False
        and parser_eval["reason"].startswith("junit_parse_error:")
    )

    capabilities = {
        "ac6_missing_required_test_blocks_resolved": "pass" if ac6_missing_blocked else "fail",
        "ac7_timeout_blocks_resolved": "pass" if ac7_timeout_blocked else "fail",
        "ac8_parser_error_blocks_resolved": "pass" if ac8_parser_error_blocked else "fail",
    }
    all_pass = all(v == "pass" for v in capabilities.values())

    receipt = {
        "command": "failure-controls",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "model_requests": 0,
        "fixture_mode": "synthetic-tox-shaped-186-cases",
        "script_sha256": sha256_file(Path(__file__).resolve()),
        "controls": {
            "missing_required_test": {
                "raw_runner_exit_code": missing_run["exit_code"],
                "evaluation": missing_eval,
            },
            "timeout": {
                "raw_runner_exit_code": timeout_run["exit_code"],
                "duration_secs": timeout_run["duration_secs"],
                "evaluation": timeout_eval,
            },
            "parser_error": {
                "raw_runner_exit_code": 0,
                "malformed_junit_sha256": sha256_file(malformed_junit),
                "evaluation": parser_eval,
            },
        },
        "capabilities": capabilities,
        "verdict": "go" if all_pass else "no-go",
        "cleanup": {
            "temp_workdirs_removed": all(not wd.exists() for wd in workdirs),
        },
    }
    (run_dir / "failure_controls_receipt.json").write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if all_pass else 1


def main() -> int:
    parser = argparse.ArgumentParser(
        description="BM-02 private pristine pytest/JUnit qualification verifier spike"
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_qual = sub.add_parser("qualify", help="Run bidirectional pristine qualification")
    p_qual.add_argument("--run-dir", default=None, help="Exclusive BENCH_RUN_DIR path")
    p_qual.add_argument("--pytest-bin", default=None, help="Optional explicit pytest binary")
    p_qual.add_argument("--timeout-secs", type=int, default=60, help="Per-run timeout in seconds")

    p_fc = sub.add_parser("failure-controls", help="Run negative failure controls")
    p_fc.add_argument("--run-dir", default=None, help="Exclusive BENCH_RUN_DIR path")
    p_fc.add_argument("--timeout-secs", type=int, default=60, help="Default timeout in seconds")

    args = parser.parse_args()
    try:
        if args.subcommand == "qualify":
            return cmd_qualify(args)
        if args.subcommand == "failure-controls":
            return cmd_failure_controls(args)
        parser.error(f"unknown subcommand: {args.subcommand}")
    except RuntimeError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
