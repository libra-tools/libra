"""Pytest unit tests for benchmark/sqr04_storage_benchmark.py (SQR-04).

Covers CLI parsing and validation, GC-14 isolated environment construction,
percentile / lock-retry semantics, JSON report schema validation (positive and
negative controls), and `--self-test` / mock end-to-end CLI behavior.
"""

from __future__ import annotations

import copy
import importlib.util
import json
import math
import os
import subprocess
import sys
import time
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
BENCH_SCRIPT = REPO_ROOT / "benchmark" / "sqr04_storage_benchmark.py"


def _load_bench_module():
    spec = importlib.util.spec_from_file_location("sqr04_storage_benchmark", str(BENCH_SCRIPT))
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    # Register before exec_module so dataclass string annotations resolve module globals.
    sys.modules[spec.name] = module
    try:
        spec.loader.exec_module(module)
    except Exception:
        sys.modules.pop(spec.name, None)
        raise
    return module


bench = _load_bench_module()


def _parse_config(argv):
    parser = bench.build_arg_parser()
    return bench.config_from_args(parser.parse_args(argv), parser)


# ---------------------------------------------------------------------------
# CLI parsing
# ---------------------------------------------------------------------------


def test_cli_parses_all_documented_options(tmp_path):
    out = tmp_path / "nested" / "report.json"
    cfg = _parse_config(
        [
            "--redb-bin", str(SCRIPT_OR_FAKE(tmp_path / "redb-bin")),
            "--sqlite-bin", str(SCRIPT_OR_FAKE(tmp_path / "sqlite-bin")),
            "--scenarios", "init", "burst,worktree",
            "--concurrency", "8",
            "--iterations", "24",
            "--output", str(out),
            "--timeout-secs", "45.5",
            "--capacity-tiers", "100,1000,100000",
        ]
    )
    assert cfg.scenarios == ["init", "burst", "worktree"]
    assert cfg.concurrency == 8
    assert cfg.iterations == 24
    assert cfg.output == str(out)
    assert cfg.timeout_secs == pytest.approx(45.5)
    assert cfg.capacity_tiers == [100, 1000, 100000]
    assert cfg.mode == "frozen-baseline"
    assert cfg.seed == bench.DEFAULT_SEED == 20261227


def SCRIPT_OR_FAKE(path: Path) -> Path:
    path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    return path


def test_scenarios_support_comma_space_all_and_canonical_order():
    assert bench.parse_scenarios(["burst,init", "init"]) == ["init", "burst"]
    assert bench.parse_scenarios(["capacity", "worktree"]) == ["worktree", "capacity"]
    assert bench.parse_scenarios(["all"]) == list(bench.SCENARIO_NAMES)
    with pytest.raises(ValueError):
        bench.parse_scenarios(["init", "bogus-scenario"])
    with pytest.raises(ValueError):
        bench.parse_scenarios(["", " , "])


def test_capacity_tiers_parse_and_validate():
    assert bench.parse_capacity_tiers("100000,1000,1000, 50") == [50, 1000, 100000]
    for bad in ("0", "-5", "abc", "10,,bad", " , "):
        with pytest.raises(ValueError):
            bench.parse_capacity_tiers(bad)


@pytest.mark.parametrize(
    "extra",
    [
        ["--concurrency", "0"],
        ["--concurrency", "-2"],
        ["--iterations", "0"],
        ["--timeout-secs", "0"],
        ["--worktrees", "-1"],
        ["--scenarios", "unknown"],
        ["--capacity-tiers", "0"],
    ],
)
def test_invalid_cli_values_raise_system_exit(extra):
    parser = bench.build_arg_parser()
    args = parser.parse_args(
        ["--redb-bin", "/x/libra", "--sqlite-bin", "/y/libra"] + extra
    )
    with pytest.raises(SystemExit):
        bench.config_from_args(args, parser)


def test_bins_required_unless_self_test():
    parser = bench.build_arg_parser()
    with pytest.raises(SystemExit):
        bench.config_from_args(parser.parse_args(["--redb-bin", "/x"]), parser)
    with pytest.raises(SystemExit):
        bench.config_from_args(parser.parse_args([]), parser)
    cfg = bench.config_from_args(parser.parse_args(["--self-test"]), parser)
    assert cfg.mode == "self-test"


def test_quick_mode_reduces_scale_without_hiding_explicit_tiers():
    parser = bench.build_arg_parser()
    cfg = bench.config_from_args(
        parser.parse_args(
            ["--quick", "--redb-bin", "/x", "--sqlite-bin", "/y"]
        ),
        parser,
    )
    assert cfg.quick and cfg.mode == "frozen-baseline"
    assert cfg.concurrency == 2
    assert cfg.iterations <= 3
    assert cfg.capacity_tiers == [16, 32]
    assert cfg.worktrees == 2

    custom = bench.config_from_args(
        parser.parse_args(
            [
                "--quick",
                "--redb-bin", "/x",
                "--sqlite-bin", "/y",
                "--concurrency", "1",
                "--capacity-tiers", "1000000,1000,100",
            ]
        ),
        parser,
    )
    assert custom.concurrency == 1
    assert custom.capacity_tiers == [100, 1000, 1000000]


# ---------------------------------------------------------------------------
# GC-14 isolated env construction
# ---------------------------------------------------------------------------


def test_gc14_env_isolated_per_scenario_and_host_clean(monkeypatch, tmp_path):
    monkeypatch.setenv("HOME", "/host/should/not/be/used")
    monkeypatch.setenv("LIBRA_CONFIG_GLOBAL_DB", "/host/config.db")
    monkeypatch.setenv("LIBRA_STORAGE_BACKEND", "sqlite")
    monkeypatch.setenv("LIBRA_STORAGE_TYPE", "s3")
    monkeypatch.setenv("GIT_DIR", "/host/git")
    monkeypatch.setenv("RUST_LOG", "trace")

    root_a = tmp_path / "redb" / "init"
    root_b = tmp_path / "sqlite" / "init"
    env_a = bench.make_gc14_env(root_a, backend="redb")
    env_b = bench.make_gc14_env(root_b, backend="sqlite")

    keys = (
        "HOME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "LIBRA_CONFIG_GLOBAL_DB",
        "LIBRA_CONFIG_SYSTEM_DB",
    )
    for key in keys:
        assert env_a[key] != env_b[key], "scenario envs must not share %s" % key
        assert str(root_a) in env_a[key]
        assert str(root_b) in env_b[key]
        assert "/host" not in env_a[key] and "/host" not in env_b[key]
    for env in (env_a, env_b):
        assert Path(env["HOME"]).is_dir()
        assert Path(env["TMPDIR"]).is_dir()
        assert Path(env["XDG_CONFIG_HOME"]).is_dir()
        assert Path(env["XDG_CACHE_HOME"]).is_dir()
        assert Path(env["LIBRA_CONFIG_GLOBAL_DB"]).parent.is_dir()
        assert Path(env["LIBRA_CONFIG_SYSTEM_DB"]).parent.is_dir()
        assert env["LIBRA_CONFIG_GLOBAL_DB"].endswith("global-config/config.db")
        assert env["LIBRA_CONFIG_SYSTEM_DB"].endswith("system-config/config.db")
        assert "LIBRA_STORAGE_TYPE" not in env
        assert "GIT_DIR" not in env
        assert "RUST_LOG" not in env
        assert "PATH" in env
    assert env_a["LIBRA_STORAGE_BACKEND"] == "redb"
    assert env_b["LIBRA_STORAGE_BACKEND"] == "sqlite"

    # Two scenarios for the SAME backend must also have disjoint HOME/config DBs.
    env_c = bench.make_gc14_env(tmp_path / "redb" / "burst", backend="redb")
    assert env_c["HOME"] != env_a["HOME"]
    assert env_c["LIBRA_CONFIG_GLOBAL_DB"] != env_a["LIBRA_CONFIG_GLOBAL_DB"]


def test_gc14_env_backend_validation(tmp_path):
    with pytest.raises(ValueError):
        bench.make_gc14_env(tmp_path, backend="mongo")
    no_backend = bench.make_gc14_env(tmp_path / "plain", backend=None)
    assert "LIBRA_STORAGE_BACKEND" not in no_backend


# ---------------------------------------------------------------------------
# Percentiles, lock classification, and bounded retry
# ---------------------------------------------------------------------------


def test_latency_stats_nearest_rank_and_invalid_inputs():
    stats = bench.latency_stats([40.0, 10.0, 30.0, 20.0])
    assert stats["count"] == 4
    assert stats["min"] == 10.0
    assert stats["p50"] == 20.0
    assert stats["p95"] == 40.0
    assert stats["max"] == 40.0

    hundred = bench.latency_stats([float(i) for i in range(100, 0, -1)])
    # ceil(0.50*100)=50 -> 50; ceil(0.95*100)=95 -> 95; ceil(0.99*100)=99 -> 99.
    assert (hundred["p50"], hundred["p95"], hundred["p99"], hundred["max"]) == (
        50.0,
        95.0,
        99.0,
        100.0,
    )

    single = bench.latency_stats([7.25])
    assert single["p50"] == single["p95"] == single["max"] == 7.25
    empty = bench.latency_stats([])
    assert empty["count"] == 0 and empty["p50"] is None and empty["max"] is None

    for bad in ([float("nan")], [float("inf")], [-1.0]):
        with pytest.raises(ValueError):
            bench.latency_stats(bad)


def test_is_lock_error_classification():
    assert bench.is_lock_error(128, "fatal: ... Error-Code: LBR-CONFLICT-002")
    assert bench.is_lock_error(128, '{"error_code":"LBR-CONFLICT-002"}')
    assert bench.is_lock_error(1, "Error: database is locked")
    assert bench.is_lock_error(1, "SQLITE_BUSY")
    assert not bench.is_lock_error(0, "LBR-CONFLICT-002")  # exit 0 is success
    assert not bench.is_lock_error(129, "LBR-CLI-003 invalid arguments")
    assert not bench.is_lock_error(1, "nothing to commit, working tree clean")


def _fake_cli_result(returncode, stderr="", elapsed=1.0):
    return bench.CliResult(
        returncode=returncode,
        stdout="ok" if returncode == 0 else "",
        stderr=stderr,
        elapsed_ms=elapsed,
        timed_out=False,
        total_ms=elapsed,
    )


def test_retry_wrapper_retries_lock_conflicts_only(monkeypatch):
    seq = [
        _fake_cli_result(128, "fatal: Error-Code: LBR-CONFLICT-002"),
        _fake_cli_result(128, "operation scope lease is already held"),
        _fake_cli_result(0, ""),
    ]
    calls = []

    def fake_once(bin_path, args, cwd, env, timeout_secs, input_text=None, control=None):
        calls.append(list(args))
        return seq.pop(0)

    monkeypatch.setattr(bench, "run_cli_once", fake_once)
    monkeypatch.setattr(bench.time, "sleep", lambda s: None)
    res = bench.run_cli_with_retry("/fake/libra", ["branch", "x"], "/tmp", {}, 5.0)
    assert res.ok and res.attempts == 3 and res.lock_conflicts == 2 and res.retries == 2
    assert len(calls) == 3

    # Non-lock errors must NOT be retried.
    nonlock_calls = []

    def fail_cli(*args, **kwargs):
        nonlock_calls.append(1)
        return _fake_cli_result(129, "Error-Code: LBR-CLI-003")

    monkeypatch.setattr(bench, "run_cli_once", fail_cli)
    res2 = bench.run_cli_with_retry("/fake/libra", ["branch", "x"], "/tmp", {}, 5.0)
    assert not res2.ok and res2.attempts == 1 and res2.lock_conflicts == 0
    assert len(nonlock_calls) == 1


# ---------------------------------------------------------------------------
# JSON report schema validation
# ---------------------------------------------------------------------------


@pytest.fixture(scope="module")
def mock_report():
    report, failures = bench.run_self_test()
    assert failures == [], "self-test internal failures: %r" % (failures,)
    assert report["valid"] is True
    return report


def test_self_test_report_passes_schema_and_has_expected_shape(mock_report):
    assert bench.validate_report(mock_report) == []
    assert mock_report["schema"] == "sqr04-storage-baseline/v1"
    assert mock_report["schema_version"] == 1
    assert mock_report["task"] == "SQR-04"
    assert mock_report["mode"] == "self-test"
    assert mock_report["seed"] == 20261227
    assert mock_report["integrity"]["all_passed"] is True

    for backend in ("redb", "sqlite"):
        sc_map = mock_report["backends"][backend]["scenarios"]
        assert set(sc_map.keys()) == set(bench.SCENARIO_NAMES)
        # Per-scenario GC-14 cold/warm records and p50/p95/max stats present.
        for sc in bench.SCENARIO_NAMES:
            assert isinstance(sc_map[sc]["checks"], dict)
            assert all(isinstance(v, bool) for v in sc_map[sc]["checks"].values())
        init_stats = sc_map["init"]["rounds"]["cold"]["latency_ms"]
        assert all(init_stats[k] is not None for k in ("p50", "p95", "max"))

    redb_fp = mock_report["backends"]["redb"]["scenarios"]["init"]["footprint"]
    sqlite_fp = mock_report["backends"]["sqlite"]["scenarios"]["init"]["footprint"]
    assert redb_fp["redb_dir_bytes"] > 0 and redb_fp["libra_db_bytes"] == 0
    assert sqlite_fp["libra_db_bytes"] > 0 and sqlite_fp["redb_dir_bytes"] == 0
    assert "thresholds" in mock_report and mock_report["thresholds"]["p95_ratio_max"] == 1.20


@pytest.mark.parametrize(
    "mutator,fragment",
    [
        (lambda r: r.update({"schema": "wrong"}), "schema"),
        (lambda r: r.update({"seed": True}), "seed"),
        (lambda r: r["inputs"].update({"concurrency": 0}), "concurrency"),
        (lambda r: r["inputs"].update({"iterations": 1.5}), "iterations"),
        (lambda r: r["thresholds"].update({"p95_ratio_max": float("nan")}), "p95_ratio_max"),
        (lambda r: r["thresholds"].update({"performance_budget_met": "yes"}), "performance_budget_met"),
        (lambda r: r["backends"].pop("sqlite"), "backends"),
        (lambda r: r["backends"]["redb"]["scenarios"].pop("capacity"), "capacity"),
        (
            lambda r: r["backends"]["sqlite"]["scenarios"]["init"]["footprint"].update(
                {"libra_db_bytes": -10}
            ),
            "libra_db_bytes",
        ),
        (
            lambda r: r["backends"]["redb"]["scenarios"]["init"]["rounds"]["cold"]["latency_ms"].update(
                {"p95": None}
            ),
            "p95",
        ),
        (
            lambda r: r["backends"]["redb"]["scenarios"]["capacity"]["tiers"][0].update(
                {"actual_refs": True}
            ),
            "actual_refs",
        ),
        (
            lambda r: r["backends"]["redb"]["scenarios"]["worktree"].update(
                {"footprint_after_bytes": "big"}
            ),
            "footprint_after_bytes",
        ),
        (lambda r: r["integrity"].update({"all_passed": "false"}), "all_passed"),
    ],
)
def test_schema_validator_rejects_corrupt_variants(mock_report, mutator, fragment):
    mutated = copy.deepcopy(mock_report)
    mutator(mutated)
    errors = bench.validate_report(mutated)
    assert errors, "expected validator to reject mutated field %s" % fragment
    assert any(fragment in err for err in errors)


def test_json_serialization_rejects_nan_or_inf(mock_report):
    # The harness writes with allow_nan=False so reports never contain non-JSON numbers.
    text = json.dumps(mock_report, sort_keys=True, allow_nan=False)
    loaded = json.loads(text)
    assert bench.validate_report(loaded) == []


def test_self_test_cli_subprocess_writes_valid_json(tmp_path):
    out_path = tmp_path / "out" / "selftest.json"
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    proc = subprocess.run(
        [
            sys.executable,
            str(BENCH_SCRIPT),
            "--self-test",
            "--output",
            str(out_path),
        ],
        cwd=str(REPO_ROOT),
        env=env,
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, "stdout=%s stderr=%s" % (proc.stdout, proc.stderr)
    stdout_json = json.loads(proc.stdout.strip().splitlines()[-1])
    assert stdout_json["self_test"] == "pass"
    assert stdout_json["failures"] == []
    report = json.loads(out_path.read_text(encoding="utf-8"))
    assert bench.validate_report(report) == []
    # No partial temp files left next to the atomic output.
    assert list(out_path.parent.glob("*.tmp-*")) == []


def test_build_comparisons_handles_failed_or_partial_scenarios():
    failed = {
        "redb": {"scenarios": {"burst": {"scenario_error": "boom", "checks": {"scenario_completed": False}}}},
        "sqlite": {"scenarios": {"burst": {"scenario_error": "boom", "checks": {"scenario_completed": False}}}},
    }
    out = bench.build_comparisons(failed, ["burst"])
    assert out["burst_commit_warm_p95_ratio"] is None
    assert out["burst_ref_warm_p95_ratio"] is None
    assert out["common_reads_warm"] == {}

    only_init = {
        "redb": {"scenarios": {"init": {"checks": {"footprint_nonzero": True}}}},
        "sqlite": {"scenarios": {"init": {"checks": {"footprint_nonzero": True}}}},
    }
    out2 = bench.build_comparisons(only_init, ["init"])
    assert out2["p95_within_budget_all"] is None


def test_cli_rejects_bad_arguments_with_exit_2():
    proc = subprocess.run(
        [sys.executable, str(BENCH_SCRIPT), "--concurrency", "0"],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 2


def test_gc14_allowlist(tmp_path):
    injected = dict.fromkeys(("GIT_CONFIG_GLOBAL", "LIBRA_HOME", "SSH_AUTH_SOCK", "XDG_DATA_HOME",
                              "USERPROFILE", "UNRECOGNIZED_SETTING", "PATH"), "/host")
    injected["LLVM_PROFILE_FILE"] = "coverage.profraw"
    env = bench.make_gc14_env(tmp_path, base_env=injected)
    for key in ("GIT_CONFIG_GLOBAL", "LIBRA_HOME", "SSH_AUTH_SOCK", "UNRECOGNIZED_SETTING"):
        assert key not in env
    for key in ("HOME", "USERPROFILE", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
                "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "TMPDIR", "TEMP", "TMP"):
        assert Path(env[key]).is_dir() and Path(env[key]).parent == tmp_path.resolve()
    assert env["LIBRA_TEST"] == env["LIBRA_NO_AUTO_MAINTENANCE"] == "1"
    assert env["LANG"] == env["LC_ALL"] == "C"
    assert env["LLVM_PROFILE_FILE"] == "coverage.profraw"
    if os.name != "nt":
        assert env["PATH"] == "/usr/bin:/bin:/usr/sbin:/sbin"


def test_version_probe_is_private_and_empty(tmp_path, monkeypatch):
    binary = SCRIPT_OR_FAKE(tmp_path / "libra")
    monkeypatch.setenv("SSH_AUTH_SOCK", "/host")
    probes = []

    def probe(cmd, *, cwd, env, **kwargs):
        assert cmd == [str(binary.resolve()), "--version"]
        assert not list(cwd.iterdir()) and cwd != Path.cwd()
        assert "SSH_AUTH_SOCK" not in env and env["LIBRA_TEST"] == "1"
        assert Path(env["HOME"]).parent.parent.resolve() == cwd.parent.resolve()
        probes.append(cwd)
        return subprocess.CompletedProcess(cmd, 0, "libra v1", "")

    monkeypatch.setattr(bench.subprocess, "run", probe)
    for _ in range(2):
        assert bench.binary_identity(str(binary))["version"] == "libra v1"
    assert probes[0] != probes[1] and all(not path.exists() for path in probes)


@pytest.mark.parametrize("field", ["missing_expected_refs", "oid_mismatches"])
def test_cold_only_loss_blocks_integrity(mock_report, monkeypatch, field):
    cfg = _parse_config(["--redb-bin", sys.executable, "--sqlite-bin", sys.executable,
                         "--mode", "current-smoke", "--scenarios", "burst", "--iterations", "2"])
    monkeypatch.setattr(bench, "build_seeded_repo", lambda *args: (Path("."), {}))
    monkeypatch.setattr(bench.ScenarioContext, "setup_committed_repo", lambda *args: "seed")

    def burst(ctx, repo, env, iters, tag, warmup):
        result = copy.deepcopy(mock_report["backends"][ctx.backend]["scenarios"]["burst"]["rounds"][tag])
        assert result["commit"]["success"] == iters
        if tag == "cold" and ctx.backend == "redb":
            result[field] = ["refs/heads/sqr04-burst-cold-0"]
        return result

    monkeypatch.setattr(bench, "_burst_on_repo", burst)
    report = bench.run_benchmark(cfg)
    assert report["integrity"]["all_passed"] is False
    assert report["backends"]["sqlite"]["summary"]["scenario_checks_passed"] is True


@pytest.mark.parametrize("metric", ["p95", "p99"])
def test_missing_required_comparison_is_unavailable(mock_report, metric):
    backends = copy.deepcopy(mock_report["backends"])
    for backend in backends.values():
        ops = backend["scenarios"]["concurrent_rw"]["rounds"]["warm"]["operations"]
        for op in ops.values():
            op["latency_ms"].update(p95=1, p99=1)
    compare = lambda: bench.build_comparisons(backends, ["concurrent_rw"])
    key = metric + "_within_budget_all"
    assert compare()["budget_status"][key] == "measured_pass"
    ops["status"]["latency_ms"][metric] = 0.1
    assert compare()["budget_status"][key] == "measured_fail"
    ops["status"]["latency_ms"][metric] = None
    assert compare()["budget_status"][key] == "unavailable"
    assert compare()["performance_budget_met"] is False
    assert bench.build_comparisons(backends, ["init"])["performance_budget_met"] is False


def test_queue_and_memory_rounds(mock_report):
    for backend, outcome in (("redb", "LBR-MEMORY-004"), ("sqlite", "hit")):
        scenarios = mock_report["backends"][backend]["scenarios"]
        for phase in ("cold", "warm"):
            queue = scenarios["queue_reopen"]["rounds"][phase]
            assert queue["exact_sessions"] and queue["requested"] == queue["reopened"] == 2
            assert queue["latency_ms"]["count"] > 0
            query = scenarios["frozen_memory_query"]["rounds"][phase]
            assert query["outcomes"] == [outcome] * (1 if phase == "cold" else 2)
    for name in ("queue_reopen", "frozen_memory_query"):
        report = copy.deepcopy(mock_report)
        del report["backends"]["redb"]["scenarios"][name]["rounds"]["warm"]
        assert any(name in e for e in bench.validate_report(report))
    backends = copy.deepcopy(mock_report["backends"])
    backends["sqlite"]["scenarios"]["queue_reopen"]["rounds"]["cold"]["foreground_peak_rss_bytes"] = None
    comparison = bench.build_comparisons(backends, bench.SCENARIO_NAMES)
    assert comparison["budget_status"]["queue_reopen_cold_foreground_peak_rss_bytes_within_budget"] == "unavailable"
    assert comparison["performance_budget_met"] is False


@pytest.mark.parametrize("backend", ["redb", "sqlite"])
def test_unexpected_memory_result_fails(backend, monkeypatch, tmp_path):
    cfg = _parse_config(["--redb-bin", "/x", "--sqlite-bin", "/y"])
    ctx = bench.ScenarioContext(backend, "frozen_memory_query", "/unused", cfg, tmp_path)
    monkeypatch.setattr(ctx, "init_repo", ctx.repo_dir.mkdir)
    monkeypatch.setattr(ctx, "must_run", lambda args: None)
    result = _fake_cli_result(1, "LBR-MEMORY-003") if backend == "redb" else _fake_cli_result(0)
    result.stdout = '{"data":{"hits":[]}}'
    monkeypatch.setattr(ctx, "run", lambda *args, **kwargs: result)
    assert not bench.run_frozen_memory_query_scenario(ctx)["checks"]["expected_behavior"]


def test_queue_rejects_duplicate_substituted_for_missing_session(monkeypatch, tmp_path):
    cfg = _parse_config(["--redb-bin", "/x", "--sqlite-bin", "/y", "--iterations", "2"])
    ctx = bench.ScenarioContext("redb", "queue_reopen", "/unused", cfg, tmp_path)
    (ctx.repo_dir / ".libra/private/capture-queue").mkdir(parents=True)
    monkeypatch.setattr(bench, "build_seeded_repo", lambda *args: (ctx.repo_dir, ctx.env))
    result = _fake_cli_result(0)
    result.stdout = json.dumps({"data": {"sessions": [{"session_id": "claude__sqr04-20261227-0"}] * 2,
                                         "next_cursor": None}})
    monkeypatch.setattr(ctx, "run", lambda *args, **kwargs: result)
    assert not bench.run_queue_reopen_scenario(ctx)["checks"]["zero_loss_or_duplicates"]


def test_workload_matches_benchmark_defaults():
    spec = json.loads((REPO_ROOT / "tests/fixtures/sqr04_workload.json").read_text())
    assert spec["seed"] == bench.DEFAULT_SEED
    assert spec["batch_size"] == bench.BATCH_SIZE
    for key in ("p95_ratio_max", "p99_ratio_max"):
        assert spec["p1"][key] == bench.SQR04_THRESHOLDS[key]
    assert spec["p3"]["rss_ratio_max"] == bench.SQR04_THRESHOLDS["rss_ratio_max"]
    assert spec["p3"]["throughput_ratio_min"] == bench.SQR04_THRESHOLDS["p3_throughput_ratio_min"]


@pytest.mark.parametrize("case", ["missing", "malformed", "wrong", "changed", "equal", "conflict"])
def test_frozen_preflight_rejects_before_either_probe(tmp_path, monkeypatch, case):
    sqlite, redb = tmp_path / "sqlite-bin", tmp_path / "redb-bin"
    sqlite.write_bytes(b"sqlite")
    redb.write_bytes(b"sqlite" if case == "equal" else b"redb")
    a, b = map(bench.sha256_file, (sqlite, redb))
    args = ["--sqlite-bin", str(sqlite), "--redb-bin", str(redb), "--expect-sqlite-sha256", a]
    if case != "missing":
        args += ["--expect-redb-sha256", {"wrong": "0" * 64, "malformed": "z" * 64}.get(case, b)]
    if case == "changed":
        redb.write_bytes(b"replaced")
    if case == "conflict":
        manifest = tmp_path / "manifest.json"
        manifest.write_text(json.dumps({"sqlite_sha256": a, "redb_sha256": "1" * 64}))
        args += ["--frozen-manifest", str(manifest)]
    monkeypatch.setattr(bench.subprocess, "Popen", lambda *a, **kw: pytest.fail("unexpected spawn"))
    output = tmp_path / "report.json"
    output.write_text('{"valid":true}')
    assert bench.main(args + ["--output", str(output)]) == 1
    failure = json.loads(output.read_text())
    assert failure["valid"] is failure["frozen_identity_verified"] is False
    assert failure["thresholds"]["performance_budget_met"] is False
    assert failure["inputs"]["redb_bin"]["sha256"] == bench.sha256_file(redb)


@pytest.mark.parametrize("smoke", [True, False])
def test_artifact_report_and_memory_semantics(tmp_path, smoke):
    sqlite = tmp_path / "sqlite-bin"
    redb = sqlite if smoke else tmp_path / "redb-bin"
    script = bench._MOCK_LIBRA_PY.replace("#!/usr/bin/env python3", "#!" + sys.executable)
    if smoke:
        # Simulate a future dual-engine build with successful Redb search.
        script = script.replace('if "search" in args:\n        if backend == "redb":',
                                'if "search" in args:\n        if False:')
    sqlite.write_text(script)
    sqlite.chmod(0o755)
    args = ["--sqlite-bin", str(sqlite), "--redb-bin", str(redb),
            "--scenarios", "frozen_memory_query", "--iterations", "1"]
    if smoke:
        args += ["--mode", "current-smoke"]
    else:
        redb.write_text(script + "\n# frozen redb\n")
        redb.chmod(0o755)
        manifest = tmp_path / "manifest.json"
        manifest.write_text(json.dumps({"sqlite_sha256": bench.sha256_file(sqlite).upper(),
                                        "redb_sha256": bench.sha256_file(redb)}))
        args += ["--frozen-manifest", str(manifest)]
    report = bench.run_benchmark(_parse_config(args))
    assert report["valid"] and report["integrity"]["all_passed"]
    assert report["mode"] == ("current-smoke" if smoke else "frozen-baseline")
    assert report["frozen_identity_verified"] is (not smoke)
    for key, binary in (("sqlite_bin", sqlite), ("redb_bin", redb)):
        info = report["inputs"][key]
        assert info["version"].startswith("libra ")
        assert info["sha256"] == bench.sha256_file(binary)
        assert info["expected_sha256"] == (None if smoke else info["sha256"])
    query = report["backends"]["redb"]["scenarios"]["frozen_memory_query"]
    assert query["rounds"]["cold"]["outcomes"] == ["hit" if smoke else "LBR-MEMORY-004"]
    report["frozen_identity_verified"] = smoke
    assert bench.validate_report(report)


@pytest.mark.parametrize("queue", [False, True])
def test_monotonic_budget_includes_waits_and_every_spawn(tmp_path, monkeypatch, queue):
    now = [0.0]
    timeouts = []

    def advance(seconds):
        now[0] += seconds

    def once(binary, args, cwd, env, timeout_secs, **kwargs):
        assert now[0] < 1
        assert timeout_secs == pytest.approx(max(0.1, 1 - now[0]))
        timeouts.append(timeout_secs)
        advance(min(0.19, 1 - now[0]))
        if not queue:
            return _fake_cli_result(1, "database is locked")
        result = _fake_cli_result(0)
        result.stdout = '{"data":{"sessions":[],"next_cursor":null}}'
        return result

    monkeypatch.setattr(bench.time, "monotonic", lambda: now[0])
    monkeypatch.setattr(bench.time, "sleep", advance)
    monkeypatch.setattr(bench, "run_cli_once", once)
    if queue:
        cfg = _parse_config(["--redb-bin", "/x", "--sqlite-bin", "/y",
                             "--timeout-secs", "1", "--iterations", "1"])
        ctx = bench.ScenarioContext("redb", "queue_reopen", "/unused", cfg, tmp_path)
        (ctx.repo_dir / ".libra/private/capture-queue").mkdir(parents=True)
        monkeypatch.setattr(bench, "build_seeded_repo", lambda *args: (ctx.repo_dir, ctx.env))
        with pytest.raises(TimeoutError):
            bench.run_queue_reopen_scenario(ctx)
    else:
        result = bench.run_cli_with_retry("/unused", ["status"], tmp_path, {}, 1)
        assert result.timed_out
    assert now[0] == pytest.approx(1)
    assert len(timeouts) >= 4 and all(a > b for a, b in zip(timeouts, timeouts[1:]))


@pytest.mark.skipif(os.name == "nt", reason="POSIX sleeper")
def test_worker_timeout_reaps_children_before_return(tmp_path, monkeypatch):
    sleeper = tmp_path / "sleep-bin"
    sleeper.write_text("#!/bin/sh\nexec sleep 60\n")
    sleeper.chmod(0o755)
    cfg = _parse_config(["--redb-bin", str(sleeper), "--sqlite-bin", str(sleeper),
                         "--timeout-secs", "0.5"])
    ctx = bench.ScenarioContext("redb", "concurrent_rw", str(sleeper), cfg, tmp_path)
    ctx.repo_dir.mkdir()
    children = []
    popen = subprocess.Popen

    def spawn(*args, **kwargs):
        child = popen(*args, **kwargs)
        children.append(child)
        return child

    monkeypatch.setattr(bench.subprocess, "Popen", spawn)
    barrier = bench.threading.Barrier(3)

    def worker():
        barrier.wait(timeout=ctx.remaining())
        ctx.run(["status"])

    workers = [bench.threading.Thread(target=worker) for _ in range(2)]
    start = time.monotonic()
    with pytest.raises(TimeoutError):
        ctx.run_workers(workers, barrier)
    assert time.monotonic() - start < 3
    assert len(children) == 2 and all(p.returncode is not None for p in children)
    assert not ctx.children and not any(worker.is_alive() for worker in workers)
