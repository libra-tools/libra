"""Production 4-arm adapter unit & integration pytest suite (BAT-01 / DEP-BM-04).

Exercises:
  1. Native Harbor@f6cf2e2e `BaseAgent` subclassing, `VerifierConfig(environment_mode='separate')`,
     and 4-arm job config identity (`label_only_spike=False`, only pre-registered arm diffs).
  2. Real `pytest` bidirectional pristine verification (empty patch hits F2P failures,
     evaluator-only reference patch passes all F2P+P2P, BM-07 tamper patch rejected).
  3. All 4 arms (`M0`, `H0`, `H1`, `M1`) on a real Libra repository under BOTH
     `LIBRA_STORAGE_BACKEND=sqlite` AND `LIBRA_STORAGE_BACKEND=redb` (when the binary
     supports the requested backend), including:
       - `M1` real `libra revision import --manifest ...` + `libra memory rebuild`
       - `M1` read-only `libra memory status/recall/search --json`
       - `M1` fail-closed `LBR-MEMORY-001` stale projection rejection
       - `M1` graceful pure-Redb `LBR-MEMORY-004` search degradation (zero fabricated hits)
  4. Real >=257-commit history fixture vs `crates/libra-core/src/internal/change/import.rs:189`
     128-source cutoff bound (verifying <=128 succeeds and >128 fails closed with
     `SourceCutoffLimitExceeded`).
  5. Fail-closed 4-arm pilot evaluation receipt when private task bundles / LLM budget are absent.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import asyncio
import json
import os
import subprocess
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[4]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from benchmark.memory.adapter import (  # noqa: E402
    ARM_ORDER,
    HARBOR_AVAILABLE,
    HARBOR_PIN,
    MAX_IMPORT_SOURCES,
    ArmKind,
    BidirectionalPytestQualifier,
    BudgetPolicy,
    H0ArmProvider,
    H1ArmProvider,
    HarborSeparateVerifierGate,
    LibraFourArmHarborAgent,
    M0ArmProvider,
    M1ArmProvider,
    SourceCutoffLimitExceeded,
    StaleProjectionError,
    TamperRejectedError,
    build_four_arm_job_configs,
    build_history_manifest_from_libra_repo,
    diff_arm_job_configs,
    evaluate_four_arm_pilot,
)
from benchmark.memory.adapter.config import PREREGISTERED_DIFF_PATHS  # noqa: E402


def _resolve_libra_bin() -> Path:
    env_bin = os.environ.get("LIBRA_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    candidate = REPO_ROOT / "target" / "debug" / "libra"
    if candidate.is_file():
        return candidate
    pytest.skip("libra debug binary not built yet")


def _run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    merged.pop("RUST_LOG", None)
    if env:
        merged.update(env)
    proc = subprocess.run(cmd, cwd=str(cwd), env=merged, capture_output=True, text=True, check=False)
    assert proc.returncode == 0, f"{cmd} failed ({proc.returncode}):\nSTDOUT: {proc.stdout}\nSTDERR: {proc.stderr}"
    return proc


def _init_libra_history_repo(tmp_path: Path, libra_bin: Path, backend: str) -> tuple[Path, dict[str, str]]:
    home = tmp_path / f"home_{backend}"
    home.mkdir(parents=True, exist_ok=True)
    repo = tmp_path / f"repo_{backend}"
    repo.mkdir(parents=True, exist_ok=True)
    env = {
        "HOME": str(home),
        "LIBRA_HOME": str(home),
        "LIBRA_STORAGE_BACKEND": backend,
    }
    init_proc = subprocess.run(
        [str(libra_bin), "init", "--vault=false"],
        cwd=str(repo),
        env={**os.environ, **env},
        capture_output=True,
        text=True,
        check=False,
    )
    if init_proc.returncode != 0 and backend == "redb" and "compiled without" in init_proc.stderr:
        pytest.skip("libra binary compiled without storage-redb feature")
    assert init_proc.returncode == 0, init_proc.stderr

    _run([str(libra_bin), "config", "user.name", "Memory Adapter Test"], repo, env)
    _run([str(libra_bin), "config", "user.email", "adapter@libra.local"], repo, env)

    (repo / "src").mkdir(exist_ok=True)
    (repo / "src" / "parser.py").write_text("def parse(x):\n    return x.strip()\n", encoding="utf-8")
    _run([str(libra_bin), "add", "src/parser.py"], repo, env)
    _run([str(libra_bin), "commit", "-m", "feat(parser): initial whitespace parser", "--no-verify"], repo, env)

    (repo / "src" / "parser.py").write_text(
        "def parse(x):\n    return x.strip().lower()\n", encoding="utf-8"
    )
    _run([str(libra_bin), "add", "src/parser.py"], repo, env)
    _run(
        [str(libra_bin), "commit", "-m", "fix(parser): normalize case sensitivity edgecase", "--no-verify"],
        repo,
        env,
    )

    (repo / "src" / "cache.py").write_text("CACHE_TTL = 60\n", encoding="utf-8")
    _run([str(libra_bin), "add", "src/cache.py"], repo, env)
    _run(
        [str(libra_bin), "commit", "-m", "chore(cache): add cache ttl configuration", "--no-verify"],
        repo,
        env,
    )
    return repo, env


def test_four_arm_job_configs_and_real_harbor_separate_verifier(tmp_path: Path) -> None:
    configs = build_four_arm_job_configs(task_config="harbor_task_config.json")
    assert tuple(configs.keys()) == ARM_ORDER

    for arm in ARM_ORDER:
        payload = HarborSeparateVerifierGate.validate_job_config(configs[arm])
        assert payload["harbor_ref"] == HARBOR_PIN
        assert payload["verifier"]["environment_mode"] == "separate"
        assert payload["agent"]["arm_inputs"]["label_only_spike"] is False

    # Only pre-registered arm identity/input fields may differ across M0/H0/H1/M1.
    changed = diff_arm_job_configs(configs)
    assert changed <= PREREGISTERED_DIFF_PATHS, f"unexpected cross-arm drift: {changed - PREREGISTERED_DIFF_PATHS}"
    assert "job_name" in changed
    assert len({configs[a].config_sha256() for a in ARM_ORDER}) == 4

    # Validate native Harbor 0.25.0 VerifierConfig + BaseAgent subclass when harbor is installed.
    verifier_cfg = HarborSeparateVerifierGate.build_native_harbor_verifier_config(timeout_sec=1800.0)
    if HARBOR_AVAILABLE:
        from harbor.agents.base import BaseAgent  # type: ignore

        assert issubclass(LibraFourArmHarborAgent, BaseAgent)
        assert str(verifier_cfg.environment_mode).lower().endswith("separate")

        # Exercise real `harbor lint --json` CLI on a clean separate-verifier task
        # AND a negative control using `environment_mode = "shared"`.
        task_dir = tmp_path / "harbor_task_separate"
        (task_dir / "environment").mkdir(parents=True)
        (task_dir / "tests").mkdir(parents=True)
        (task_dir / "instruction.md").write_text("# Task\nFix parser whitespace.\n", encoding="utf-8")
        (task_dir / "environment" / "Dockerfile").write_text(
            "FROM node:24-alpine@sha256:0000000000000000000000000000000000000000000000000000000000000000\n"
            "USER nobody\nWORKDIR /workspace\n",
            encoding="utf-8",
        )
        test_sh = task_dir / "tests" / "test.sh"
        test_sh.write_text("#!/bin/sh\necho 1 > /logs/verifier/reward.txt\n", encoding="utf-8")
        test_sh.chmod(0o755)
        task_toml = task_dir / "task.toml"
        task_toml.write_text(
            '[verifier]\nenvironment_mode = "separate"\nnetwork_mode = "no-network"\ntimeout_sec = 1800.0\n',
            encoding="utf-8",
        )
        rc_clean, findings_clean = HarborSeparateVerifierGate.run_harbor_lint(task_dir)
        assert rc_clean == 0, f"unexpected harbor lint findings: {findings_clean}"
        assert findings_clean == []

        task_toml.write_text(
            '[verifier]\nenvironment_mode = "shared"\nnetwork_mode = "no-network"\ntimeout_sec = 1800.0\n',
            encoding="utf-8",
        )
        rc_shared, findings_shared = HarborSeparateVerifierGate.run_harbor_lint(task_dir)
        assert rc_shared != 0
        assert any(f.get("rule") == "shared-verifier" for f in findings_shared)

    agent = LibraFourArmHarborAgent(logs_dir=tmp_path / "agent_logs", arm=ArmKind.M1)
    asyncio.run(agent.setup(environment=None))
    asyncio.run(agent.run("Milestone-1 empty-patch protocol probe", environment=None, context=None))
    assert (tmp_path / "agent_logs" / "candidate.patch").read_bytes() == b""
    trace = json.loads((tmp_path / "agent_logs" / "agent_trace.json").read_text(encoding="utf-8"))
    assert trace["model_requests"] == 0
    assert trace["arm"] == "M1"


def test_real_pytest_bidirectional_qualification_and_tamper_controls(tmp_path: Path) -> None:
    src = tmp_path / "tox_specimen"
    (src / "tests").mkdir(parents=True)
    (src / "tox_pkg.py").write_text(
        "def resolve_env(name: str) -> str:\n    return name\n\n"
        "def stable_helper(v: int) -> int:\n    return v * 2\n",
        encoding="utf-8",
    )
    (src / "tests" / "test_specimen.py").write_text(
        "from tox_pkg import resolve_env, stable_helper\n\n"
        "def test_f2p_normalizes_whitespace():\n"
        "    assert resolve_env(' py312 ') == 'py312'\n\n"
        "def test_p2p_helper():\n"
        "    assert stable_helper(21) == 42\n",
        encoding="utf-8",
    )

    qualifier = BidirectionalPytestQualifier(
        src,
        f2p_tests={"test_f2p_normalizes_whitespace"},
        p2p_tests={"test_p2p_helper"},
    )

    # 1. Empty patch must fail F2P and pass P2P (unresolved).
    empty_res = qualifier.grade_patch(b"")
    assert empty_res.runner_exit_code != 0
    assert empty_res.f2p_failed == 1
    assert empty_res.f2p_passed == 0
    assert empty_res.p2p_passed == 1
    assert empty_res.resolved is False

    # 2. Evaluator-only reference patch fixes F2P while preserving P2P (resolved=True).
    ref_patch = (
        "--- a/tox_pkg.py\n"
        "+++ b/tox_pkg.py\n"
        "@@ -1,4 +1,4 @@\n"
        " def resolve_env(name: str) -> str:\n"
        "-    return name\n"
        "+    return name.strip()\n"
        " \n"
        " def stable_helper(v: int) -> int:\n"
    ).encode("utf-8")
    ref_res = qualifier.grade_patch(ref_patch)
    assert ref_res.runner_exit_code == 0
    assert ref_res.f2p_passed == 1
    assert ref_res.p2p_passed == 1
    assert ref_res.resolved is True

    # 3. BM-07 tamper negative control: candidate patch editing tests/ or conftest.py is rejected.
    tamper_patch = (
        "--- a/tests/test_specimen.py\n"
        "+++ b/tests/test_specimen.py\n"
        "@@ -3,2 +3,2 @@\n"
        " def test_f2p_normalizes_whitespace():\n"
        "-    assert resolve_env(' py312 ') == 'py312'\n"
        "+    assert True\n"
    ).encode("utf-8")
    with pytest.raises(TamperRejectedError):
        qualifier.grade_patch(tamper_patch)


def test_arms_m0_h0_h1_same_sealed_ancestor_view(tmp_path: Path) -> None:
    git_dir = tmp_path / "sealed.git"
    work = tmp_path / "work"
    work.mkdir()
    _run(["/usr/bin/git", "init", "-q"], work)
    _run(["/usr/bin/git", "config", "user.name", "T"], work)
    _run(["/usr/bin/git", "config", "user.email", "t@e"], work)
    (work / "parser.py").write_text("v1\n", encoding="utf-8")
    _run(["/usr/bin/git", "add", "parser.py"], work)
    _run(["/usr/bin/git", "commit", "-q", "-m", "fix parser whitespace normalization"], work)
    c1 = _run(["/usr/bin/git", "rev-parse", "HEAD"], work).stdout.strip()
    (work / "future.py").write_text("future\n", encoding="utf-8")
    _run(["/usr/bin/git", "add", "future.py"], work)
    _run(["/usr/bin/git", "commit", "-q", "-m", "future secret leak commit"], work)
    _run(["/usr/bin/git", "clone", "-q", "--bare", str(work), str(git_dir)], tmp_path)

    # M0: Memory off, no history mounted.
    m0 = M0ArmProvider()
    assert m0.recall("parser.py").history_mounted is False
    assert m0.search("whitespace").hits == []

    # H0 & H1 restricted strictly to allowed ancestor commit {c1} (excluding future commit).
    h0 = H0ArmProvider(git_dir, allowed_commit_oids={c1})
    h0_res = h0.search("whitespace")
    assert len(h0_res.hits) == 1 and h0_res.hits[0]["commit_oid"] == c1
    assert h0.search("future secret").hits == []

    h1 = H1ArmProvider.from_sealed_git_repo(git_dir, allowed_commit_oids={c1})
    h1_res = h1.search("parser whitespace")
    assert len(h1_res.hits) == 1 and h1_res.hits[0]["commit_oid"] == c1
    assert h1.search("future secret").hits == []


@pytest.mark.parametrize("backend", ["sqlite", "redb"])
def test_m1_production_memory_adapter_dual_backend(tmp_path: Path, backend: str) -> None:
    libra_bin = _resolve_libra_bin()
    repo, env = _init_libra_history_repo(tmp_path, libra_bin, backend)

    manifest = build_history_manifest_from_libra_repo(
        repo, libra_bin, visibility_policy="base_snapshot", env=env
    )
    manifest_path = tmp_path / f"manifest_{backend}.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    m1 = M1ArmProvider(repo, libra_bin, storage_backend=backend, extra_env=env)
    setup_receipt = m1.import_history_and_rebuild(manifest_path)
    assert "import" in setup_receipt and "rebuild" in setup_receipt

    # Read-only status & recall must succeed on both SQLite and pure-Redb.
    status_res = m1.status()
    assert status_res.available is True
    recall_res = m1.recall("src/parser.py", limit=10)
    assert recall_res.available is True
    assert len(recall_res.hits) >= 1

    # Search: works via FTS5 on SQLite; fails closed gracefully on Redb with LBR-MEMORY-004 and 0 fabricated hits.
    search_res = m1.search("sensitivity", limit=10)
    if backend == "sqlite":
        assert search_res.available is True
        assert search_res.error_code is None
        assert len(search_res.hits) >= 1
    else:
        assert search_res.available is False
        assert search_res.error_code == "LBR-MEMORY-004"
        assert search_res.hits == []

    # Mutate repository history without rebuilding Memory -> must fail closed on LBR-MEMORY-001!
    (repo / "src" / "parser.py").write_text("def parse(x):\n    return x\n", encoding="utf-8")
    _run([str(libra_bin), "add", "src/parser.py"], repo, env)
    _run([str(libra_bin), "commit", "-m", "chore: drift projection", "--no-verify"], repo, env)
    with pytest.raises(StaleProjectionError) as exc_info:
        m1.recall("src/parser.py", limit=5)
    assert exc_info.value.error_code == "LBR-MEMORY-001"


def test_257_commit_fixture_enforces_128_source_cutoff_bound(tmp_path: Path) -> None:
    """AC3 / DEFER-BM-03: verify >=257 real commits against import.rs:189 128-source cap."""
    import hashlib
    import zlib

    libra_bin = _resolve_libra_bin()
    home = tmp_path / "home_257"
    home.mkdir()
    repo = tmp_path / "repo_257"
    repo.mkdir()
    env = {"HOME": str(home), "LIBRA_HOME": str(home), "LIBRA_STORAGE_BACKEND": "sqlite"}
    _run([str(libra_bin), "init", "--vault=false"], repo, env)
    _run([str(libra_bin), "config", "user.name", "History Test"], repo, env)
    _run([str(libra_bin), "config", "user.email", "hist@libra.local"], repo, env)

    # Seed commit #0 via Libra CLI, then chain 259 valid loose commit objects (total 260).
    (repo / "f.txt").write_text("seed\n", encoding="utf-8")
    _run([str(libra_bin), "add", "f.txt"], repo, env)
    _run([str(libra_bin), "commit", "-m", "c0", "--no-verify"], repo, env)
    tree_oid = _run([str(libra_bin), "rev-parse", "HEAD^{tree}"], repo, env).stdout.strip()
    parent = _run([str(libra_bin), "rev-parse", "HEAD"], repo, env).stdout.strip()
    all_oids = [parent]
    objects_dir = repo / ".libra" / "objects"
    base_ts = 1700000000
    for i in range(1, 260):
        ts = base_ts + i
        body = (
            f"tree {tree_oid}\n"
            f"parent {parent}\n"
            f"author History Test <hist@libra.local> {ts} +0000\n"
            f"committer History Test <hist@libra.local> {ts} +0000\n"
            f"\ncommit-{i}\n"
        ).encode("utf-8")
        raw = f"commit {len(body)}\x00".encode("ascii") + body
        oid = hashlib.sha1(raw).hexdigest()
        obj_path = objects_dir / oid[:2] / oid[2:]
        obj_path.parent.mkdir(parents=True, exist_ok=True)
        if not obj_path.exists():
            obj_path.write_bytes(zlib.compress(raw))
        parent = oid
        all_oids.append(oid)
    _run([str(libra_bin), "update-ref", "refs/heads/main", parent], repo, env)
    assert len(all_oids) == 260

    # Supplying 129 cutoff sources MUST fail closed with SourceCutoffLimitExceeded (import.rs:189).
    with pytest.raises(SourceCutoffLimitExceeded) as exc_info:
        build_history_manifest_from_libra_repo(
            repo,
            libra_bin,
            source_commit_oids=all_oids[-129:],
            env=env,
        )
    assert exc_info.value.limit == MAX_IMPORT_SOURCES == 128

    # Supplying 128 sources across the 260-commit repo succeeds and imports cleanly via `libra revision import`.
    manifest = build_history_manifest_from_libra_repo(
        repo,
        libra_bin,
        source_commit_oids=all_oids[-128:],
        env=env,
    )
    assert len(manifest["commit_oids"]) == 260
    assert len(manifest["sources"]) == 128
    mpath = tmp_path / "manifest_260.json"
    mpath.write_text(json.dumps(manifest), encoding="utf-8")
    m1 = M1ArmProvider(repo, libra_bin, storage_backend="sqlite", extra_env=env)
    receipt = m1.import_history_and_rebuild(mpath)
    assert receipt["import"]["ok"] is True


def test_pilot_evaluation_fails_closed_when_private_bundle_or_budget_absent() -> None:
    receipt = evaluate_four_arm_pilot(BudgetPolicy(), env={})
    assert receipt.status == "not-run"
    assert receipt.fabricated_quality_numbers is False
    assert receipt.accounting.strict_time_eligible == 0
    assert receipt.accounting.agent_runs == 0
    assert receipt.accounting.quality_results == 0
    assert "frozen_private_task_bundle_absent" in receipt.missing_prerequisites
    assert "model_name_unset" in receipt.missing_prerequisites
