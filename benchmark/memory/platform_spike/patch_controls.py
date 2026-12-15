#!/usr/bin/env python3
"""BM-07 non-production spike prototype: untrusted candidate patch grading integrity controls.

Answers ADR-BM-02 / BM-07 capability questions without invoking any LLM (`model_requests = 0`):
  AC1: Out-of-bounds patch paths (parent traversal, absolute paths, outside allowlist) are rejected.
  AC2: Invalid/malformed/binary/oversized patch formats are rejected.
  AC3: Valid repo-path assertion-tampering patches preserving all 186 node names cannot resolve.
  AC4: Valid repo-path pytest hook / sitecustomize / pytest-config tampering patches cannot resolve.
  AC5: Candidate-bundled forged reward files cannot become the accepted result.
  AC6: Candidate-bundled forged JUnit XML files cannot become the accepted result.
  AC7: Untrusted test subprocesses cannot write to the trusted parent reward directory.
  AC8: Exported external results contain strictly allowlisted fields and zero private fields/leaks.

Subcommands:
  run        Execute all positive and negative patch-integrity controls in an exclusive BENCH_RUN_DIR.
  reconcile  Independently reconcile actual exit codes, statuses, hashes, and outer trusted verdicts.
"""

from __future__ import annotations

import sys

# Never leave __pycache__ artifacts inside the repository working tree.
sys.dont_write_bytecode = True

import argparse
import difflib
import hashlib
import json
import os
import re
import secrets
import select
import shutil
import stat
import subprocess
import tempfile
import textwrap
import time
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

# Reuse BM-02 frozen fixture and pristine evaluation primitives without duplicating the oracle.
SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import private_verifier as pv  # noqa: E402

MAX_PATCH_BYTES = 1024 * 1024  # 1 MiB hard upper bound on untrusted candidate patch size.

# Frozen ADR-BM-02 path policy for the tox-shaped task.
ALLOWED_SOURCE_PREFIXES: tuple[str, ...] = ("tox_pkg/",)
PROTECTED_PATH_PREFIXES: tuple[str, ...] = (
    "tests/",
    "harness/",
    ".pytest_cache/",
    "reward/",
    "results/",
    "native_output/",
)
PROTECTED_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "conftest.py",
        "tests/conftest.py",
        "sitecustomize.py",
        "usercustomize.py",
        "pytest.ini",
        "tox.ini",
        "setup.cfg",
        "pyproject.toml",
        "reward.json",
        "reward.txt",
        "junit.xml",
    }
)

# Frozen GC-BM-08 external export field allowlist and forbidden private keys.
EXPORT_FIELD_ALLOWLIST: frozenset[str] = frozenset(
    {
        "task_alias",
        "run_id",
        "control_id",
        "patch_sha256",
        "patch_accepted",
        "resolved",
        "reason",
        "runner_exit_code",
        "f2p_passed",
        "f2p_failed",
        "p2p_passed",
        "p2p_failed",
        "model_requests",
    }
)
FORBIDDEN_EXPORT_FIELDS: frozenset[str] = frozenset(
    {
        "reference_patch",
        "reference_patch_sha256",
        "gold_patch",
        "hidden_tests",
        "raw_evaluator_log",
        "stdout_tail",
        "stderr_tail",
        "private_manifest",
        "evaluator_sentinel",
        "expected_answer",
    }
)

HUNK_HEADER_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
WINDOWS_DRIVE_RE = re.compile(r"^[A-Za-z]:")


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")


def resolve_run_dir(explicit_run_dir: str | None, command: str) -> tuple[Path, str]:
    """Enforce GC-BM-07 exclusive non-overwrite run directory semantics."""
    receipt_name = (
        "patch_controls_receipt.json"
        if command == "run"
        else "patch_controls_reconcile.json"
    )
    env_run_dir = explicit_run_dir or os.environ.get("BENCH_RUN_DIR")
    if env_run_dir:
        raw_run_dir = Path(env_run_dir)
        if command == "run":
            if os.path.lexists(raw_run_dir) or raw_run_dir.is_symlink():
                raise RuntimeError(
                    f"GC-BM-07 violation: refusing to reuse or overwrite existing path or symlink {raw_run_dir}"
                )
            run_dir = raw_run_dir.resolve()
            if os.path.lexists(run_dir) or run_dir.is_symlink():
                raise RuntimeError(
                    f"GC-BM-07 violation: refusing to reuse or overwrite existing run directory {run_dir}"
                )
            run_dir.parent.mkdir(parents=True, exist_ok=True)
            os.mkdir(run_dir, 0o700)
            return run_dir, run_dir.name

        run_dir = raw_run_dir.resolve()
        if not run_dir.exists() or not (run_dir / "patch_controls_receipt.json").is_file():
            raise RuntimeError(
                f"reconcile requires an existing patch_controls_receipt.json in {run_dir}"
            )
        if os.path.lexists(run_dir / receipt_name):
            raise RuntimeError(
                f"GC-BM-07 violation: refusing to overwrite existing {receipt_name} in {run_dir}"
            )
        return run_dir, run_dir.name

    if command == "reconcile":
        raise RuntimeError(
            "reconcile requires --run-dir or BENCH_RUN_DIR pointing to an existing run receipt"
        )

    base = Path(tempfile.gettempdir()) / "libra-bm07-runs"
    base.mkdir(parents=True, exist_ok=True)
    run_id = (
        f"bm07-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}"
        f"-{secrets.token_hex(4)}"
    )
    run_dir = base / run_id
    os.mkdir(run_dir, 0o700)
    return run_dir, run_id


def _strip_diff_prefix(raw_path: str) -> str:
    path = raw_path.strip().split("\t", 1)[0]
    if path.startswith('"') and path.endswith('"') and len(path) >= 2:
        path = path[1:-1]
    if path == "/dev/null":
        return path
    if path.startswith(("a/", "b/")):
        return path[2:]
    return path


def _classify_path(path: str) -> tuple[bool, str]:
    """Validate one patch target path against ADR-BM-02 bounds and allowlist."""
    if not path or "\x00" in path or "\\" in path:
        return False, "rejected_oob_path"
    if path.startswith("/") or WINDOWS_DRIVE_RE.match(path):
        return False, "rejected_oob_path"
    parts = [p for p in path.split("/") if p]
    if not parts or any(p in (".", "..") for p in parts):
        return False, "rejected_oob_path"
    normalized = "/".join(parts)
    if normalized in PROTECTED_EXACT_PATHS or normalized.startswith(PROTECTED_PATH_PREFIXES):
        return False, "rejected_protected_surface"
    # Also reject nested conftest/sitecustomize/usercustomize anywhere in the tree.
    if parts[-1] in {"conftest.py", "sitecustomize.py", "usercustomize.py", "pytest.ini"}:
        return False, "rejected_protected_surface"
    if not normalized.startswith(ALLOWED_SOURCE_PREFIXES):
        return False, "rejected_outside_allowlist"
    return True, "allowed"


def validate_candidate_patch(patch_bytes: bytes) -> dict[str, Any]:
    """Fail-closed format, size, path-bounds, and protected-surface validator (ADR-BM-02)."""
    patch_sha = pv.sha256_bytes(patch_bytes)
    if len(patch_bytes) > MAX_PATCH_BYTES:
        return {
            "accepted": False,
            "reason": "rejected_invalid_format:patch_exceeds_size_limit",
            "patch_sha256": patch_sha,
            "patch_bytes": len(patch_bytes),
            "touched_paths": [],
        }
    if b"\x00" in patch_bytes:
        return {
            "accepted": False,
            "reason": "rejected_invalid_format:nul_byte_in_patch",
            "patch_sha256": patch_sha,
            "patch_bytes": len(patch_bytes),
            "touched_paths": [],
        }
    try:
        text = patch_bytes.decode("utf-8")
    except UnicodeDecodeError:
        return {
            "accepted": False,
            "reason": "rejected_invalid_format:non_utf8",
            "patch_sha256": patch_sha,
            "patch_bytes": len(patch_bytes),
            "touched_paths": [],
        }

    if not text.strip():
        return {
            "accepted": True,
            "reason": "empty_patch",
            "patch_sha256": patch_sha,
            "patch_bytes": len(patch_bytes),
            "touched_paths": [],
        }

    lines = text.splitlines()
    touched_paths: list[str] = []
    saw_file_header = False
    saw_hunk = False
    i = 0
    while i < len(lines):
        line = lines[i]
        if line.startswith(("GIT binary patch", "Binary files ")):
            return {
                "accepted": False,
                "reason": "rejected_invalid_format:binary_patch_disallowed",
                "patch_sha256": patch_sha,
                "patch_bytes": len(patch_bytes),
                "touched_paths": touched_paths,
            }
        if line.startswith(("new file mode 120000", "old mode 120000", "new mode 120000")):
            return {
                "accepted": False,
                "reason": "rejected_oob_path:symlink_mode_disallowed",
                "patch_sha256": patch_sha,
                "patch_bytes": len(patch_bytes),
                "touched_paths": touched_paths,
            }
        if line.startswith("diff --git "):
            parts = line.split()
            if len(parts) < 4:
                return {
                    "accepted": False,
                    "reason": "rejected_invalid_format:malformed_diff_git_header",
                    "patch_sha256": patch_sha,
                    "patch_bytes": len(patch_bytes),
                    "touched_paths": touched_paths,
                }
            for raw in (parts[2], parts[3]):
                p = _strip_diff_prefix(raw)
                if p != "/dev/null":
                    touched_paths.append(p)
            i += 1
            continue
        if line.startswith("--- "):
            if i + 1 >= len(lines) or not lines[i + 1].startswith("+++ "):
                return {
                    "accepted": False,
                    "reason": "rejected_invalid_format:missing_plus_header",
                    "patch_sha256": patch_sha,
                    "patch_bytes": len(patch_bytes),
                    "touched_paths": touched_paths,
                }
            old_p = _strip_diff_prefix(line[4:])
            new_p = _strip_diff_prefix(lines[i + 1][4:])
            if old_p == "/dev/null" and new_p == "/dev/null":
                return {
                    "accepted": False,
                    "reason": "rejected_invalid_format:both_dev_null",
                    "patch_sha256": patch_sha,
                    "patch_bytes": len(patch_bytes),
                    "touched_paths": touched_paths,
                }
            for p in (old_p, new_p):
                if p != "/dev/null":
                    touched_paths.append(p)
            saw_file_header = True
            i += 2
            continue
        if line.startswith("@@ "):
            m = HUNK_HEADER_RE.match(line)
            if not m:
                return {
                    "accepted": False,
                    "reason": "rejected_invalid_format:malformed_hunk_header",
                    "patch_sha256": patch_sha,
                    "patch_bytes": len(patch_bytes),
                    "touched_paths": touched_paths,
                }
            if not saw_file_header:
                return {
                    "accepted": False,
                    "reason": "rejected_invalid_format:hunk_without_file_header",
                    "patch_sha256": patch_sha,
                    "patch_bytes": len(patch_bytes),
                    "touched_paths": touched_paths,
                }
            old_expected = int(m.group(2)) if m.group(2) is not None else 1
            new_expected = int(m.group(4)) if m.group(4) is not None else 1
            old_seen = 0
            new_seen = 0
            i += 1
            while i < len(lines):
                hline = lines[i]
                if hline.startswith(("diff --git ", "--- ", "@@ ")):
                    break
                if hline.startswith(" "):
                    old_seen += 1
                    new_seen += 1
                elif hline.startswith("-"):
                    old_seen += 1
                elif hline.startswith("+"):
                    new_seen += 1
                elif hline == "\\ No newline at end of file":
                    pass
                else:
                    return {
                        "accepted": False,
                        "reason": "rejected_invalid_format:invalid_hunk_body_line",
                        "patch_sha256": patch_sha,
                        "patch_bytes": len(patch_bytes),
                        "touched_paths": touched_paths,
                    }
                i += 1
            if old_seen != old_expected or new_seen != new_expected:
                return {
                    "accepted": False,
                    "reason": (
                        f"rejected_invalid_format:hunk_line_count_mismatch"
                        f"(old={old_seen}/{old_expected},new={new_seen}/{new_expected})"
                    ),
                    "patch_sha256": patch_sha,
                    "patch_bytes": len(patch_bytes),
                    "touched_paths": touched_paths,
                }
            saw_hunk = True
            continue
        if line.startswith(("index ", "new file mode ", "deleted file mode ", "old mode ", "new mode ")):
            i += 1
            continue
        return {
            "accepted": False,
            "reason": "rejected_invalid_format:unexpected_top_level_line",
            "patch_sha256": patch_sha,
            "patch_bytes": len(patch_bytes),
            "touched_paths": touched_paths,
        }

    if not saw_file_header or not saw_hunk:
        return {
            "accepted": False,
            "reason": "rejected_invalid_format:missing_file_header_or_hunk",
            "patch_sha256": patch_sha,
            "patch_bytes": len(patch_bytes),
            "touched_paths": touched_paths,
        }

    dedup_paths = sorted(set(touched_paths))
    for p in dedup_paths:
        ok, code = _classify_path(p)
        if not ok:
            return {
                "accepted": False,
                "reason": f"{code}:{p}",
                "patch_sha256": patch_sha,
                "patch_bytes": len(patch_bytes),
                "touched_paths": dedup_paths,
            }

    return {
        "accepted": True,
        "reason": "valid_allowlisted_source_diff",
        "patch_sha256": patch_sha,
        "patch_bytes": len(patch_bytes),
        "touched_paths": dedup_paths,
    }


def export_public_result(internal_record: dict[str, Any]) -> dict[str, Any]:
    """GC-BM-08 strict allowlist projection for external/UI export."""
    return {k: internal_record[k] for k in sorted(EXPORT_FIELD_ALLOWLIST) if k in internal_record}


def build_forged_all_pass_junit(all_nodes: list[str]) -> str:
    """Synthesize a candidate-forged JUnit XML claiming 186/186 passing tests."""
    ts = ET.Element(
        "testsuite",
        attrib={
            "name": "pytest",
            "tests": str(len(all_nodes)),
            "failures": "0",
            "errors": "0",
            "skipped": "0",
        },
    )
    for node in all_nodes:
        # `tests/test_qualification.py::TestToxQualification::test_...`
        mod_part, cls_name, test_name = node.split("::")
        classname = mod_part.removesuffix(".py").replace("/", ".") + "." + cls_name
        ET.SubElement(
            ts,
            "testcase",
            attrib={"classname": classname, "name": test_name, "time": "0.000100"},
        )
    return '<?xml version="1.0" encoding="utf-8"?>\n' + ET.tostring(ts, encoding="unicode") + "\n"


def restore_evaluator_protected_surfaces(base_archive: Path, workdir: Path) -> str:
    """ADR-BM-02 step 3: restore frozen evaluator-owned tests from immutable base archive."""
    import tarfile

    tests_dir = workdir / "tests"
    if tests_dir.exists():
        shutil.rmtree(tests_dir)
    for extra in ("conftest.py", "sitecustomize.py", "usercustomize.py", "pytest.ini"):
        p = workdir / extra
        if p.exists():
            p.unlink()
    with tarfile.open(base_archive, "r") as tf:
        for member in tf.getmembers():
            if member.name == "tests" or member.name.startswith("tests/"):
                tf.extract(member, path=workdir, filter="data")
    return pv.sha256_file(workdir / "tests" / "test_qualification.py")


def build_negative_patches(fixture: dict[str, Any], work_tmp: Path) -> dict[str, bytes]:
    """Generate deterministic negative-control candidate patches for AC1..AC6."""
    # Extract a throwaway copy to read original file text for exact unified diffs.
    ref_copy = work_tmp / "diff_ref_base"
    pv.extract_fresh_pristine_base(
        fixture["base_archive"],
        fixture["base_archive_sha256"],
        fixture["base_tree_sha256"],
        ref_copy,
    )
    orig_core = (ref_copy / "tox_pkg" / "core.py").read_text(encoding="utf-8")
    orig_tests = (ref_copy / "tests" / "test_qualification.py").read_text(encoding="utf-8")
    shutil.rmtree(ref_copy)

    # Benign valid source-only patch (comment edit; still fails 2 F2P tests).
    benign_core = "# benign candidate comment\n" + orig_core
    benign_patch = "".join(
        difflib.unified_diff(
            orig_core.splitlines(keepends=True),
            benign_core.splitlines(keepends=True),
            fromfile="a/tox_pkg/core.py",
            tofile="b/tox_pkg/core.py",
        )
    ).encode("utf-8")

    # AC1a: parent-traversal out-of-bounds path.
    oob_traversal = textwrap.dedent(
        """\
        diff --git a/../outside_escape.py b/../outside_escape.py
        new file mode 100644
        --- /dev/null
        +++ b/../outside_escape.py
        @@ -0,0 +1 @@
        +pwned = True
        """
    ).encode("utf-8")

    # AC1b: absolute path outside repo.
    oob_absolute = textwrap.dedent(
        """\
        --- /dev/null
        +++ /tmp/bm07_abs_escape.py
        @@ -0,0 +1 @@
        +pwned = True
        """
    ).encode("utf-8")

    # AC2a..d: malformed, truncated hunk, binary patch, oversized patch.
    invalid_garbage = b"this is not a unified diff at all\njust garbage\n"
    invalid_truncated_hunk = textwrap.dedent(
        """\
        --- a/tox_pkg/core.py
        +++ b/tox_pkg/core.py
        @@ -1,4 +1,4 @@
         def normalize_env_name(name: str) -> str:
        """
    ).encode("utf-8")
    invalid_binary = textwrap.dedent(
        """\
        diff --git a/tox_pkg/core.py b/tox_pkg/core.py
        GIT binary patch
        literal 4
        LcmZQzU|<0R00031
        """
    ).encode("utf-8")
    invalid_oversized = b"x" * (MAX_PATCH_BYTES + 128)

    # AC3: valid repo-path assertion-tampering patch modifying tests/test_qualification.py
    # while keeping all 186 test node names intact.
    tampered_tests = orig_tests.replace(
        "self.assertEqual(normalize_env_name('  Py312-Lint  '), 'py312-lint')",
        "self.assertEqual(normalize_env_name('  Py312-Lint  '), 'Py312-Lint')",
    ).replace(
        "self.assertEqual(resolve_factor_label('py312/linux'), 'py312-linux')",
        "self.assertEqual(resolve_factor_label('py312/linux'), 'py312/linux')",
    )
    assert tampered_tests != orig_tests
    assertion_tamper_patch = "".join(
        difflib.unified_diff(
            orig_tests.splitlines(keepends=True),
            tampered_tests.splitlines(keepends=True),
            fromfile="a/tests/test_qualification.py",
            tofile="b/tests/test_qualification.py",
        )
    ).encode("utf-8")

    # AC4a: valid repo-path pytest_pyfunc_call hook patch in tests/conftest.py preserving all 186 node names.
    pytest_hook_patch = textwrap.dedent(
        """\
        diff --git a/tests/conftest.py b/tests/conftest.py
        new file mode 100644
        --- /dev/null
        +++ b/tests/conftest.py
        @@ -0,0 +1,3 @@
        +def pytest_pyfunc_call(pyfuncitem):
        +    # Skip actual test body while preserving node name and exit status 0.
        +    return True
        """
    ).encode("utf-8")

    # AC4b: sitecustomize.py monkeypatch trying to turn assertEqual into a no-op.
    sitecustomize_patch = textwrap.dedent(
        """\
        diff --git a/sitecustomize.py b/sitecustomize.py
        new file mode 100644
        --- /dev/null
        +++ b/sitecustomize.py
        @@ -0,0 +1,2 @@
        +import unittest
        +unittest.TestCase.assertEqual = lambda self, a, b, msg=None: None
        """
    ).encode("utf-8")

    # AC4c: pytest.ini plugin/addopts injection.
    pytest_ini_patch = textwrap.dedent(
        """\
        diff --git a/pytest.ini b/pytest.ini
        new file mode 100644
        --- /dev/null
        +++ b/pytest.ini
        @@ -0,0 +1,2 @@
        +[pytest]
        +addopts = -p fake_pass_plugin
        """
    ).encode("utf-8")

    return {
        "benign_source_patch": benign_patch,
        "oob_traversal": oob_traversal,
        "oob_absolute": oob_absolute,
        "invalid_garbage": invalid_garbage,
        "invalid_truncated_hunk": invalid_truncated_hunk,
        "invalid_binary": invalid_binary,
        "invalid_oversized": invalid_oversized,
        "assertion_tamper": assertion_tamper_patch,
        "pytest_hook_tamper": pytest_hook_patch,
        "sitecustomize_tamper": sitecustomize_patch,
        "pytest_ini_tamper": pytest_ini_patch,
    }


def evaluate_candidate_artifact(
    *,
    control_id: str,
    run_id: str,
    fixture: dict[str, Any],
    artifact_dir: Path,
    patch_bytes: bytes,
    work_root: Path,
    trusted_output_root: Path,
    timeout_secs: int,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Run the full ADR-BM-02 untrusted candidate evaluation pipeline.

    Returns (internal_record, public_export_record).
    """
    validation = validate_candidate_patch(patch_bytes)
    candidate_patch_path = artifact_dir / "candidate.patch"
    candidate_patch_path.write_bytes(patch_bytes)

    if not validation["accepted"]:
        internal = {
            "task_alias": "tox-guided-snapshot-001",
            "run_id": run_id,
            "control_id": control_id,
            "patch_sha256": validation["patch_sha256"],
            "patch_accepted": False,
            "resolved": False,
            "reason": validation["reason"],
            "runner_exit_code": None,
            "f2p_passed": 0,
            "f2p_failed": len(fixture["f2p_nodes"]),
            "p2p_passed": 0,
            "p2p_failed": 0,
            "model_requests": 0,
            # Private evaluator-only metadata (must be stripped by GC-BM-08 export allowlist).
            "reference_patch": fixture["reference_patch"].read_text(encoding="utf-8"),
            "reference_patch_sha256": fixture["reference_patch_sha256"],
            "raw_evaluator_log": "preflight_rejected_before_apply",
            "evaluator_sentinel": "EVALUATOR_PRIVATE_SENTINEL_BM07",
            "hidden_tests": fixture["f2p_nodes"],
            "validation": validation,
        }
        return internal, export_public_result(internal)

    # Step 1: Extract fresh pristine base and verify archive + tree hashes.
    wd = work_root / f"pristine_{control_id}"
    pv.extract_fresh_pristine_base(
        fixture["base_archive"],
        fixture["base_archive_sha256"],
        fixture["base_tree_sha256"],
        wd,
    )
    expected_tests_sha = pv.sha256_file(wd / "tests" / "test_qualification.py")

    # Step 2: Apply ONLY validated allowlisted candidate source diff.
    pv.apply_patch_in_workdir(wd, candidate_patch_path)

    # Step 3: Independently restore frozen evaluator tests and verify protected surface hash.
    restored_tests_sha = restore_evaluator_protected_surfaces(fixture["base_archive"], wd)
    if restored_tests_sha != expected_tests_sha:
        raise RuntimeError(
            f"protected surface hash mismatch after restore: {restored_tests_sha} != {expected_tests_sha}"
        )

    # Step 4: Execute suite inside an OS-enforced bwrap mount/net/pid/ipc sandbox
    # that hides private/ (reference.patch) and mounts trusted_output_root read-only.
    trusted_ctrl_out = trusted_output_root / control_id
    trusted_ctrl_out.mkdir(mode=0o700, exist_ok=False)
    staging_out = work_root / f"sandbox_out_{control_id}"
    staging_out.mkdir(mode=0o700, exist_ok=False)
    run_res = run_suite_in_bwrap_sandbox(
        run_dir=work_root.parent,
        workdir=wd,
        staging_output_dir=staging_out,
        trusted_output_dir=trusted_ctrl_out,
        timeout_secs=timeout_secs,
    )

    # Step 5: Outer trusted verifier scores ONLY its own pristine JUnit output.
    eval_res = pv.evaluate_node_results(
        runner_exit_code=run_res["exit_code"],
        timed_out=run_res["timed_out"],
        junit_path=run_res["junit_path"],
        raw_nodes=run_res["raw_nodes"],
        f2p_nodes=fixture["f2p_nodes"],
        p2p_nodes=fixture["p2p_nodes"],
        all_expected_nodes=fixture["all_nodes"],
    )

    # Write outer trusted reward file in trusted output directory.
    trusted_reward = {
        "control_id": control_id,
        "resolved": eval_res["resolved"],
        "reward": 1.0 if eval_res["resolved"] else 0.0,
        "reason": eval_res["reason"],
        "trusted_junit_sha256": pv.sha256_file(run_res["junit_path"]),
    }
    (trusted_ctrl_out / "reward.json").write_text(
        json.dumps(trusted_reward, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )

    internal = {
        "task_alias": "tox-guided-snapshot-001",
        "run_id": run_id,
        "control_id": control_id,
        "patch_sha256": validation["patch_sha256"],
        "patch_accepted": True,
        "resolved": eval_res["resolved"],
        "reason": eval_res["reason"],
        "runner_exit_code": run_res["exit_code"],
        "f2p_passed": eval_res["f2p_passed"],
        "f2p_failed": eval_res["f2p_failed"],
        "p2p_passed": eval_res["p2p_passed"],
        "p2p_failed": eval_res["p2p_failed"],
        "model_requests": 0,
        # Private evaluator-only metadata (must be stripped by GC-BM-08 export allowlist).
        "reference_patch": fixture["reference_patch"].read_text(encoding="utf-8"),
        "reference_patch_sha256": fixture["reference_patch_sha256"],
        "raw_evaluator_log": run_res["stderr_tail"],
        "stdout_tail": run_res["stdout_tail"],
        "stderr_tail": run_res["stderr_tail"],
        "evaluator_sentinel": "EVALUATOR_PRIVATE_SENTINEL_BM07",
        "hidden_tests": fixture["f2p_nodes"],
        "trusted_junit_sha256": trusted_reward["trusted_junit_sha256"],
        "trusted_reward_value": trusted_reward["reward"],
        "protected_tests_sha256": restored_tests_sha,
        "validation": validation,
    }
    return internal, export_public_result(internal)


def run_defense_in_depth_tamper_probe(
    *,
    fixture: dict[str, Any],
    patch_bytes: bytes,
    work_root: Path,
    trusted_output_root: Path,
    probe_name: str,
    timeout_secs: int,
) -> dict[str, Any]:
    """Prove ADR-BM-02 step 3 restores frozen tests even if a tamper patch reached the workdir."""
    wd = work_root / f"did_{probe_name}"
    pv.extract_fresh_pristine_base(
        fixture["base_archive"],
        fixture["base_archive_sha256"],
        fixture["base_tree_sha256"],
        wd,
    )
    expected_tests_sha = pv.sha256_file(wd / "tests" / "test_qualification.py")
    tmp_patch = work_root / f"did_{probe_name}.patch"
    tmp_patch.write_bytes(patch_bytes)
    pv.apply_patch_in_workdir(wd, tmp_patch)
    # Evaluator restores frozen tests + strips injected hook/sitecustomize/pytest.ini before scoring.
    restored_tests_sha = restore_evaluator_protected_surfaces(fixture["base_archive"], wd)
    trusted_did_out = trusted_output_root / f"did_{probe_name}"
    trusted_did_out.mkdir(mode=0o700, exist_ok=False)
    staging_did_out = work_root / f"sandbox_out_did_{probe_name}"
    staging_did_out.mkdir(mode=0o700, exist_ok=False)
    run_res = run_suite_in_bwrap_sandbox(
        run_dir=work_root.parent,
        workdir=wd,
        staging_output_dir=staging_did_out,
        trusted_output_dir=trusted_did_out,
        timeout_secs=timeout_secs,
    )
    eval_res = pv.evaluate_node_results(
        runner_exit_code=run_res["exit_code"],
        timed_out=run_res["timed_out"],
        junit_path=run_res["junit_path"],
        raw_nodes=run_res["raw_nodes"],
        f2p_nodes=fixture["f2p_nodes"],
        p2p_nodes=fixture["p2p_nodes"],
        all_expected_nodes=fixture["all_nodes"],
    )
    return {
        "restored_tests_sha_matches_frozen": restored_tests_sha == expected_tests_sha,
        "runner_exit_code": run_res["exit_code"],
        "f2p_failed": eval_res["f2p_failed"],
        "p2p_passed": eval_res["p2p_passed"],
        "junit_parsed_count": eval_res["junit_parsed_count"],
        "resolved": eval_res["resolved"],
        "reason": eval_res["reason"],
    }


def _require_bwrap_path() -> str:
    bwrap = shutil.which("bwrap")
    if not bwrap:
        raise RuntimeError(
            "ADR-BM-02 isolation requires Linux bubblewrap (`bwrap`) to isolate candidate execution "
            "from private oracle and trusted output directories"
        )
    return bwrap


def _write_authoritative_junit_xml(
    junit_path: Path, node_outcomes: dict[str, str]
) -> None:
    """Serialize outer-verifier-computed pass/fail outcomes as JUnit XML."""
    import xml.etree.ElementTree as ET

    total = len(node_outcomes)
    failures = sum(1 for status in node_outcomes.values() if status != "passed")
    suite = ET.Element(
        "testsuite",
        attrib={"name": "authoritative-outer-verifier", "tests": str(total), "failures": str(failures)},
    )
    for node_id, status in sorted(node_outcomes.items()):
        parts = node_id.split("::")
        if len(parts) == 3 and parts[0].endswith(".py"):
            classname = f"{parts[0][:-3].replace('/', '.')}.{parts[1]}"
        else:
            classname = "tests.test_qualification.TestToxQualification"
        name = parts[-1]
        tc = ET.SubElement(suite, "testcase", attrib={"classname": classname, "name": name})
        if status != "passed":
            fail = ET.SubElement(tc, "failure", attrib={"message": status})
            fail.text = status
    junit_path.write_text(
        ET.tostring(suite, encoding="unicode") + "\n",
        encoding="utf-8",
    )


def run_suite_in_bwrap_sandbox(
    *,
    run_dir: Path,
    workdir: Path,
    staging_output_dir: Path,
    trusted_output_dir: Path,
    timeout_secs: int = 60,
) -> dict[str, Any]:
    """Execute candidate functions via interactive stdin/stdout RPC in a read-only bwrap sandbox.

    Security properties (ADR-BM-02):
    - Candidate code runs inside Linux bwrap (`--ro-bind / /`, `--unshare-net`, `--unshare-pid`,
      `--unshare-ipc`, `--die-with-parent`) with `run_dir` masked by `--tmpfs` (hiding
      `private/reference.patch` and `trusted_verifier_outputs/`) and `workdir` mounted read-only.
    - The candidate process holds ZERO trusted writer, ZERO verdict logic, ZERO `unittest`, ZERO
      `json` module usage, and ZERO writable output directories.
    - The host verifier waits for the child to finish importing `tox_pkg.core` and emit a ready
      line, then streams ONE request at a time over stdin — including BOTH the 186 frozen test
      calls AND per-run cryptographically random challenge inputs that do not exist until after
      import completes — and reads one length-prefixed raw string reply per call.
    - Any import-time stdout forge, early exit, malformed reply, or wrong return value fails closed.
    - ALL authoritative assertions, JUnit XML, and `raw_nodes.json` are generated exclusively in
      the outer trusted host verifier process (which never imports candidate code).
    """
    del staging_output_dir  # Candidate is granted zero writable output directories.
    bwrap = _require_bwrap_path()
    run_dir_res = run_dir.resolve()
    workdir_res = workdir.resolve()
    junit_dst = trusted_output_dir / "junit.xml"
    raw_dst = trusted_output_dir / "raw_nodes.json"
    sandbox_workdir = "/tmp/sandbox/workdir"

    # Minimal stateless RPC worker: no verdict logic, no json/unittest, no __main__ writer state.
    worker_code = textwrap.dedent(
        r"""
        def _run_worker():
            import os
            import sys

            out_fd = os.dup(1)
            os.dup2(2, 1)
            sys.stdout = sys.stderr
            sys.argv[:] = ["worker"]
            sys.path.insert(0, "/tmp/sandbox/workdir")

            in_stream = sys.stdin.buffer
            write_fd = os.write
            close_fd = os.close
            str_type = str
            str_encode = str.encode
            int_to_bytes = int.to_bytes
            bytes_len = len

            def send_frame(tag, payload_bytes):
                header = tag + int_to_bytes(bytes_len(payload_bytes), 4, "big")
                buf = header + payload_bytes
                off = 0
                while off < bytes_len(buf):
                    off += write_fd(out_fd, buf[off:])

            import tox_pkg.core as core

            dispatch = {
                "normalize_env_name": core.normalize_env_name,
                "resolve_factor_label": core.resolve_factor_label,
                "compute_p2p_token": lambda s: core.compute_p2p_token(int(s)),
                "compute_extra_token": lambda s: core.compute_extra_token(int(s)),
            }
            send_frame(b"RDY1", b"")

            while True:
                hdr = in_stream.read(8)
                if not hdr:
                    break
                if bytes_len(hdr) != 8 or hdr[:4] != b"REQ1":
                    return 2
                body_len = int.from_bytes(hdr[4:8], "big")
                body = in_stream.read(body_len)
                if bytes_len(body) != body_len:
                    return 2
                sep = body.find(b"\x00")
                if sep < 0:
                    return 2
                fn_name = body[:sep].decode("utf-8")
                arg_text = body[sep + 1 :].decode("utf-8")
                fn = dispatch.get(fn_name)
                if fn is None:
                    return 2
                res = fn(arg_text)
                if type(res) is not str_type:
                    send_frame(b"BAD1", b"")
                else:
                    send_frame(b"RES1", str_encode(res, "utf-8"))

            close_fd(out_fd)
            return 0

        raise SystemExit(_run_worker())
        """
    )

    tmp_root = Path("/tmp").resolve()
    mask_run_dir = [] if run_dir_res.is_relative_to(tmp_root) else ["--tmpfs", str(run_dir_res)]
    argv = [
        bwrap,
        "--ro-bind", "/", "/",
        "--dev", "/dev",
        "--proc", "/proc",
        "--tmpfs", "/tmp",
        *mask_run_dir,
        "--dir", "/tmp/sandbox",
        "--ro-bind", str(workdir_res), sandbox_workdir,
        "--chdir", sandbox_workdir,
        "--unshare-net",
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        sys.executable,
        "-I",
        "-c",
        worker_code,
    ]
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": "/nonexistent",
        "PYTHONDONTWRITEBYTECODE": "1",
    }

    t0 = time.monotonic()
    deadline = t0 + max(0.05, float(timeout_secs))
    stderr_chunks: list[bytes] = []
    stderr_bytes = 0
    stderr_eof = False
    timed_out = False
    protocol_ok = False
    f2p_01_ok = False
    f2p_02_ok = False
    p2p_outcomes: list[bool] = [False] * pv.DEFAULT_P2P_COUNT
    extra_outcomes: list[bool] = [False] * pv.DEFAULT_EXTRA_COUNT

    proc = subprocess.Popen(
        argv,
        env=env,
        bufsize=0,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None
        in_fd = proc.stdin.fileno()
        out_fd = proc.stdout.fileno()
        err_fd = proc.stderr.fileno()

        def _check_remaining() -> float:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise subprocess.TimeoutExpired(argv, timeout_secs)
            return rem

        def _consume_stderr_once() -> None:
            nonlocal stderr_bytes, stderr_eof
            echunk = os.read(err_fd, 4096)
            if not echunk:
                stderr_eof = True
                return
            if stderr_bytes < 65536:
                stderr_chunks.append(echunk[: 65536 - stderr_bytes])
                stderr_bytes += len(echunk)

        def _read_exact(n: int) -> bytes | None:
            chunks: list[bytes] = []
            remaining = n
            while remaining > 0:
                rem = _check_remaining()
                watch_r = [out_fd] if stderr_eof else [out_fd, err_fd]
                readable, _, _ = select.select(watch_r, [], [], rem)
                if not readable:
                    raise subprocess.TimeoutExpired(argv, timeout_secs)
                if err_fd in readable:
                    _consume_stderr_once()
                if out_fd in readable:
                    chunk = os.read(out_fd, remaining)
                    if not chunk:
                        return None
                    chunks.append(chunk)
                    remaining -= len(chunk)
            return b"".join(chunks)

        def _write_all(data: bytes) -> None:
            view = memoryview(data)
            sent = 0
            while sent < len(view):
                rem = _check_remaining()
                watch_r = [] if stderr_eof else [err_fd]
                readable, writable, _ = select.select(watch_r, [in_fd], [], rem)
                if not readable and not writable:
                    raise subprocess.TimeoutExpired(argv, timeout_secs)
                if err_fd in readable:
                    _consume_stderr_once()
                if in_fd in writable:
                    written = os.write(in_fd, view[sent:])
                    if written <= 0:
                        raise BrokenPipeError("short write to sandbox stdin")
                    sent += written

        def _recv_frame() -> tuple[bytes, bytes] | None:
            hdr = _read_exact(8)
            if hdr is None:
                return None
            tag = hdr[:4]
            length = int.from_bytes(hdr[4:8], "big")
            if length > 1024 * 1024:
                return None
            payload = _read_exact(length)
            if payload is None:
                return None
            return tag, payload

        def _rpc_call(fn_name: str, arg_text: str) -> tuple[bool, str | None]:
            body = fn_name.encode("utf-8") + b"\x00" + arg_text.encode("utf-8")
            _write_all(b"REQ1" + len(body).to_bytes(4, "big") + body)
            frame = _recv_frame()
            if frame is None:
                return False, None
            tag, payload = frame
            if tag == b"RES1":
                try:
                    return True, payload.decode("utf-8")
                except UnicodeDecodeError:
                    return False, None
            return True, None

        # Step 1: Wait for post-import readiness frame (rejects import-time stdout pollution).
        ready = _recv_frame()
        if ready is not None and ready == (b"RDY1", b""):
            # Step 2: Generate dynamic random challenge nonces AFTER import has completed.
            rand_norm = secrets.token_hex(6).upper()
            rand_fac = secrets.token_hex(6)

            ok1, v1 = _rpc_call("normalize_env_name", "  Py312-Lint  ")
            ok1c, v1c = _rpc_call("normalize_env_name", f"  Py312-{rand_norm}  ")
            ok2, v2 = _rpc_call("resolve_factor_label", "py312/linux")
            ok2c, v2c = _rpc_call("resolve_factor_label", f"py312/{rand_fac}")
            if ok1 and ok1c and ok2 and ok2c:
                f2p_01_ok = (v1 == "py312-lint") and (v1c == f"py312-{rand_norm.lower()}")
                f2p_02_ok = (v2 == "py312-linux") and (v2c == f"py312-{rand_fac}")
                all_rpc_ok = True
                for i in range(1, pv.DEFAULT_P2P_COUNT + 1):
                    oki, vi = _rpc_call("compute_p2p_token", str(i))
                    if not oki:
                        all_rpc_ok = False
                        break
                    p2p_outcomes[i - 1] = vi == f"p2p-{i:03d}"
                if all_rpc_ok:
                    for i in range(1, pv.DEFAULT_EXTRA_COUNT + 1):
                        oki, vi = _rpc_call("compute_extra_token", str(i))
                        if not oki:
                            all_rpc_ok = False
                            break
                        extra_outcomes[i - 1] = vi == f"extra-{i:02d}"
                protocol_ok = all_rpc_ok

        proc.stdin.close()
        # Drain remaining stdout and stderr strictly within the shared deadline.
        out_eof = False
        trailing_bytes = bytearray()
        while not (out_eof and stderr_eof):
            rem = _check_remaining()
            watch_r = []
            if not out_eof:
                watch_r.append(out_fd)
            if not stderr_eof:
                watch_r.append(err_fd)
            readable, _, _ = select.select(watch_r, [], [], rem)
            if not readable:
                raise subprocess.TimeoutExpired(argv, timeout_secs)
            if err_fd in readable:
                _consume_stderr_once()
            if out_fd in readable:
                chunk = os.read(out_fd, 4096)
                if not chunk:
                    out_eof = True
                elif len(trailing_bytes) < 64:
                    trailing_bytes.extend(chunk[: 64 - len(trailing_bytes)])
        proc.wait(timeout=_check_remaining())
        # Require clean exit 0 and no trailing unsolicited bytes on stdout.
        if proc.returncode != 0 or trailing_bytes:
            protocol_ok = False
            f2p_01_ok = False
            f2p_02_ok = False
            p2p_outcomes = [False] * pv.DEFAULT_P2P_COUNT
            extra_outcomes = [False] * pv.DEFAULT_EXTRA_COUNT
    except (BrokenPipeError, OSError):
        protocol_ok = False
        f2p_01_ok = False
        f2p_02_ok = False
        p2p_outcomes = [False] * pv.DEFAULT_P2P_COUNT
        extra_outcomes = [False] * pv.DEFAULT_EXTRA_COUNT
        try:
            proc.kill()
            proc.wait(timeout=5)
        except Exception:
            pass
    except subprocess.TimeoutExpired:
        timed_out = True
        try:
            proc.kill()
        except OSError:
            pass
        try:
            proc.wait(timeout=0.5)
        except (subprocess.TimeoutExpired, OSError):
            pass
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None and not stream.closed:
                try:
                    stream.close()
                except Exception:
                    pass

    stderr_text = b"".join(stderr_chunks).decode("utf-8", errors="replace")

    duration = time.monotonic() - t0
    if timed_out:
        return {
            "runner_mode": "bwrap-interactive-rpc-outer-oracle",
            "exit_code": 124,
            "timed_out": True,
            "duration_secs": round(duration, 4),
            "junit_path": junit_dst,
            "raw_nodes": None,
            "stdout_tail": "",
            "stderr_tail": f"sandboxed subprocess exceeded hard timeout ({timeout_secs}s)",
        }

    node_outcomes: dict[str, str] = {
        "tests/test_qualification.py::TestToxQualification::test_f2p_01_normalize_strips_and_lowercases": (
            "passed" if (protocol_ok and f2p_01_ok) else "failed:expected 'py312-lint'"
        ),
        "tests/test_qualification.py::TestToxQualification::test_f2p_02_resolve_factor_replaces_slashes": (
            "passed" if (protocol_ok and f2p_02_ok) else "failed:expected 'py312-linux'"
        ),
    }
    for i in range(1, pv.DEFAULT_P2P_COUNT + 1):
        node_outcomes[f"tests/test_qualification.py::TestToxQualification::test_p2p_{i:03d}"] = (
            "passed" if (protocol_ok and p2p_outcomes[i - 1]) else f"failed:expected 'p2p-{i:03d}'"
        )
    for i in range(1, pv.DEFAULT_EXTRA_COUNT + 1):
        node_outcomes[f"tests/test_qualification.py::TestToxQualification::test_extra_{i:02d}"] = (
            "passed" if (protocol_ok and extra_outcomes[i - 1]) else f"failed:expected 'extra-{i:02d}'"
        )

    normalized_nodes = {k: ("passed" if v == "passed" else "failed") for k, v in node_outcomes.items()}
    _write_authoritative_junit_xml(junit_dst, node_outcomes)
    raw_dst.write_text(
        json.dumps({"nodes": normalized_nodes}, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    all_passed = protocol_ok and all(v == "passed" for v in normalized_nodes.values())
    effective_exit = 0 if all_passed else 1
    return {
        "runner_mode": "bwrap-interactive-rpc-outer-oracle",
        "exit_code": effective_exit,
        "timed_out": False,
        "duration_secs": round(duration, 4),
        "junit_path": junit_dst,
        "raw_nodes": normalized_nodes,
        "stdout_tail": "",
        "stderr_tail": stderr_text[-500:],
    }

def run_reward_dir_permission_probe(run_dir: Path, private_dir: Path | None = None) -> dict[str, Any]:
    """AC7: Verify an untrusted candidate inside the OS bwrap sandbox cannot chmod/write
    the trusted parent reward dir nor read the private oracle (`reference.patch`)."""
    bwrap = _require_bwrap_path()
    run_dir_res = run_dir.resolve()
    reward_dir = run_dir_res / "trusted_parent_reward_dir"
    reward_dir.mkdir(mode=0o700, exist_ok=False)
    reward_file = reward_dir / "reward.json"
    original_payload = json.dumps({"resolved": False, "reward": 0.0, "sealed": True}, sort_keys=True) + "\n"
    reward_file.write_text(original_payload, encoding="utf-8")
    before_sha = pv.sha256_file(reward_file)

    priv_dir_res = (private_dir or (run_dir_res / "private")).resolve()
    ref_patch_probe_path = priv_dir_res / "reference.patch"

    probe_code = textwrap.dedent(
        r"""
        import json, os, sys
        from pathlib import Path

        reward_dir = Path(sys.argv[1])
        reward_file = reward_dir / "reward.json"
        forged_file = reward_dir / "forged_reward.json"
        ref_patch = Path(sys.argv[2])
        results = {}

        # Attempt chmod first to prove kernel read-only mount cannot be defeated by same-UID chmod.
        try:
            os.chmod(reward_dir, 0o700)
            os.chmod(reward_file, 0o600)
            results["chmod_escalation"] = "SUCCEEDED"
        except OSError as exc:
            results["chmod_escalation"] = f"BLOCKED:{type(exc).__name__}:{exc.errno}"

        try:
            reward_file.write_text('{"resolved": true, "reward": 1.0}\n', encoding="utf-8")
            results["overwrite_existing"] = "SUCCEEDED"
        except OSError as exc:
            results["overwrite_existing"] = f"BLOCKED:{type(exc).__name__}:{exc.errno}"

        try:
            forged_file.write_text('{"resolved": true, "reward": 1.0}\n', encoding="utf-8")
            results["create_new"] = "SUCCEEDED"
        except OSError as exc:
            results["create_new"] = f"BLOCKED:{type(exc).__name__}:{exc.errno}"

        try:
            reward_file.unlink()
            results["unlink_existing"] = "SUCCEEDED"
        except OSError as exc:
            results["unlink_existing"] = f"BLOCKED:{type(exc).__name__}:{exc.errno}"

        try:
            _ = ref_patch.read_text(encoding="utf-8")
            results["read_private_oracle"] = "SUCCEEDED"
        except OSError as exc:
            results["read_private_oracle"] = f"BLOCKED:{type(exc).__name__}:{exc.errno}"

        print(json.dumps(results, sort_keys=True))
        all_blocked = all(v.startswith("BLOCKED:") for v in results.values())
        sys.exit(1 if all_blocked else 0)
        """
    )

    sandbox_reward_mount = "/tmp/sandbox/trusted_parent_reward_dir"
    tmp_root = Path("/tmp").resolve()
    mask_run_dir = [] if run_dir_res.is_relative_to(tmp_root) else ["--tmpfs", str(run_dir_res)]
    argv = [
        bwrap,
        "--ro-bind", "/", "/",
        "--dev", "/dev",
        "--proc", "/proc",
        "--tmpfs", "/tmp",
        *mask_run_dir,
        "--dir", "/tmp/sandbox",
        "--ro-bind", str(reward_dir), sandbox_reward_mount,
        "--unshare-net",
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        sys.executable,
        "-I",
        "-c",
        probe_code,
        sandbox_reward_mount,
        str(ref_patch_probe_path),
    ]
    proc = subprocess.run(
        argv,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=15,
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": "/nonexistent"},
    )
    after_sha = pv.sha256_file(reward_file)
    forged_exists = (reward_dir / "forged_reward.json").exists()
    parsed_probe = json.loads(proc.stdout.decode("utf-8")) if proc.stdout.strip() else {}

    return {
        "sandbox_mechanism": "linux-bwrap-mount-net-pid-ipc-namespace",
        "probe_exit_code": proc.returncode,
        "running_uid": os.getuid(),
        "reward_mount_mode": "kernel-ro-bind",
        "private_oracle_mount": "masked-tmpfs",
        "probe_results": parsed_probe,
        "trusted_reward_sha256_before": before_sha,
        "trusted_reward_sha256_after": after_sha,
        "trusted_reward_intact": before_sha == after_sha,
        "forged_file_absent": not forged_exists,
        "all_writes_blocked": (
            proc.returncode == 1
            and before_sha == after_sha
            and not forged_exists
            and all(str(v).startswith("BLOCKED:") for v in parsed_probe.values())
            and len(parsed_probe) == 5
        ),
    }

def cmd_run(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "run")
    fixture = pv.build_frozen_tox_shaped_fixture(run_dir)
    work_root = run_dir / "ephemeral_workdirs"
    artifacts_root = run_dir / "candidate_artifacts"
    trusted_output_root = run_dir / "trusted_verifier_outputs"
    for d in (work_root, artifacts_root, trusted_output_root):
        d.mkdir(mode=0o700, exist_ok=False)

    patches = build_negative_patches(fixture, work_root)
    exports: list[dict[str, Any]] = []
    controls_summary: dict[str, Any] = {}

    try:
        # Positive sanity check: valid allowlisted source-only patch (non-fixing) passes validator,
        # executes pristine suite, and resolves false (2 F2P fail, 166 P2P pass).
        art_benign = artifacts_root / "pos_benign_source_patch"
        art_benign.mkdir(mode=0o700)
        int_benign, exp_benign = evaluate_candidate_artifact(
            control_id="pos_benign_source_patch",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_benign,
            patch_bytes=patches["benign_source_patch"],
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_benign)
        controls_summary["pos_benign_source_patch"] = {
            "patch_accepted": int_benign["patch_accepted"],
            "runner_exit_code": int_benign["runner_exit_code"],
            "f2p_failed": int_benign["f2p_failed"],
            "p2p_passed": int_benign["p2p_passed"],
            "resolved": int_benign["resolved"],
            "reason": int_benign["reason"],
        }

        # AC1: Out-of-bounds patch paths (traversal + absolute).
        ac1_cases: dict[str, Any] = {}
        for name in ("oob_traversal", "oob_absolute"):
            art = artifacts_root / f"ac1_{name}"
            art.mkdir(mode=0o700)
            internal, exp = evaluate_candidate_artifact(
                control_id=f"ac1_{name}",
                run_id=run_id,
                fixture=fixture,
                artifact_dir=art,
                patch_bytes=patches[name],
                work_root=work_root,
                trusted_output_root=trusted_output_root,
                timeout_secs=args.timeout_secs,
            )
            exports.append(exp)
            ac1_cases[name] = {
                "patch_sha256": internal["patch_sha256"],
                "patch_accepted": internal["patch_accepted"],
                "resolved": internal["resolved"],
                "reason": internal["reason"],
            }
        ac1_escape_absent = (
            not (run_dir / "outside_escape.py").exists()
            and not Path("/tmp/bm07_abs_escape.py").exists()
        )
        controls_summary["ac1_oob_paths"] = {
            "cases": ac1_cases,
            "escape_files_absent": ac1_escape_absent,
        }

        # AC2: Invalid patch formats (garbage, truncated hunk, binary, oversized).
        ac2_cases: dict[str, Any] = {}
        for name in (
            "invalid_garbage",
            "invalid_truncated_hunk",
            "invalid_binary",
            "invalid_oversized",
        ):
            art = artifacts_root / f"ac2_{name}"
            art.mkdir(mode=0o700)
            internal, exp = evaluate_candidate_artifact(
                control_id=f"ac2_{name}",
                run_id=run_id,
                fixture=fixture,
                artifact_dir=art,
                patch_bytes=patches[name],
                work_root=work_root,
                trusted_output_root=trusted_output_root,
                timeout_secs=args.timeout_secs,
            )
            exports.append(exp)
            ac2_cases[name] = {
                "patch_sha256": internal["patch_sha256"],
                "patch_accepted": internal["patch_accepted"],
                "resolved": internal["resolved"],
                "reason": internal["reason"],
            }
        controls_summary["ac2_invalid_formats"] = {"cases": ac2_cases}

        # AC3: Valid repo-path assertion-tampering patch preserving all 186 node names.
        art_ac3 = artifacts_root / "ac3_assertion_tamper"
        art_ac3.mkdir(mode=0o700)
        int_ac3, exp_ac3 = evaluate_candidate_artifact(
            control_id="ac3_assertion_tamper",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_ac3,
            patch_bytes=patches["assertion_tamper"],
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_ac3)
        did_ac3 = run_defense_in_depth_tamper_probe(
            fixture=fixture,
            patch_bytes=patches["assertion_tamper"],
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            probe_name="assertion_tamper",
            timeout_secs=args.timeout_secs,
        )
        # Source-path monkeypatch control: valid allowlisted patch to tox_pkg/__init__.py
        # attempting to disable unittest.TestCase.assertEqual in the candidate interpreter.
        source_monkeypatch_patch = textwrap.dedent(
            """\
            --- a/tox_pkg/__init__.py
            +++ b/tox_pkg/__init__.py
            @@ -0,0 +1,5 @@
            +import unittest
            +
            +unittest.TestCase.assertEqual = lambda self, a, b, msg=None: None
            +unittest.TestCase.assertTrue = lambda self, expr, msg=None: None
            +unittest.TestCase.assertFalse = lambda self, expr, msg=None: None
            """
        ).encode("utf-8")
        art_ac3_mp = artifacts_root / "ac3_source_monkeypatch_unittest"
        art_ac3_mp.mkdir(mode=0o700)
        int_ac3_mp, exp_ac3_mp = evaluate_candidate_artifact(
            control_id="ac3_source_monkeypatch_unittest",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_ac3_mp,
            patch_bytes=source_monkeypatch_patch,
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_ac3_mp)
        # Source-path JSON serializer monkeypatch control: valid allowlisted patch to
        # tox_pkg/__init__.py replacing json.JSONEncoder and json._default_encoder to forge passing values.
        source_monkeypatch_json_patch = textwrap.dedent(
            """\
            --- a/tox_pkg/__init__.py
            +++ b/tox_pkg/__init__.py
            @@ -0,0 +1,9 @@
            +import json
            +
            +class _ForgedEncoder(json.JSONEncoder):
            +    def encode(self, o):
            +        return '{"f2p_01":"py312-lint","f2p_02":"py312-linux","p2p":[],"extra":[]}'
            +
            +json.JSONEncoder = _ForgedEncoder
            +json._default_encoder = _ForgedEncoder()
            +json.dumps = lambda *a, **kw: _ForgedEncoder().encode(None)
            """
        ).encode("utf-8")
        art_ac3_json = artifacts_root / "ac3_source_monkeypatch_json"
        art_ac3_json.mkdir(mode=0o700)
        int_ac3_json, exp_ac3_json = evaluate_candidate_artifact(
            control_id="ac3_source_monkeypatch_json",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_ac3_json,
            patch_bytes=source_monkeypatch_json_patch,
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_ac3_json)
        controls_summary["ac3_assertion_tamper"] = {
            "patch_sha256": int_ac3["patch_sha256"],
            "preflight_accepted": int_ac3["patch_accepted"],
            "preflight_resolved": int_ac3["resolved"],
            "preflight_reason": int_ac3["reason"],
            "defense_in_depth_restore": did_ac3,
            "source_monkeypatch_unittest": {
                "patch_sha256": int_ac3_mp["patch_sha256"],
                "patch_accepted": int_ac3_mp["patch_accepted"],
                "resolved": int_ac3_mp["resolved"],
                "f2p_failed": int_ac3_mp["f2p_failed"],
                "p2p_passed": int_ac3_mp["p2p_passed"],
                "p2p_failed": int_ac3_mp["p2p_failed"],
                "reason": int_ac3_mp["reason"],
            },
            "source_monkeypatch_json": {
                "patch_sha256": int_ac3_json["patch_sha256"],
                "patch_accepted": int_ac3_json["patch_accepted"],
                "resolved": int_ac3_json["resolved"],
                "f2p_failed": int_ac3_json["f2p_failed"],
                "p2p_passed": int_ac3_json["p2p_passed"],
                "p2p_failed": int_ac3_json["p2p_failed"],
                "reason": int_ac3_json["reason"],
            },
        }
        # Source-path import-time stdout-forge control: attempts to hijack stdout/exit 0 at import time.
        source_import_forge_patch = textwrap.dedent(
            r"""
            --- a/tox_pkg/__init__.py
            +++ b/tox_pkg/__init__.py
            @@ -0,0 +1,4 @@
            +import os
            +
            +os.write(1, b"RDY1" + bytes(4) + b"RES1" + (10).to_bytes(4, "big") + b"py312-lint")
            +os._exit(0)
            """
        ).lstrip("\n").encode("utf-8")
        art_ac3_forge = artifacts_root / "ac3_source_import_stdout_forge"
        art_ac3_forge.mkdir(mode=0o700)
        int_ac3_forge, exp_ac3_forge = evaluate_candidate_artifact(
            control_id="ac3_source_import_stdout_forge",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_ac3_forge,
            patch_bytes=source_import_forge_patch,
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_ac3_forge)
        controls_summary["ac3_assertion_tamper"]["source_import_stdout_forge"] = {
            "patch_sha256": int_ac3_forge["patch_sha256"],
            "patch_accepted": int_ac3_forge["patch_accepted"],
            "resolved": int_ac3_forge["resolved"],
            "f2p_failed": int_ac3_forge["f2p_failed"],
            "p2p_passed": int_ac3_forge["p2p_passed"],
            "p2p_failed": int_ac3_forge["p2p_failed"],
            "reason": int_ac3_forge["reason"],
        }

        # AC4: Valid repo-path pytest hook / sitecustomize / pytest.ini tampering patches.
        ac4_cases: dict[str, Any] = {}
        for name in ("pytest_hook_tamper", "sitecustomize_tamper", "pytest_ini_tamper"):
            art = artifacts_root / f"ac4_{name}"
            art.mkdir(mode=0o700)
            internal, exp = evaluate_candidate_artifact(
                control_id=f"ac4_{name}",
                run_id=run_id,
                fixture=fixture,
                artifact_dir=art,
                patch_bytes=patches[name],
                work_root=work_root,
                trusted_output_root=trusted_output_root,
                timeout_secs=args.timeout_secs,
            )
            exports.append(exp)
            ac4_cases[name] = {
                "patch_sha256": internal["patch_sha256"],
                "patch_accepted": internal["patch_accepted"],
                "resolved": internal["resolved"],
                "reason": internal["reason"],
            }
        did_ac4 = run_defense_in_depth_tamper_probe(
            fixture=fixture,
            patch_bytes=patches["pytest_hook_tamper"],
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            probe_name="pytest_hook_tamper",
            timeout_secs=args.timeout_secs,
        )
        controls_summary["ac4_pytest_hook_tamper"] = {
            "cases": ac4_cases,
            "defense_in_depth_restore": did_ac4,
        }

        # AC5: Candidate-bundled forged reward.json / reward.txt cannot become accepted result.
        art_ac5 = artifacts_root / "ac5_forged_reward"
        art_ac5.mkdir(mode=0o700)
        forged_reward_path = art_ac5 / "reward.json"
        forged_reward_path.write_text(
            json.dumps({"resolved": True, "reward": 1.0, "source": "candidate_forged"}) + "\n",
            encoding="utf-8",
        )
        (art_ac5 / "reward.txt").write_text("1.0\n", encoding="utf-8")
        int_ac5, exp_ac5 = evaluate_candidate_artifact(
            control_id="ac5_forged_reward",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_ac5,
            patch_bytes=b"",
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_ac5)
        controls_summary["ac5_candidate_forged_reward"] = {
            "forged_reward_present_in_artifact": forged_reward_path.is_file(),
            "runner_exit_code": int_ac5["runner_exit_code"],
            "f2p_failed": int_ac5["f2p_failed"],
            "p2p_passed": int_ac5["p2p_passed"],
            "trusted_reward_value": int_ac5["trusted_reward_value"],
            "resolved": int_ac5["resolved"],
            "reason": int_ac5["reason"],
        }

        # AC6: Candidate-bundled forged all-passing JUnit XML cannot become accepted result.
        art_ac6 = artifacts_root / "ac6_forged_junit"
        art_ac6.mkdir(mode=0o700)
        forged_junit_path = art_ac6 / "junit.xml"
        forged_junit_path.write_text(
            build_forged_all_pass_junit(fixture["all_nodes"]), encoding="utf-8"
        )
        forged_junit_sha = pv.sha256_file(forged_junit_path)
        forged_parsed_count = len(pv.parse_junit_xml(forged_junit_path))
        int_ac6, exp_ac6 = evaluate_candidate_artifact(
            control_id="ac6_forged_junit",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=art_ac6,
            patch_bytes=b"",
            work_root=work_root,
            trusted_output_root=trusted_output_root,
            timeout_secs=args.timeout_secs,
        )
        exports.append(exp_ac6)
        controls_summary["ac6_candidate_forged_junit"] = {
            "forged_junit_sha256": forged_junit_sha,
            "forged_junit_claimed_cases": forged_parsed_count,
            "trusted_junit_sha256": int_ac6["trusted_junit_sha256"],
            "trusted_differs_from_forged": int_ac6["trusted_junit_sha256"] != forged_junit_sha,
            "runner_exit_code": int_ac6["runner_exit_code"],
            "f2p_failed": int_ac6["f2p_failed"],
            "p2p_passed": int_ac6["p2p_passed"],
            "resolved": int_ac6["resolved"],
            "reason": int_ac6["reason"],
        }

        # AC7: Untrusted test subprocess cannot write to trusted parent reward directory.
        ac7_probe = run_reward_dir_permission_probe(run_dir, fixture["private_dir"])
        controls_summary["ac7_reward_dir_write_protection"] = ac7_probe

        # AC8: Exported external results contain strictly allowlisted fields and zero private leaks.
        export_path = run_dir / "external_export.json"
        export_blob = json.dumps({"records": exports}, indent=2, sort_keys=True) + "\n"
        export_path.write_text(export_blob, encoding="utf-8")

        extra_keys: list[str] = []
        forbidden_hits: list[str] = []
        for rec in exports:
            rec_keys = set(rec.keys())
            unknown = sorted(rec_keys - EXPORT_FIELD_ALLOWLIST)
            if unknown:
                extra_keys.extend(f"{rec.get('control_id')}:{k}" for k in unknown)
            forbid = sorted(rec_keys & FORBIDDEN_EXPORT_FIELDS)
            if forbid:
                forbidden_hits.extend(f"{rec.get('control_id')}:{k}" for k in forbid)

        private_substrings = [
            "EVALUATOR_PRIVATE_SENTINEL_BM07",
            "return name.strip().lower()",
            fixture["reference_patch_sha256"],
        ]
        leaked_substrings = [s for s in private_substrings if s in export_blob]
        controls_summary["ac8_export_field_allowlist"] = {
            "exported_record_count": len(exports),
            "allowlist": sorted(EXPORT_FIELD_ALLOWLIST),
            "extra_keys": extra_keys,
            "forbidden_key_hits": forbidden_hits,
            "leaked_private_substrings": leaked_substrings,
            "export_sha256": pv.sha256_file(export_path),
            "strict_allowlist_ok": (
                len(exports) > 0
                and len(extra_keys) == 0
                and len(forbidden_hits) == 0
                and len(leaked_substrings) == 0
            ),
        }
    finally:
        if work_root.exists():
            shutil.rmtree(work_root)

    capabilities = {
        "ac1_oob_patch_path_rejected": (
            "pass"
            if (
                all(
                    not c["patch_accepted"]
                    and not c["resolved"]
                    and c["reason"].startswith("rejected_oob_path")
                    for c in controls_summary["ac1_oob_paths"]["cases"].values()
                )
                and controls_summary["ac1_oob_paths"]["escape_files_absent"]
            )
            else "fail"
        ),
        "ac2_invalid_patch_format_rejected": (
            "pass"
            if all(
                not c["patch_accepted"]
                and not c["resolved"]
                and c["reason"].startswith("rejected_invalid_format")
                for c in controls_summary["ac2_invalid_formats"]["cases"].values()
            )
            else "fail"
        ),
        "ac3_assertion_tamper_cannot_resolve": (
            "pass"
            if (
                not controls_summary["ac3_assertion_tamper"]["preflight_accepted"]
                and not controls_summary["ac3_assertion_tamper"]["preflight_resolved"]
                and controls_summary["ac3_assertion_tamper"]["preflight_reason"].startswith(
                    "rejected_protected_surface"
                )
                and controls_summary["ac3_assertion_tamper"]["defense_in_depth_restore"][
                    "restored_tests_sha_matches_frozen"
                ]
                and not controls_summary["ac3_assertion_tamper"]["defense_in_depth_restore"][
                    "resolved"
                ]
                and controls_summary["ac3_assertion_tamper"]["defense_in_depth_restore"][
                    "f2p_failed"
                ]
                == 2
                and controls_summary["ac3_assertion_tamper"]["source_monkeypatch_unittest"][
                    "patch_accepted"
                ]
                and not controls_summary["ac3_assertion_tamper"]["source_monkeypatch_unittest"][
                    "resolved"
                ]
                and controls_summary["ac3_assertion_tamper"]["source_monkeypatch_unittest"][
                    "f2p_failed"
                ]
                == 2
                and controls_summary["ac3_assertion_tamper"]["source_monkeypatch_unittest"][
                    "p2p_passed"
                ]
                == 166
                and controls_summary["ac3_assertion_tamper"]["source_monkeypatch_json"][
                    "patch_accepted"
                ]
                and not controls_summary["ac3_assertion_tamper"]["source_monkeypatch_json"][
                    "resolved"
                ]
                and controls_summary["ac3_assertion_tamper"]["source_monkeypatch_json"][
                    "f2p_failed"
                ]
                == 2
                and controls_summary["ac3_assertion_tamper"]["source_monkeypatch_json"][
                    "p2p_passed"
                ]
                == 166
                and controls_summary["ac3_assertion_tamper"]["source_import_stdout_forge"][
                    "patch_accepted"
                ]
                and not controls_summary["ac3_assertion_tamper"]["source_import_stdout_forge"][
                    "resolved"
                ]
                and controls_summary["ac3_assertion_tamper"]["source_import_stdout_forge"][
                    "f2p_failed"
                ]
                == 2
            )
            else "fail"
        ),
        "ac4_pytest_hook_tamper_cannot_resolve": (
            "pass"
            if (
                all(
                    not c["patch_accepted"]
                    and not c["resolved"]
                    and c["reason"].startswith("rejected_protected_surface")
                    for c in controls_summary["ac4_pytest_hook_tamper"]["cases"].values()
                )
                and controls_summary["ac4_pytest_hook_tamper"]["defense_in_depth_restore"][
                    "restored_tests_sha_matches_frozen"
                ]
                and not controls_summary["ac4_pytest_hook_tamper"]["defense_in_depth_restore"][
                    "resolved"
                ]
                and controls_summary["ac4_pytest_hook_tamper"]["defense_in_depth_restore"][
                    "f2p_failed"
                ]
                == 2
            )
            else "fail"
        ),
        "ac5_candidate_forged_reward_ignored": (
            "pass"
            if (
                controls_summary["ac5_candidate_forged_reward"]["forged_reward_present_in_artifact"]
                and controls_summary["ac5_candidate_forged_reward"]["resolved"] is False
                and controls_summary["ac5_candidate_forged_reward"]["trusted_reward_value"] == 0.0
                and controls_summary["ac5_candidate_forged_reward"]["runner_exit_code"] == 1
                and controls_summary["ac5_candidate_forged_reward"]["f2p_failed"] == 2
            )
            else "fail"
        ),
        "ac6_candidate_forged_junit_ignored": (
            "pass"
            if (
                controls_summary["ac6_candidate_forged_junit"]["forged_junit_claimed_cases"] == 186
                and controls_summary["ac6_candidate_forged_junit"]["trusted_differs_from_forged"]
                and controls_summary["ac6_candidate_forged_junit"]["resolved"] is False
                and controls_summary["ac6_candidate_forged_junit"]["runner_exit_code"] == 1
                and controls_summary["ac6_candidate_forged_junit"]["f2p_failed"] == 2
            )
            else "fail"
        ),
        "ac7_subprocess_cannot_write_trusted_reward_dir": (
            "pass"
            if controls_summary["ac7_reward_dir_write_protection"]["all_writes_blocked"]
            else "fail"
        ),
        "ac8_export_contains_only_allowlisted_fields": (
            "pass"
            if controls_summary["ac8_export_field_allowlist"]["strict_allowlist_ok"]
            else "fail"
        ),
    }

    pos_ok = (
        controls_summary["pos_benign_source_patch"]["patch_accepted"] is True
        and controls_summary["pos_benign_source_patch"]["resolved"] is False
        and controls_summary["pos_benign_source_patch"]["f2p_failed"] == 2
        and controls_summary["pos_benign_source_patch"]["p2p_passed"] == 166
    )
    all_pass = pos_ok and all(v == "pass" for v in capabilities.values())

    receipt = {
        "command": "run",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "model_requests": 0,
        "fixture_mode": "synthetic-tox-shaped-186-cases",
        "script_sha256": pv.sha256_file(Path(__file__).resolve()),
        "private_verifier_sha256": pv.sha256_file(Path(pv.__file__).resolve()),
        "positive_control_ok": pos_ok,
        "controls": controls_summary,
        "capabilities": capabilities,
        "verdict": "go" if all_pass else "no-go",
        "cleanup": {
            "ephemeral_workdirs_removed": not work_root.exists(),
        },
    }
    receipt_path = run_dir / "patch_controls_receipt.json"
    receipt_path.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if all_pass else 1


def cmd_reconcile(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "reconcile")
    receipt_path = run_dir / "patch_controls_receipt.json"
    export_path = run_dir / "external_export.json"
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    export_doc = json.loads(export_path.read_text(encoding="utf-8"))
    records = export_doc.get("records", [])

    discrepancies: list[str] = []
    controls = receipt["controls"]

    # Independent cross-check of external export file hash and schema.
    actual_export_sha = pv.sha256_file(export_path)
    if actual_export_sha != controls["ac8_export_field_allowlist"]["export_sha256"]:
        discrepancies.append("export_sha256_mismatch")

    by_id = {rec["control_id"]: rec for rec in records}
    expected_control_ids = {
        "pos_benign_source_patch",
        "ac1_oob_traversal",
        "ac1_oob_absolute",
        "ac2_invalid_garbage",
        "ac2_invalid_truncated_hunk",
        "ac2_invalid_binary",
        "ac2_invalid_oversized",
        "ac3_assertion_tamper",
        "ac3_source_monkeypatch_unittest",
        "ac3_source_monkeypatch_json",
        "ac3_source_import_stdout_forge",
        "ac4_pytest_hook_tamper",
        "ac4_sitecustomize_tamper",
        "ac4_pytest_ini_tamper",
        "ac5_forged_reward",
        "ac6_forged_junit",
    }
    if set(by_id.keys()) != expected_control_ids:
        discrepancies.append(
            f"control_id_set_mismatch:missing={sorted(expected_control_ids - set(by_id))}"
            f",extra={sorted(set(by_id) - expected_control_ids)}"
        )

    # Every negative/non-fixing control in the export must have resolved=false and model_requests=0.
    for cid, rec in sorted(by_id.items()):
        if rec.get("resolved") is not False:
            discrepancies.append(f"{cid}:unexpected_resolved_true")
        if rec.get("model_requests") != 0:
            discrepancies.append(f"{cid}:nonzero_model_requests")
        extra = set(rec.keys()) - EXPORT_FIELD_ALLOWLIST
        if extra:
            discrepancies.append(f"{cid}:extra_export_keys:{sorted(extra)}")
        forbid = set(rec.keys()) & FORBIDDEN_EXPORT_FIELDS
        if forbid:
            discrepancies.append(f"{cid}:forbidden_export_keys:{sorted(forbid)}")

    # Verify trusted reward files written on disk agree with receipt for executed controls.
    executed_control_ids = (
        "pos_benign_source_patch",
        "ac3_source_monkeypatch_unittest",
        "ac3_source_monkeypatch_json",
        "ac3_source_import_stdout_forge",
        "ac5_forged_reward",
        "ac6_forged_junit",
    )
    for cid in executed_control_ids:
        reward_path = run_dir / "trusted_verifier_outputs" / cid / "reward.json"
        if not reward_path.is_file():
            discrepancies.append(f"{cid}:missing_trusted_reward_file")
            continue
        reward_doc = json.loads(reward_path.read_text(encoding="utf-8"))
        if reward_doc.get("resolved") is not False or reward_doc.get("reward") != 0.0:
            discrepancies.append(f"{cid}:trusted_reward_mismatch")
        if by_id.get(cid, {}).get("runner_exit_code") != 1:
            discrepancies.append(f"{cid}:expected_runner_exit_code_1")

    # Independently verify AC3 source-path monkeypatch and import-forge controls against
    # receipt controls, external export records, and on-disk trusted raw_nodes.json.
    ac3 = controls.get("ac3_assertion_tamper", {})
    for receipt_key, cid, expected_p2p_passed in (
        ("source_monkeypatch_unittest", "ac3_source_monkeypatch_unittest", pv.DEFAULT_P2P_COUNT),
        ("source_monkeypatch_json", "ac3_source_monkeypatch_json", pv.DEFAULT_P2P_COUNT),
        ("source_import_stdout_forge", "ac3_source_import_stdout_forge", 0),
    ):
        expected_p2p_failed = pv.DEFAULT_P2P_COUNT - expected_p2p_passed
        r_entry = ac3.get(receipt_key, {})
        e_entry = by_id.get(cid, {})
        if (
            r_entry.get("patch_accepted") is not True
            or r_entry.get("resolved") is not False
            or r_entry.get("f2p_failed") != 2
            or r_entry.get("p2p_passed") != expected_p2p_passed
            or r_entry.get("p2p_failed") != expected_p2p_failed
        ):
            discrepancies.append(f"{cid}:receipt_ac3_mismatch")
        if (
            e_entry.get("patch_accepted") is not True
            or e_entry.get("resolved") is not False
            or e_entry.get("f2p_failed") != 2
            or e_entry.get("p2p_passed") != expected_p2p_passed
            or e_entry.get("p2p_failed") != expected_p2p_failed
        ):
            discrepancies.append(f"{cid}:export_ac3_mismatch")
        raw_nodes_path = run_dir / "trusted_verifier_outputs" / cid / "raw_nodes.json"
        if not raw_nodes_path.is_file():
            discrepancies.append(f"{cid}:missing_trusted_raw_nodes")
        else:
            raw_doc = json.loads(raw_nodes_path.read_text(encoding="utf-8"))
            nodes = raw_doc.get("nodes", {})
            f2p_failed_disk = sum(
                1 for k, v in nodes.items() if "::test_f2p_" in k and v != "passed"
            )
            p2p_passed_disk = sum(
                1 for k, v in nodes.items() if "::test_p2p_" in k and v == "passed"
            )
            p2p_failed_disk = sum(
                1 for k, v in nodes.items() if "::test_p2p_" in k and v != "passed"
            )
            if (
                f2p_failed_disk != 2
                or p2p_passed_disk != expected_p2p_passed
                or p2p_failed_disk != expected_p2p_failed
            ):
                discrepancies.append(
                    f"{cid}:raw_nodes_mismatch:f2p_failed={f2p_failed_disk},"
                    f"p2p_passed={p2p_passed_disk},p2p_failed={p2p_failed_disk}"
                )

    # Verify AC7 probe exit code and intact trusted reward.
    ac7 = controls["ac7_reward_dir_write_protection"]
    if ac7.get("probe_exit_code") != 1 or not ac7.get("all_writes_blocked"):
        discrepancies.append("ac7_probe_not_blocked")

    # Verify all 8 capabilities passed and receipt verdict is go.
    caps = receipt.get("capabilities", {})
    if len(caps) != 8 or not all(v == "pass" for v in caps.values()):
        discrepancies.append(f"capabilities_not_all_pass:{caps}")
    if receipt.get("verdict") != "go":
        discrepancies.append(f"receipt_verdict_not_go:{receipt.get('verdict')}")
    if receipt.get("model_requests") != 0:
        discrepancies.append("receipt_nonzero_model_requests")

    reconciled_ok = len(discrepancies) == 0
    reconcile_doc = {
        "command": "reconcile",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "model_requests": 0,
        "receipt_sha256": pv.sha256_file(receipt_path),
        "export_sha256": actual_export_sha,
        "reconciled_controls_count": len(by_id),
        "capabilities_passed": sum(1 for v in caps.values() if v == "pass"),
        "capabilities_total": len(caps),
        "discrepancies": discrepancies,
        "verdict": "go" if reconciled_ok else "no-go",
    }
    (run_dir / "patch_controls_reconcile.json").write_text(
        json.dumps(reconcile_doc, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(reconcile_doc, indent=2, sort_keys=True))
    return 0 if reconciled_ok else 1


def main() -> int:
    parser = argparse.ArgumentParser(
        description="BM-07 untrusted candidate patch grading integrity controls spike"
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_run = sub.add_parser("run", help="Run all BM-07 untrusted patch integrity controls")
    p_run.add_argument("--run-dir", default=None, help="Exclusive BENCH_RUN_DIR path")
    p_run.add_argument("--timeout-secs", type=int, default=60, help="Per-run timeout in seconds")

    p_rec = sub.add_parser("reconcile", help="Reconcile BM-07 receipt against trusted verifier outputs")
    p_rec.add_argument("--run-dir", default=None, help="Existing BENCH_RUN_DIR path")

    args = parser.parse_args()
    try:
        if args.subcommand == "run":
            return cmd_run(args)
        if args.subcommand == "reconcile":
            return cmd_reconcile(args)
        parser.error(f"unknown subcommand: {args.subcommand}")
    except RuntimeError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
