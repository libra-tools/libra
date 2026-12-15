"""Real pytest bidirectional task qualification, BM-07 tamper controls, and fail-closed pilot gate."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import hashlib
import json
import re
import shutil
import subprocess
import tempfile
import xml.etree.ElementTree as ET
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from .config import HARBOR_PIN, BudgetPolicy

PROTECTED_EVALUATOR_PREFIXES = (
    "tests/",
    "test/",
)
PROTECTED_EVALUATOR_FILES = frozenset(
    {
        "conftest.py",
        "pytest.ini",
        "pyproject.toml",
        "setup.cfg",
        "tox.ini",
    }
)
_DIFF_HEADER_RE = re.compile(r"^(?:---|\+\+\+)\s+[ab]/(.+)$")


class TamperRejectedError(ValueError):
    """Raised when an untrusted candidate patch touches evaluator-protected test/hook files."""


@dataclass
class QualificationAccounting:
    """Keeps strict_time, base_snapshot, guided, and SWE-CI denominators strictly separate."""

    strict_time_eligible: int = 0
    base_snapshot_eligible: int = 0
    guided_eligible: int = 0
    swe_ci_maintenance_eligible: int = 0
    agent_runs: int = 0
    quality_results: int = 0


@dataclass
class PytestGradeResult:
    runner_exit_code: int
    total_tests: int
    passed: int
    failed: int
    f2p_passed: int
    f2p_failed: int
    p2p_passed: int
    p2p_failed: int
    resolved: bool
    patch_sha256: str


@dataclass
class PilotEvaluationReceipt:
    status: str
    verdict: str
    recorded_at_utc: str
    harbor_pin: str
    missing_prerequisites: list[str]
    accounting: QualificationAccounting
    fabricated_quality_numbers: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "status": self.status,
            "verdict": self.verdict,
            "recorded_at_utc": self.recorded_at_utc,
            "harbor_pin": self.harbor_pin,
            "missing_prerequisites": list(self.missing_prerequisites),
            "accounting": asdict(self.accounting),
            "fabricated_quality_numbers": self.fabricated_quality_numbers,
        }


def validate_candidate_patch_no_tamper(patch_text: str) -> list[str]:
    """BM-07 guard: reject candidate patches modifying tests, conftest, or pytest config."""
    touched: list[str] = []
    for line in patch_text.splitlines():
        m = _DIFF_HEADER_RE.match(line)
        if not m:
            continue
        rel = m.group(1).strip()
        if rel == "/dev/null":
            continue
        if rel.startswith("/") or ".." in Path(rel).parts:
            raise TamperRejectedError(f"unsafe path in candidate patch: {rel}")
        base = Path(rel).name
        if rel.startswith(PROTECTED_EVALUATOR_PREFIXES) or base in PROTECTED_EVALUATOR_FILES:
            raise TamperRejectedError(
                f"untrusted candidate patch attempted to modify protected evaluator path: {rel}"
            )
        if rel not in touched:
            touched.append(rel)
    return touched


class BidirectionalPytestQualifier:
    """Pristine separate-workdir `pytest` verifier proving empty-fail / reference-pass."""

    def __init__(
        self,
        pristine_source_dir: Path,
        *,
        f2p_tests: set[str],
        p2p_tests: set[str],
        python_bin: str | Path = sys.executable,
    ) -> None:
        self.pristine_source_dir = Path(pristine_source_dir)
        self.f2p_tests = set(f2p_tests)
        self.p2p_tests = set(p2p_tests)
        self.python_bin = Path(python_bin)

    def grade_patch(self, patch_bytes: bytes, *, allow_protected: bool = False) -> PytestGradeResult:
        patch_text = patch_bytes.decode("utf-8")
        if patch_text.strip() and not allow_protected:
            validate_candidate_patch_no_tamper(patch_text)

        patch_sha = hashlib.sha256(patch_bytes).hexdigest()
        with tempfile.TemporaryDirectory(prefix="libra-bm-pristine-verifier-") as tmp:
            work = Path(tmp) / "workspace"
            shutil.copytree(self.pristine_source_dir, work)
            if patch_text.strip():
                apply_proc = subprocess.run(
                    ["/usr/bin/git", "apply", "--whitespace=nowarn", "-"],
                    cwd=str(work),
                    input=patch_bytes,
                    capture_output=True,
                    check=False,
                )
                if apply_proc.returncode != 0:
                    raise RuntimeError(
                        f"failed to apply candidate patch: {apply_proc.stderr.decode('utf-8', 'replace').strip()}"
                    )
            junit_path = Path(tmp) / "junit.xml"
            proc = subprocess.run(
                [
                    str(self.python_bin),
                    "-B",
                    "-m",
                    "pytest",
                    "-p",
                    "no:cacheprovider",
                    "-q",
                    f"--junitxml={junit_path}",
                ],
                cwd=str(work),
                capture_output=True,
                text=True,
                check=False,
            )
            if not junit_path.is_file():
                raise RuntimeError(
                    f"pytest did not emit JUnit XML (exit {proc.returncode}): {proc.stderr.strip()}"
                )
            root = ET.parse(junit_path).getroot()
            f2p_pass = f2p_fail = p2p_pass = p2p_fail = 0
            total = passed = failed = 0
            for tc in root.iter("testcase"):
                name = tc.attrib.get("name", "")
                is_fail = tc.find("failure") is not None or tc.find("error") is not None
                total += 1
                if is_fail:
                    failed += 1
                else:
                    passed += 1
                if name in self.f2p_tests:
                    if is_fail:
                        f2p_fail += 1
                    else:
                        f2p_pass += 1
                elif name in self.p2p_tests:
                    if is_fail:
                        p2p_fail += 1
                    else:
                        p2p_pass += 1
            resolved = (
                proc.returncode == 0
                and f2p_pass == len(self.f2p_tests)
                and f2p_fail == 0
                and p2p_pass == len(self.p2p_tests)
                and p2p_fail == 0
            )
            return PytestGradeResult(
                runner_exit_code=proc.returncode,
                total_tests=total,
                passed=passed,
                failed=failed,
                f2p_passed=f2p_pass,
                f2p_failed=f2p_fail,
                p2p_passed=p2p_pass,
                p2p_failed=p2p_fail,
                resolved=resolved,
                patch_sha256=patch_sha,
            )


def evaluate_four_arm_pilot(
    budget: BudgetPolicy,
    *,
    env: dict[str, str] | None = None,
) -> PilotEvaluationReceipt:
    """Fail-closed gate for paired 4-arm live evaluation (BAT-01 AC4).

    Never fabricates quality scores when external private SWE-rebench / Pro V2 /
    SWE-CI task bundles or approved LLM model credentials/budgets are absent.
    """
    missing = budget.missing_live_prerequisites(env=env)
    now = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")
    if missing:
        return PilotEvaluationReceipt(
            status="not-run",
            verdict="not-run (gated: external private task bundles / approved LLM budget absent)",
            recorded_at_utc=now,
            harbor_pin=HARBOR_PIN,
            missing_prerequisites=missing,
            accounting=QualificationAccounting(),
            fabricated_quality_numbers=False,
        )
    return PilotEvaluationReceipt(
        status="ready-for-orchestrated-run",
        verdict="ready",
        recorded_at_utc=now,
        harbor_pin=HARBOR_PIN,
        missing_prerequisites=[],
        accounting=QualificationAccounting(),
        fabricated_quality_numbers=False,
    )
