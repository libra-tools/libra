#!/usr/bin/env python3
"""SQR-04 re-runnable Redb vs SQLite concurrency & capacity baseline harness.

Compares two `libra` executables (or, in current-smoke mode, a single dual-engine binary via
`--redb-bin` / `--sqlite-bin` paths with `LIBRA_STORAGE_BACKEND` pinned per run):

  * ``init``          empty-repo init latency and physical disk footprint
                      (`.libra/redb` vs `.libra/libra.db`).
  * ``burst``         sequential multi-commit (`commit -a`) and ref-update burst
                      throughput plus ``p50``/``p95``/``max`` latency.
  * ``concurrent_rw`` concurrent readers (``status``, ``log``, ``for-each-ref``)
                      alongside concurrent writers (``config --local``,
                      ``update-ref``), recording lock-conflict and bounded-retry
                      behavior (LBR-CONFLICT-002 operation scope lease).
  * ``worktree``      linked multi-worktree concurrent commit contention and DB
                      footprint before/after growth.
  * ``queue_reopen`` capture SessionStart events and verify durable session IDs.
  * ``frozen_memory_query`` SQLite single-hit search vs Redb LBR-MEMORY-004.
  * ``capacity``      DB capacity growth across configurable cumulative ref tiers
                      built with fixed-size ``update-ref --stdin`` batches.

Isolation contract (GC-14): every backend x scenario pair receives its own fresh
root directory with private ``HOME``, ``TMPDIR``, ``XDG_CONFIG_HOME``,
``XDG_CACHE_HOME``, ``LIBRA_CONFIG_GLOBAL_DB``, and ``LIBRA_CONFIG_SYSTEM_DB``.

Sampling contract (plan-20261227-sqlite-retirement 容量取样规程):
  * fixed default seed 20261227;
  * fixture construction and compilation excluded from timed samples;
  * cold and warm raw latency rounds recorded independently;
  * p50/p95/p99 taken at the ascending 1-indexed rank ``ceil(q * N)``;
  * lock waits and retries included in operation wall latency and throughput.

Usage examples:
  python3 benchmark/sqr04_storage_benchmark.py \
      --redb-bin /path/to/redb/libra --sqlite-bin /path/to/sqlite/libra \
      --frozen-manifest frozen.json --scenarios init burst --concurrency 4 --iterations 10 \
      --output /tmp/sqr04.json --timeout-secs 60

  python3 benchmark/sqr04_storage_benchmark.py --mode current-smoke --quick \
      --redb-bin /path/to/redb/libra --sqlite-bin /path/to/sqlite/libra \
      --output /tmp/sqr04-quick.json

  python3 benchmark/sqr04_storage_benchmark.py --self-test
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Dict, Iterable, List, Mapping, Optional, Sequence, Tuple

SCHEMA_ID = "sqr04-storage-baseline/v1"
SCHEMA_VERSION = 1
DEFAULT_SEED = 20261227

SCENARIO_NAMES: Tuple[str, ...] = (
    "init",
    "burst",
    "concurrent_rw",
    "worktree",
    "capacity",
    "queue_reopen",
    "frozen_memory_query",
)

# SQR-04 P1/P3 budgets from plan-20261227-sqlite-retirement 容量取样规程:
#   常用命令 p95 <= 同机 SQLite 的 1.20 倍, p99 <= 1.50 倍;
#   P3 峰值 RSS <= 基线 1.25 倍, 吞吐 >= 90%; zero error / zero loss on P3 work.
SQR04_THRESHOLDS: Dict[str, Any] = {
    "source": "plan-20261227-sqlite-retirement 容量取样规程 P1/P3 budgets",
    "p95_ratio_max": 1.20,
    "p99_ratio_max": 1.50,
    "rss_ratio_max": 1.25,
    "p3_throughput_ratio_min": 0.90,
    "max_command_timeout_secs": 30.0,
    "max_bytes_per_ref": 65536,
    "error_rate_max": 0.0,
}

LOCK_ERROR_TOKENS: Tuple[str, ...] = (
    "LBR-CONFLICT-002",
    "operation scope lease is already held",
    "database is locked",
    "database table is locked",
    "SQLITE_BUSY",
)

BATCH_SIZE = 1000
RETRY_BUDGET_SECS = 60.0
CAPACITY_REF_BYTES_CEILING = 65536


# ---------------------------------------------------------------------------
# Configuration & CLI parsing
# ---------------------------------------------------------------------------


@dataclass
class BenchmarkConfig:
    redb_bin: str
    sqlite_bin: str
    scenarios: List[str]
    concurrency: int
    iterations: int
    output: Optional[str]
    timeout_secs: float
    worktrees: int
    capacity_tiers: List[int]
    seed: int = DEFAULT_SEED
    quick: bool = False
    keep_temp: bool = False
    enforce_budgets: bool = False
    mode: str = "frozen-baseline"
    expect_sqlite_sha256: Optional[str] = None
    expect_redb_sha256: Optional[str] = None
    frozen_manifest: Optional[str] = None


def parse_scenarios(values: Sequence[str]) -> List[str]:
    """Expand comma/space separated scenario selectors and `all`."""
    requested: List[str] = []
    for raw in values:
        for part in str(raw).split(","):
            token = part.strip()
            if not token:
                continue
            if token == "all":
                for name in SCENARIO_NAMES:
                    if name not in requested:
                        requested.append(name)
                continue
            if token not in SCENARIO_NAMES:
                raise ValueError(
                    "unknown scenario %r; expected one of %s or all"
                    % (token, ", ".join(SCENARIO_NAMES))
                )
            if token not in requested:
                requested.append(token)
    if not requested:
        raise ValueError("at least one scenario is required")
    return [name for name in SCENARIO_NAMES if name in requested]


def parse_capacity_tiers(raw: str) -> List[int]:
    tiers: List[int] = []
    for part in str(raw).split(","):
        token = part.strip()
        if not token:
            continue
        try:
            value = int(token)
        except ValueError as exc:
            raise ValueError("invalid capacity tier %r" % token) from exc
        if value <= 0:
            raise ValueError("capacity tiers must be positive integers, got %d" % value)
        if value not in tiers:
            tiers.append(value)
    tiers.sort()
    if not tiers:
        raise ValueError("at least one capacity tier is required")
    return tiers


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="sqr04_storage_benchmark.py",
        description=__doc__.splitlines()[0],
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument("--mode", choices=("frozen-baseline", "current-smoke"), default="frozen-baseline")
    parser.add_argument("--frozen-manifest", help="JSON file with sqlite_sha256 and redb_sha256")
    parser.add_argument("--expect-sqlite-sha256", metavar="64-hex")
    parser.add_argument("--expect-redb-sha256", metavar="64-hex")
    parser.add_argument(
        "--redb-bin",
        default=None,
        help="Path to a libra binary compiled with Redb support (pure Redb or dual-engine).",
    )
    parser.add_argument(
        "--sqlite-bin",
        default=None,
        help="Path to a libra binary compiled with SQLite support (pure SQLite or dual-engine).",
    )
    parser.add_argument(
        "--scenarios",
        nargs="+",
        default=["all"],
        metavar="SCENARIO",
        help="Scenarios to run (space- or comma-separated): %s, or all." % ", ".join(SCENARIO_NAMES),
    )
    parser.add_argument("--concurrency", type=int, default=4, help="Concurrent reader/writer workers.")
    parser.add_argument(
        "--iterations",
        type=int,
        default=6,
        help="Burst iterations (or per-worker rounds in concurrent scenarios).",
    )
    parser.add_argument("--output", default=None, help="Destination JSON report path.")
    parser.add_argument(
        "--timeout-secs",
        type=float,
        default=60.0,
        help="Per-backend scenario deadline in seconds.",
    )
    parser.add_argument(
        "--worktrees",
        type=int,
        default=0,
        help="Linked worktrees for worktree scenario (0 = auto from concurrency/quick).",
    )
    parser.add_argument(
        "--capacity-tiers",
        default=None,
        help="Comma-separated cumulative branch-ref totals, e.g. 1000,100000,1000000.",
    )
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED, help="Deterministic corpus seed.")
    parser.add_argument(
        "--quick",
        action="store_true",
        help="Fast smoke scale (concurrency<=2, small iterations and capacity tiers).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run internal assertions plus an end-to-end run against a temporary mock binary.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep temporary scenario repositories instead of deleting them on exit.",
    )
    parser.add_argument(
        "--enforce-budgets",
        action="store_true",
        help="Exit non-zero if comparative SQR-04 latency/throughput budget ratios fail.",
    )
    return parser


def config_from_args(args: argparse.Namespace, parser: Optional[argparse.ArgumentParser] = None) -> BenchmarkConfig:
    def fail(msg: str) -> None:
        if parser is not None:
            parser.error(msg)
        raise ValueError(msg)

    if args.concurrency < 1:
        fail("--concurrency must be >= 1")
    if args.iterations < 1:
        fail("--iterations must be >= 1")
    if not math.isfinite(args.timeout_secs) or args.timeout_secs <= 0:
        fail("--timeout-secs must be > 0")
    if args.worktrees < 0:
        fail("--worktrees must be >= 0")
    try:
        scenarios = parse_scenarios(args.scenarios)
    except ValueError as exc:
        fail(str(exc))
        raise

    if not args.self_test and (not args.redb_bin or not args.sqlite_bin):
        fail("--redb-bin and --sqlite-bin are required unless --self-test is used")

    concurrency = args.concurrency
    iterations = args.iterations
    if args.quick and not args.self_test:
        concurrency = min(concurrency, 2)
        iterations = min(iterations, 3)

    try:
        if args.capacity_tiers:
            capacity_tiers = parse_capacity_tiers(args.capacity_tiers)
        elif args.quick or args.self_test:
            capacity_tiers = [16, 32]
        else:
            capacity_tiers = [200, 500]
    except ValueError as exc:
        fail(str(exc))
        raise

    if args.worktrees > 0:
        worktrees = args.worktrees
    elif args.quick or args.self_test:
        worktrees = 2
    else:
        worktrees = max(2, min(concurrency, 4))

    redb_bin = args.redb_bin or ""
    sqlite_bin = args.sqlite_bin or ""
    if redb_bin:
        redb_bin = str(Path(redb_bin).resolve())
    if sqlite_bin:
        sqlite_bin = str(Path(sqlite_bin).resolve())

    return BenchmarkConfig(
        redb_bin=redb_bin,
        sqlite_bin=sqlite_bin,
        scenarios=scenarios,
        concurrency=concurrency,
        iterations=iterations,
        output=args.output,
        timeout_secs=float(args.timeout_secs),
        worktrees=worktrees,
        capacity_tiers=capacity_tiers,
        seed=int(args.seed),
        quick=bool(args.quick),
        keep_temp=bool(args.keep_temp),
        enforce_budgets=bool(args.enforce_budgets),
        mode="self-test" if args.self_test else args.mode,
        frozen_manifest=args.frozen_manifest,
        expect_sqlite_sha256=args.expect_sqlite_sha256,
        expect_redb_sha256=args.expect_redb_sha256,
    )


# ---------------------------------------------------------------------------
# GC-14 environment isolation, subprocess execution & retry policy
# ---------------------------------------------------------------------------


def make_gc14_env(
    root: Path | str,
    backend: Optional[str] = None,
    base_env: Optional[Mapping[str, str]] = None,
) -> Dict[str, str]:
    """Build a fully isolated GC-14 environment rooted at ``root``.

    ``root`` must be unique per backend x scenario so no HOME, XDG cache, or
    global/system config SQLite database is ever shared across scenarios.
    """
    if backend is not None and backend not in ("redb", "sqlite"):
        raise ValueError("backend must be 'redb', 'sqlite', or None, got %r" % (backend,))
    root_path = Path(root).resolve()
    subdirs = {
        "home": "home",
        "tmp": "tmp",
        "xdg-config": "xdg-config",
        "xdg-data": "xdg-data",
        "xdg-cache": "xdg-cache",
        "global-config": "global-config",
        "system-config": "system-config",
    }
    paths: Dict[str, Path] = {}
    for key, name in subdirs.items():
        p = root_path / name
        p.mkdir(parents=True, exist_ok=True)
        paths[key] = p

    source = base_env if base_env is not None else os.environ
    allowed = ["LIBRA_PROTECTED_REPO_STORAGE", "LLVM_PROFILE_FILE"]
    if os.name == "nt":
        allowed.extend(["SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT", "PATH", "NO_PROXY"])
    env = {key: source[key] for key in allowed if key in source}
    if os.name != "nt":
        env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"
    env.update(LANG="C", LC_ALL="C", LIBRA_TEST="1", LIBRA_NO_AUTO_MAINTENANCE="1")
    env["USERPROFILE"] = str(paths["home"])
    env["APPDATA"] = str(paths["xdg-config"])
    env["XDG_DATA_HOME"] = env["LOCALAPPDATA"] = env["PROGRAMDATA"] = str(paths["xdg-data"])
    env["TMP"] = env["TEMP"] = str(paths["tmp"])
    env["HOME"] = str(paths["home"])
    env["TMPDIR"] = str(paths["tmp"])
    env["XDG_CONFIG_HOME"] = str(paths["xdg-config"])
    env["XDG_CACHE_HOME"] = str(paths["xdg-cache"])
    env["LIBRA_CONFIG_GLOBAL_DB"] = str(paths["global-config"] / "config.db")
    env["LIBRA_CONFIG_SYSTEM_DB"] = str(paths["system-config"] / "config.db")
    if backend is not None:
        env["LIBRA_STORAGE_BACKEND"] = backend
    return env


def is_lock_error(returncode: Optional[int], stderr: str) -> bool:
    """True only for known transient lock-contention failures."""
    if returncode == 0:
        return False
    lowered = stderr.lower()
    for token in LOCK_ERROR_TOKENS:
        if token.lower() in lowered:
            return True
    return False


def percentile_nearest_rank(sorted_values: Sequence[float], q: float) -> float:
    """Ascending 1-indexed rank ceil(q * N) per 容量取样规程."""
    n = len(sorted_values)
    if n == 0:
        raise ValueError("cannot compute percentile of empty sample set")
    rank = max(1, int(math.ceil(q * n)))
    return float(sorted_values[rank - 1])


def latency_stats(samples_ms: Sequence[float]) -> Dict[str, Any]:
    """Compute deterministic summary statistics for a raw millisecond sample set."""
    cleaned = [float(x) for x in samples_ms]
    for value in cleaned:
        if not math.isfinite(value) or value < 0:
            raise ValueError("latency samples must be finite non-negative numbers: %r" % value)
    ordered = sorted(cleaned)
    if not ordered:
        return {
            "count": 0,
            "min": None,
            "p50": None,
            "p95": None,
            "p99": None,
            "max": None,
            "mean": None,
        }
    n = len(ordered)
    return {
        "count": n,
        "min": round(ordered[0], 3),
        "p50": round(percentile_nearest_rank(ordered, 0.50), 3),
        "p95": round(percentile_nearest_rank(ordered, 0.95), 3),
        "p99": round(percentile_nearest_rank(ordered, 0.99), 3),
        "max": round(ordered[-1], 3),
        "mean": round(math.fsum(ordered) / n, 3),
    }


@dataclass
class CliResult:
    returncode: int
    stdout: str
    stderr: str
    elapsed_ms: float
    timed_out: bool = False
    attempts: int = 1
    lock_conflicts: int = 0
    retries: int = 0
    total_ms: float = 0.0
    peak_rss_bytes: Optional[int] = None

    @property
    def ok(self) -> bool:
        return not self.timed_out and self.returncode == 0

    @property
    def panic_detected(self) -> bool:
        return "panicked at" in self.stderr or "stack backtrace:" in self.stderr

    def to_summary(self, scrub_prefix: Optional[str] = None) -> Dict[str, Any]:
        stderr = self.stderr
        stdout = self.stdout
        if scrub_prefix:
            stderr = stderr.replace(scrub_prefix, "<WORK_ROOT>")
            stdout = stdout.replace(scrub_prefix, "<WORK_ROOT>")
        return {
            "returncode": self.returncode,
            "timed_out": self.timed_out,
            "elapsed_ms": round(self.elapsed_ms, 3),
            "total_ms": round(self.total_ms, 3),
            "attempts": self.attempts,
            "lock_conflicts": self.lock_conflicts,
            "retries": self.retries,
            "stderr_tail": stderr[-400:],
        }


def kill_group(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (AttributeError, OSError):
        proc.kill()


def run_cli_once(
    bin_path: str,
    args: Sequence[str],
    cwd: Path | str,
    env: Mapping[str, str],
    timeout_secs: float,
    input_text: Optional[str] = None,
    control: Optional[ScenarioContext] = None,
) -> CliResult:
    """Run one `libra` process in its own session/process group with a hard timeout."""
    # Hidden drain entry points require argv[1] and reject global flags.
    flags = [] if args[0].startswith("__capture-") else ["--no-pager", "--color=never"]
    cmd = [bin_path, *flags, *args]
    measure_rss = args[0].startswith("__capture-") or "agent" in args
    if measure_rss and hasattr(os, "wait4"):
        # An isolated supervisor gives per-invocation child peak RSS, without
        # mixing in earlier commands or requiring privileged system counters.
        supervisor = """
import resource, subprocess, sys, time
start = time.monotonic_ns()
code = subprocess.call(sys.argv[1:])
elapsed = time.monotonic_ns() - start
scale = 1 if sys.platform == 'darwin' else 1024
rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * scale
print('sqr04-child=%d,%d,%d' % (code, elapsed, rss), file=sys.stderr)
sys.exit(code if code >= 0 else 128 - code)
"""
        cmd = [sys.executable, "-I", "-B", "-c", supervisor, *cmd]
    start = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        env=dict(env),
        stdin=subprocess.PIPE if input_text is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    timed_out = False
    try:
        if control is not None:
            with control.lock:
                control.children.add(proc)
                if control.stop_event.is_set():
                    kill_group(proc)
        stdout, stderr = proc.communicate(input=input_text, timeout=timeout_secs)
    except subprocess.TimeoutExpired:
        timed_out = True
        kill_group(proc)
        proc.wait()
        stdout, stderr = "", "command deadline exceeded"
    finally:
        if proc.poll() is None:
            kill_group(proc)
            proc.wait()
        for pipe in (proc.stdin, proc.stdout, proc.stderr):
            if pipe is not None:
                pipe.close()
        if control is not None:
            with control.lock:
                control.children.discard(proc)
    elapsed_ms = (time.monotonic() - start) * 1000.0
    returncode = proc.returncode if proc.returncode is not None else -9
    rss = None
    if measure_rss and not timed_out:
        match = re.search(r"sqr04-child=(-?\d+),(\d+),(\d+)\s*$", stderr)
        if match:
            returncode, elapsed_ns, rss = map(int, match.groups())
            elapsed_ms = elapsed_ns / 1e6
            stderr = stderr[:match.start()]
    return CliResult(
        peak_rss_bytes=rss,
        returncode=returncode,
        stdout=stdout or "",
        stderr=stderr or "",
        elapsed_ms=elapsed_ms,
        timed_out=timed_out,
        total_ms=elapsed_ms,
    )


def run_cli_with_retry(
    bin_path: str,
    args: Sequence[str],
    cwd: Path | str,
    env: Mapping[str, str],
    timeout_secs: float,
    input_text: Optional[str] = None,
    retry_budget_secs: float = RETRY_BUDGET_SECS,
    seed: int = DEFAULT_SEED,
    worker_id: int = 0,
    control: Optional[ScenarioContext] = None,
) -> CliResult:
    """Run CLI with bounded jittered backoff on lock-lease conflicts only.

    Non-lock failures and timeouts return immediately; they are never masked.
    """
    start = time.monotonic()
    deadline = start + min(timeout_secs, retry_budget_secs)
    if control is not None:
        deadline = min(deadline, control.deadline)
    attempts = lock_conflicts = 0
    last = CliResult(-1, "", "retry deadline exceeded", 0, timed_out=True)
    rng = random.Random(seed * 100003 + worker_id * 7919)
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or (control is not None and control.stop_event.is_set()):
            last.timed_out = True
            break
        attempts += 1
        last = run_cli_once(bin_path, args, cwd, env, max(0.1, remaining),
                            input_text=input_text, control=control)
        if last.timed_out or not is_lock_error(last.returncode, last.stderr):
            break
        lock_conflicts += 1
        delay = min(0.015 * (2 ** min(attempts - 1, 5)), 0.25) + rng.uniform(0.0, 0.02)
        delay = min(delay, max(0.0, deadline - time.monotonic()))
        if control is None:
            time.sleep(delay)
        else:
            control.stop_event.wait(delay)
    last.attempts = attempts
    last.lock_conflicts = lock_conflicts
    last.retries = max(0, attempts - 1)
    last.total_ms = (time.monotonic() - start) * 1000.0
    return last


# ---------------------------------------------------------------------------
# Footprint & fixture helpers
# ---------------------------------------------------------------------------


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, dirs, files in os.walk(str(path)):
        dirs.sort()
        for name in sorted(files):
            fp = Path(root) / name
            try:
                if fp.is_file() and not fp.is_symlink():
                    total += fp.stat().st_size
            except OSError:
                continue
    return total


def measure_footprint(repo_dir: Path) -> Dict[str, Any]:
    libra = repo_dir / ".libra"
    redb_dir = libra / "redb"
    redb_dir_bytes = dir_size_bytes(redb_dir)
    libra_db = libra / "libra.db"
    libra_db_bytes = libra_db.stat().st_size if libra_db.is_file() else 0
    sidecar_bytes = 0
    for suffix in ("-wal", "-shm"):
        side = Path(str(libra_db) + suffix)
        if side.is_file():
            sidecar_bytes += side.stat().st_size
    manifest_path = libra / "storage-format.json"
    manifest_backend: Optional[str] = None
    manifest_present = manifest_path.is_file()
    if manifest_present:
        try:
            manifest_backend = json.loads(manifest_path.read_text(encoding="utf-8")).get("backend")
        except (ValueError, OSError):
            manifest_backend = None
    backend_kind = manifest_backend or ("sqlite" if libra_db_bytes > 0 else None)
    db_bytes = redb_dir_bytes if backend_kind == "redb" else libra_db_bytes
    return {
        "redb_dir_bytes": redb_dir_bytes,
        "libra_db_bytes": libra_db_bytes,
        "libra_db_sidecar_bytes": sidecar_bytes,
        "backend_db_bytes": db_bytes,
        "manifest_present": manifest_present,
        "manifest_backend": manifest_backend,
    }


class ScenarioContext:
    def __init__(
        self,
        backend: str,
        scenario: str,
        bin_path: str,
        cfg: BenchmarkConfig,
        scenario_root: Path,
    ) -> None:
        self.backend = backend
        self.scenario = scenario
        self.bin_path = bin_path
        self.cfg = cfg
        self.scenario_root = scenario_root
        self.gc14_root = scenario_root / "gc14"
        self.env = make_gc14_env(self.gc14_root, backend=backend)
        self.repo_dir = scenario_root / "repo"
        self.repo_dir.parent.mkdir(parents=True, exist_ok=True)
        self.lock = threading.Lock()
        self.non_lock_failures: List[str] = []
        self.panic_failures: List[str] = []
        self.signal_failures: List[str] = []
        self.timeout_failures: List[str] = []
        self.deadline = time.monotonic() + cfg.timeout_secs
        self.stop_event = threading.Event()
        self.children: set[subprocess.Popen] = set()

    def remaining(self) -> float:
        left = self.deadline - time.monotonic()
        if left <= 0 or self.stop_event.is_set():
            raise TimeoutError("%s scenario deadline exceeded" % self.scenario)
        return left

    def run_workers(self, threads: List[threading.Thread], barrier: threading.Barrier) -> None:
        started = []
        try:
            for th in threads:
                self.remaining()
                th.start()
                started.append(th)
            barrier.wait(timeout=self.remaining())
            for th in started:
                th.join(timeout=max(0.0, self.deadline - time.monotonic()))
                if th.is_alive():
                    raise TimeoutError("%s worker deadline exceeded" % self.scenario)
            self.remaining()
        finally:
            if any(th.is_alive() for th in started):
                self.stop_event.set()
                barrier.abort()
                with self.lock:
                    for proc in self.children:
                        kill_group(proc)
                # Workers own communicate()/wait(). Finish reaping before temp cleanup.
                for th in started:
                    th.join()

    def run(
        self,
        args: Sequence[str],
        cwd: Optional[Path] = None,
        input_text: Optional[str] = None,
        retry: bool = True,
        worker_id: int = 0,
        track: bool = True,
        env_override: Optional[Dict[str, str]] = None,
    ) -> CliResult:
        target = cwd if cwd is not None else self.repo_dir
        active_env = env_override if env_override is not None else self.env
        if retry:
            res = run_cli_with_retry(
                self.bin_path,
                args,
                target,
                active_env,
                self.remaining(),
                input_text=input_text,
                control=self,
                seed=self.cfg.seed,
                worker_id=worker_id,
            )
        else:
            res = run_cli_once(
                self.bin_path,
                args,
                target,
                active_env,
                max(0.1, self.remaining()),
                input_text=input_text,
                control=self,
            )
        if track and not res.ok:
            with self.lock:
                if res.timed_out:
                    self.non_lock_failures.append("deadline exceeded for %s" % args[:3])
                    self.timeout_failures.append("%s (timeout)" % (args[:3],))
                elif is_lock_error(res.returncode, res.stderr):
                    self.non_lock_failures.append(
                        "lock retry exhausted for %s: %s" % (args[:2], res.stderr[-200:])
                    )
                else:
                    self.non_lock_failures.append("%s rc=%s: %s" % (args[:3], res.returncode, res.stderr[-300:]))
        if track and (res.panic_detected or res.returncode < 0):
            with self.lock:
                if res.panic_detected:
                    self.panic_failures.append(" ".join(str(a) for a in args[:3]))
                if res.returncode < 0:
                    self.signal_failures.append("rc=%d for %s" % (res.returncode, args[:3]))
        return res

    def must_run(
        self,
        args: Sequence[str],
        cwd: Optional[Path] = None,
        input_text: Optional[str] = None,
        label: str = "",
    ) -> CliResult:
        res = self.run(args, cwd=cwd, input_text=input_text, retry=True)
        if not res.ok:
            raise RuntimeError(
                "fixture/setup command %s failed (rc=%s, timed_out=%s): %s"
                % (label or args, res.returncode, res.timed_out, res.stderr[-400:])
            )
        return res

    def init_repo(self) -> float:
        start = time.monotonic()
        res = self.run(["init", "repo"], cwd=self.scenario_root, retry=False)
        elapsed = (time.monotonic() - start) * 1000.0
        if not res.ok:
            raise RuntimeError("init failed for %s: %s" % (self.backend, res.stderr[-400:]))
        return elapsed

    def setup_committed_repo(self, label: str) -> str:
        self.init_repo()
        self.must_run(["config", "--local", "user.name", "SQR04 Bench"])
        self.must_run(["config", "--local", "user.email", "sqr04-bench@example.invalid"])
        (self.repo_dir / "tracked.txt").write_text("sqr04 initial %s\n" % label, encoding="utf-8")
        self.must_run(["add", "tracked.txt"])
        self.must_run(["commit", "-m", "initial commit"])
        head = self.must_run(["rev-parse", "HEAD"]).stdout.strip()
        if not head:
            raise RuntimeError("rev-parse HEAD returned empty output")
        return head



# ---------------------------------------------------------------------------
# Scenarios
# ---------------------------------------------------------------------------


def run_init_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    rounds: Dict[str, Any] = {"cold": [], "warm": []}
    footprints: List[Dict[str, Any]] = []
    samples_per_round = 1 if ctx.cfg.quick else 2

    # Cold round: fresh empty repository per sample, cold process.
    for i in range(samples_per_round):
        cold_root = ctx.scenario_root / ("cold-%d" % i)
        cold_root.mkdir(parents=True, exist_ok=True)
        cold_env = dict(ctx.env)
        t0 = time.monotonic()
        res = run_cli_once(ctx.bin_path, ["init", "repo"], cold_root, cold_env, max(0.1, ctx.remaining()))
        ms = (time.monotonic() - t0) * 1000.0
        if not res.ok:
            raise RuntimeError("cold init failed: %s" % res.stderr[-300:])
        rounds["cold"].append(round(ms, 3))
        fp = measure_footprint(cold_root / "repo")
        footprints.append(fp)

    # Warm round: re-run `libra init` on an already initialized repository path.
    warm_target = ctx.repo_dir
    for _ in range(samples_per_round):
        t0 = time.monotonic()
        res = run_cli_once(ctx.bin_path, ["init", str(warm_target)], ctx.scenario_root, ctx.env, max(0.1, ctx.remaining()))
        ms = (time.monotonic() - t0) * 1000.0
        if not res.ok:
            raise RuntimeError("warm init failed: %s" % res.stderr[-300:])
        rounds["warm"].append(round(ms, 3))
    warm_fp = measure_footprint(warm_target)

    def _layout_ok(fp: Dict[str, Any]) -> bool:
        if ctx.backend == "redb":
            return (
                fp["manifest_backend"] == "redb"
                and fp["redb_dir_bytes"] > 0
                and fp["libra_db_bytes"] == 0
            )
        return fp["libra_db_bytes"] > 0 and fp["redb_dir_bytes"] == 0

    expected_layout = all(_layout_ok(fp) for fp in footprints) and _layout_ok(warm_fp)

    return {
        "rounds": {
            "cold": {"samples_ms": rounds["cold"], "latency_ms": latency_stats(rounds["cold"])},
            "warm": {"samples_ms": rounds["warm"], "latency_ms": latency_stats(rounds["warm"])},
        },
        "footprint": footprints[0],
        "warm_footprint": warm_fp,
        "checks": {
            "footprint_nonzero": footprints[0]["backend_db_bytes"] > 0,
            "expected_backend_layout": expected_layout,
        },
    }


def build_seeded_repo(ctx: ScenarioContext, base_dir: Path, label: str) -> Tuple[Path, Dict[str, str]]:
    """Build an independent seeded repository with its own GC-14 env (untimed fixture)."""
    base_dir.mkdir(parents=True, exist_ok=True)
    env = make_gc14_env(base_dir / "gc14", backend=ctx.backend)

    def must(args: Sequence[str], cwd: Path, input_text: Optional[str] = None) -> None:
        res = run_cli_with_retry(
            ctx.bin_path, args, cwd, env, ctx.remaining(),
            input_text=input_text, seed=ctx.cfg.seed,
        )
        if not res.ok:
            raise RuntimeError("seed repo command %s failed: %s" % (args, res.stderr[-300:]))

    must(["init", "repo"], cwd=base_dir)
    repo_dir = base_dir / "repo"
    must(["config", "--local", "user.name", "SQR04 Bench"], cwd=repo_dir)
    must(["config", "--local", "user.email", "sqr04-bench@example.invalid"], cwd=repo_dir)
    (repo_dir / "tracked.txt").write_text("sqr04 seed %s\n" % label, encoding="utf-8")
    must(["add", "tracked.txt"], cwd=repo_dir)
    must(["commit", "-m", "initial commit %s" % label], cwd=repo_dir)
    return repo_dir, env


def _burst_on_repo(
    ctx: ScenarioContext,
    repo_dir: Path,
    env: Dict[str, str],
    iters: int,
    tag: str,
    warmup: bool,
) -> Dict[str, Any]:
    env = dict(env)
    if warmup:
        for wargs in (["status", "--short"], ["log", "--oneline", "-n", "10"], ["for-each-ref"]):
            run_cli_with_retry(ctx.bin_path, wargs, repo_dir, env, ctx.remaining(), seed=ctx.cfg.seed)

    commit_samples: List[float] = []
    ref_samples: List[float] = []
    attempt_samples: List[float] = []
    lock_conflicts = 0
    retries = 0
    non_lock_failed = 0
    commit_ok = 0
    ref_ok = 0

    start_phase = time.monotonic()
    tracked = repo_dir / "tracked.txt"
    for i in range(iters):
        prev = tracked.read_text(encoding="utf-8") if tracked.exists() else ""
        tracked.write_text(prev + "commit %s %d\n" % (tag, i), encoding="utf-8")
        res = run_cli_with_retry(
            ctx.bin_path,
            ["commit", "-a", "-m", "sqr04 %s commit %d" % (tag, i)],
            repo_dir,
            env,
            ctx.remaining(),
            seed=ctx.cfg.seed,
            worker_id=100 + i,
        )
        lock_conflicts += res.lock_conflicts
        retries += res.retries
        if res.ok:
            commit_ok += 1
            commit_samples.append(res.total_ms)
            attempt_samples.append(res.elapsed_ms)
        else:
            non_lock_failed += 1
            ctx.non_lock_failures.append("burst commit failed: %s" % res.stderr[-200:])
            ctx.panic_failures.extend(["burst panic"] if res.panic_detected else [])

        ref_name = "refs/heads/sqr04-burst-%s-%d" % (tag, i)
        rres = run_cli_with_retry(
            ctx.bin_path,
            ["update-ref", ref_name, "HEAD"],
            repo_dir,
            env,
            ctx.remaining(),
            seed=ctx.cfg.seed,
            worker_id=200 + i,
        )
        lock_conflicts += rres.lock_conflicts
        retries += rres.retries
        if rres.ok:
            ref_ok += 1
            ref_samples.append(rres.total_ms)
            attempt_samples.append(rres.elapsed_ms)
        else:
            non_lock_failed += 1
            ctx.non_lock_failures.append("burst update-ref failed: %s" % rres.stderr[-200:])
            ctx.panic_failures.extend(["burst panic"] if rres.panic_detected else [])
    elapsed_s = max(time.monotonic() - start_phase, 1e-6)

    verify_refs = run_cli_with_retry(
        ctx.bin_path, ["for-each-ref", "--format=%(refname)"], repo_dir, env,
        ctx.remaining(), seed=ctx.cfg.seed,
    )
    if not verify_refs.ok:
        ctx.non_lock_failures.append("burst verify for-each-ref failed: %s" % verify_refs.stderr[-200:])
    listed = set(x.strip() for x in verify_refs.stdout.splitlines() if x.strip())
    expected_refs = set("refs/heads/sqr04-burst-%s-%d" % (tag, i) for i in range(iters))
    missing = sorted(expected_refs - listed)

    # Walk the committed objects independently of the branch listing. Each
    # publication must point at its own commit, in the original write order.
    def reopen(args: List[str]) -> str:
        result = ctx.run(args, cwd=repo_dir, env_override=env)
        return result.stdout.strip() if result.ok else ""

    history = reopen(["rev-list", "HEAD"]).splitlines()
    history_ok = len(history) == iters + 1 and len(set(history)) == len(history)
    mismatches = []
    for i in range(iters):
        name = "refs/heads/sqr04-burst-%s-%d" % (tag, i)
        oid = reopen(["rev-parse", name])
        if (not history_ok or not re.fullmatch(r"[0-9a-f]{40}(?:[0-9a-f]{24})?", oid)
                or oid != history[iters - 1 - i] or reopen(["cat-file", "-t", oid]) != "commit"):
            mismatches.append(name)

    return {
        "commit": {
            "requested": iters,
            "success": commit_ok,
            "failed": non_lock_failed,
            "latency_ms": latency_stats(commit_samples),
        },
        "update_ref": {
            "requested": iters,
            "success": ref_ok,
            "latency_ms": latency_stats(ref_samples),
        },
        "attempt_latency_ms": latency_stats(attempt_samples),
        "lock_conflicts": lock_conflicts,
        "retries": retries,
        "wall_secs": round(elapsed_s, 6),
        "throughput_ops_per_s": round((commit_ok + ref_ok) / elapsed_s, 3),
        "missing_expected_refs": missing,
        "oid_mismatches": mismatches,
        "history_ok": history_ok,
        "raw_latencies_ms": {
            "commit": [round(v, 3) for v in commit_samples],
            "update_ref": [round(v, 3) for v in ref_samples],
        },
    }


def run_burst_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    # Cold round: freshly built repo with its own GC-14 env and no prior warmup commands.
    cold_repo, cold_env = build_seeded_repo(ctx, ctx.scenario_root / "cold-burst", "cold-burst")
    cold_res = _burst_on_repo(ctx, cold_repo, cold_env, ctx.cfg.iterations, "cold", warmup=False)

    warm_head = ctx.setup_committed_repo("burst")
    if not warm_head:
        raise RuntimeError("burst warm head missing")
    warm_res = _burst_on_repo(ctx, ctx.repo_dir, dict(ctx.env), ctx.cfg.iterations, "warm", warmup=True)

    return {
        "rounds": {
            "cold": cold_res,
            "warm": warm_res,
        },
        "checks": {
            "all_burst_ops_succeeded": (
                cold_res["commit"]["success"] == ctx.cfg.iterations
                and cold_res["update_ref"]["success"] == ctx.cfg.iterations
                and warm_res["commit"]["success"] == ctx.cfg.iterations
                and warm_res["update_ref"]["success"] == ctx.cfg.iterations
            ),
            "refs_persist_after_reopen": all(
                r["missing_expected_refs"] == [] for r in (cold_res, warm_res)
            ),
            "oids_persist_after_reopen": all(r["oid_mismatches"] == [] for r in (cold_res, warm_res)),
            "commit_history_grew": cold_res["history_ok"] and warm_res["history_ok"],
        },
    }


def _aggregate_op_results(results: Sequence[Tuple[str, CliResult]], round_secs: float) -> Dict[str, Dict[str, Any]]:
    by_kind: Dict[str, List[CliResult]] = {}
    for kind, res in results:
        by_kind.setdefault(kind, []).append(res)
    out: Dict[str, Dict[str, Any]] = {}
    for kind in sorted(by_kind):
        items = by_kind[kind]
        ok_items = [r for r in items if r.ok]
        out[kind] = {
            "requested": len(items),
            "success": len(ok_items),
            "failed": len(items) - len(ok_items),
            "error_rate": round((len(items) - len(ok_items)) / max(1, len(items)), 6),
            "lock_conflicts": sum(r.lock_conflicts for r in items),
            "retries": sum(r.retries for r in items),
            "max_attempts": max((r.attempts for r in items), default=0),
            "latency_ms": latency_stats([r.total_ms for r in ok_items]),
            "attempt_latency_ms": latency_stats([r.elapsed_ms for r in ok_items]),
            "raw_latencies_ms": [round(r.total_ms, 3) for r in ok_items],
            "throughput_ops_per_s": round(len(ok_items) / max(round_secs, 1e-6), 3),
        }
    return out


def run_concurrent_rw_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    # Cold round: independent repo root + independent GC-14 env, no warmup sweep.
    cold_base = ctx.scenario_root / "concurrent-cold"
    cold_ctx = ScenarioContext(
        ctx.backend,
        ctx.scenario,
        ctx.bin_path,
        ctx.cfg,
        cold_base,
    )
    cold_ctx.deadline = ctx.deadline
    cold_repo, cold_env = build_seeded_repo(cold_ctx, cold_base, "concurrent-cold")
    for k in range(4):
        res = run_cli_with_retry(
            ctx.bin_path, ["branch", "sqr04-seed-%d" % k], cold_repo, cold_env,
            ctx.remaining(), seed=ctx.cfg.seed,
        )
        if not res.ok:
            raise RuntimeError("cold seed branch failed: %s" % res.stderr[-200:])
    cold_res = _run_single_concurrent_round_on(cold_ctx, cold_repo, cold_env, "cold", warmup=False)

    # Warm round: main scenario repo after warmup read sequence.
    ctx.setup_committed_repo("concurrent-warm")
    for k in range(4):
        ctx.must_run(["branch", "sqr04-seed-%d" % k])
    warm_res = _run_single_concurrent_round_on(ctx, ctx.repo_dir, dict(ctx.env), "warm", warmup=True)

    # Fold cold helper context failures into the scenario-level error accounting.
    ctx.non_lock_failures.extend(cold_ctx.non_lock_failures)
    ctx.panic_failures.extend(cold_ctx.panic_failures)
    ctx.signal_failures.extend(cold_ctx.signal_failures)
    ctx.timeout_failures.extend(cold_ctx.timeout_failures)

    rounds_ok = cold_res["checks"]["all_reads_succeeded"] and warm_res["checks"]["all_reads_succeeded"]
    writes_ok = (
        cold_res["checks"]["all_writes_eventually_succeeded"]
        and warm_res["checks"]["all_writes_eventually_succeeded"]
    )
    refs_ok = (
        cold_res["checks"]["all_created_refs_visible"]
        and warm_res["checks"]["all_created_refs_visible"]
    )
    accounted_ok = (
        cold_res["checks"]["all_issued_operations_accounted_for"]
        and warm_res["checks"]["all_issued_operations_accounted_for"]
    )

    return {
        "rounds": {"cold": cold_res, "warm": warm_res},
        "lock_retry_totals": {
            "lock_conflicts": cold_res["lock_retry_summary"]["lock_conflicts"]
            + warm_res["lock_retry_summary"]["lock_conflicts"],
            "retries": cold_res["lock_retry_summary"]["retries"] + warm_res["lock_retry_summary"]["retries"],
        },
        "checks": {
            "all_reads_succeeded": rounds_ok,
            "all_writes_eventually_succeeded": writes_ok,
            "all_created_refs_visible": refs_ok,
            "all_issued_operations_accounted_for": accounted_ok,
        },
    }


def _run_single_concurrent_round_on(
    ctx: ScenarioContext,
    repo_dir: Path,
    env: Dict[str, str],
    round_name: str,
    warmup: bool,
) -> Dict[str, Any]:
    env = dict(env)
    head = run_cli_with_retry(ctx.bin_path, ["rev-parse", "HEAD"], repo_dir, env, ctx.remaining(), seed=ctx.cfg.seed).stdout.strip()
    if warmup:
        for args in (["status", "--short"], ["log", "--oneline", "-n", "20"], ["for-each-ref"]):
            ctx.run(args, cwd=repo_dir, env_override=env)

    threads = []
    collected: List[Tuple[str, CliResult]] = []
    collect_lock = threading.Lock()
    iters = ctx.cfg.iterations
    conc = ctx.cfg.concurrency
    start_barrier = threading.Barrier(conc * 2 + 1)
    barrier_errors: List[str] = []

    def reader_worker(wid: int) -> None:
        local: List[Tuple[str, CliResult]] = []
        try:
            start_barrier.wait(timeout=ctx.remaining())
            for j in range(iters):
                ctx.remaining()
                choice = (wid + j) % 3
                if choice == 0:
                    local.append(("status", ctx.run(["status", "--short"], cwd=repo_dir, worker_id=wid, env_override=env)))
                elif choice == 1:
                    local.append(("log", ctx.run(["log", "--oneline", "-n", "20"], cwd=repo_dir, worker_id=wid, env_override=env)))
                else:
                    local.append(("for_each_ref", ctx.run(["for-each-ref", "--format=%(refname)"], cwd=repo_dir, worker_id=wid, env_override=env)))
        except Exception as exc:  # pragma: no cover - defensive thread reporting
            barrier_errors.append("reader %d: %s" % (wid, exc))
        with collect_lock:
            collected.extend(local)

    def writer_worker(wid: int) -> None:
        local: List[Tuple[str, CliResult]] = []
        try:
            start_barrier.wait(timeout=ctx.remaining())
            for j in range(iters):
                ctx.remaining()
                if (wid + j) % 2 == 0:
                    key = "sqr04.rw.w%d" % wid
                    val = "val-%d-%d" % (wid, j)
                    local.append(
                        ("config_local", ctx.run(["config", "--local", key, val], cwd=repo_dir, worker_id=100 + wid, env_override=env))
                    )
                else:
                    ref_name = "refs/heads/sqr04-rw-%s-%d-%d" % (round_name, wid, j)
                    local.append(
                        ("update_ref", ctx.run(["update-ref", ref_name, head], cwd=repo_dir, worker_id=200 + wid, env_override=env))
                    )
        except Exception as exc:  # pragma: no cover - defensive thread reporting
            barrier_errors.append("writer %d: %s" % (wid, exc))
        with collect_lock:
            collected.extend(local)

    t0 = time.monotonic()
    for w in range(conc):
        threads.append(threading.Thread(target=reader_worker, args=(w,)))
        threads.append(threading.Thread(target=writer_worker, args=(w,)))
    ctx.run_workers(threads, start_barrier)
    round_secs = time.monotonic() - t0
    if barrier_errors:
        ctx.non_lock_failures.extend(barrier_errors)

    summary = _aggregate_op_results(collected, round_secs)
    total_conflicts = sum(v["lock_conflicts"] for v in summary.values())
    total_retries = sum(v["retries"] for v in summary.values())
    max_attempts = max((v["max_attempts"] for v in summary.values()), default=0)

    refs_out = ctx.must_run(["for-each-ref", "--format=%(refname)"], cwd=repo_dir)
    listed = set(x.strip() for x in refs_out.stdout.splitlines() if x.strip())
    expected_created = set(
        "refs/heads/sqr04-rw-%s-%d-%d" % (round_name, w, j)
        for w in range(conc)
        for j in range(iters)
        if (w + j) % 2 != 0
    )
    total_expected_ops = conc * iters * 2
    received_ops = sum(v["requested"] for v in summary.values())

    return {
        "warmup_performed": warmup,
        "wall_secs": round(round_secs, 6),
        "throughput_ops_per_s": round(sum(v["success"] for v in summary.values()) / max(round_secs, 1e-6), 3),
        "operations": summary,
        "lock_retry_summary": {
            "lock_conflicts": total_conflicts,
            "retries": total_retries,
            "max_attempts_per_op": max_attempts,
        },
        "checks": {
            "all_reads_succeeded": all(
                summary.get(k, {}).get("failed", 0) == 0 for k in ("status", "log", "for_each_ref")
            ),
            "all_writes_eventually_succeeded": summary.get("config_local", {}).get("failed", 0) == 0
            and summary.get("update_ref", {}).get("failed", 0) == 0,
            "all_created_refs_visible": expected_created.issubset(listed),
            "all_issued_operations_accounted_for": received_ops == total_expected_ops,
        },
    }


def run_worktree_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    ctx.setup_committed_repo("worktree")
    wts: List[Tuple[str, Path]] = []
    setup_start = time.monotonic()
    for w in range(ctx.cfg.worktrees):
        wt_path = ctx.scenario_root / ("wt-%d" % w)
        branch = "sqr04-wt-%d" % w
        ctx.must_run(["worktree", "add", str(wt_path), "-b", branch], cwd=ctx.repo_dir)
        wts.append((branch, wt_path))
    fixture_setup_ms = (time.monotonic() - setup_start) * 1000.0
    before = measure_footprint(ctx.repo_dir)

    rounds: Dict[str, Any] = {}
    for round_name, warmup in (("cold", False), ("warm", True)):
        iters = ctx.cfg.iterations if round_name == "cold" else max(1, ctx.cfg.iterations // 2)
        if warmup:
            for args in (["status", "--short"], ["log", "--oneline", "-n", "10"], ["for-each-ref"]):
                ctx.run(args, cwd=ctx.repo_dir)

        results: List[Tuple[str, CliResult]] = []
        res_lock = threading.Lock()
        start_barrier = threading.Barrier(len(wts) + 1)

        def wt_worker(idx: int, branch_name: str, wt_dir: Path) -> None:
            local: List[Tuple[str, CliResult]] = []
            try:
                start_barrier.wait(timeout=ctx.remaining())
                for j in range(iters):
                    ctx.remaining()
                    rel = "wt-file-%d-%s-%d.txt" % (idx, round_name, j)
                    (wt_dir / rel).write_text("worktree %d round %s iter %d\n" % (idx, round_name, j), encoding="utf-8")
                    add_res = ctx.run(["add", rel], cwd=wt_dir, worker_id=idx)
                    commit_res = ctx.run(
                        ["commit", "-m", "wt %s %d %d" % (round_name, idx, j)],
                        cwd=wt_dir,
                        worker_id=idx,
                    )
                    local.append(("add", add_res))
                    local.append(("commit", commit_res))
            except Exception as exc:
                ctx.non_lock_failures.append("worktree %d: %s" % (idx, exc))
            finally:
                with res_lock:
                    results.extend(local)

        t0 = time.monotonic()
        threads = [threading.Thread(target=wt_worker, args=(i, b, p)) for i, (b, p) in enumerate(wts)]
        ctx.run_workers(threads, start_barrier)
        round_secs = time.monotonic() - t0
        summary = _aggregate_op_results(results, round_secs)
        expected_commits = len(wts) * iters
        commit_failed = summary.get("commit", {}).get("failed", 0)
        add_failed = summary.get("add", {}).get("failed", 0)
        rounds[round_name] = {
            "warmup_performed": warmup,
            "iterations_per_worktree": iters,
            "wall_secs": round(round_secs, 6),
            "throughput_commits_per_s": round(summary.get("commit", {}).get("success", 0) / max(round_secs, 1e-6), 3),
            "operations": summary,
            "expected_commits": expected_commits,
            "checks": {
                "all_adds_succeeded": add_failed == 0,
                "all_commits_succeeded": commit_failed == 0,
            },
        }

    after = measure_footprint(ctx.repo_dir)
    expected_totals: Dict[str, int] = {}
    counts_ok = True
    for branch, wt_path in wts:
        ref_count_out = ctx.must_run(["rev-list", "--count", "HEAD"], cwd=wt_path)
        actual_count = int(ref_count_out.stdout.strip())
        cold_iters = rounds["cold"]["iterations_per_worktree"]
        warm_iters = rounds["warm"]["iterations_per_worktree"]
        expected = 1 + cold_iters + warm_iters
        expected_totals[branch] = actual_count
        if actual_count != expected:
            counts_ok = False

    growth_bytes = after["backend_db_bytes"] - before["backend_db_bytes"]
    return {
        "worktree_count": len(wts),
        "fixture_setup_ms": round(fixture_setup_ms, 3),
        "rounds": rounds,
        "footprint_before_bytes": before["backend_db_bytes"],
        "footprint_after_bytes": after["backend_db_bytes"],
        "growth_bytes": growth_bytes,
        "growth_ratio": round(after["backend_db_bytes"] / max(before["backend_db_bytes"], 1), 6),
        "footprint_detail_before": before,
        "footprint_detail_after": after,
        "worktree_commit_counts": expected_totals,
        "checks": {
            "before_footprint_nonzero": before["backend_db_bytes"] > 0,
            "after_footprint_nonzero": after["backend_db_bytes"] > 0,
            "cold_worktree_ops_succeeded": all(rounds["cold"]["checks"].values()),
            "warm_worktree_ops_succeeded": all(rounds["warm"]["checks"].values()),
            "per_worktree_commit_counts_exact": counts_ok,
        },
    }


def run_capacity_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    ctx.setup_committed_repo("capacity")
    head = ctx.head_oid_value()
    before = measure_footprint(ctx.repo_dir)
    base_bytes = before["backend_db_bytes"]
    tiers_out: List[Dict[str, Any]] = []

    created = 0
    for target in ctx.cfg.capacity_tiers:
        to_add = target - created
        batch_latencies: List[float] = []
        batch_throughputs: List[float] = []
        while to_add > 0:
            n = min(BATCH_SIZE, to_add)
            lines = []
            for i in range(created, created + n):
                lines.append("create refs/heads/sqr04-cap-%08d %s\n" % (i, head))
            payload = "".join(lines)
            t0 = time.monotonic()
            res = ctx.run(
                ["update-ref", "--stdin"],
                input_text=payload,
                retry=True,
                worker_id=created,
            )
            dt_s = max(time.monotonic() - t0, 1e-6)
            if not res.ok:
                raise RuntimeError("capacity batch update-ref failed at %d: %s" % (created, res.stderr[-300:]))
            batch_latencies.append(dt_s * 1000.0)
            batch_throughputs.append(n / dt_s)
            created += n
            to_add -= n

        fp = measure_footprint(ctx.repo_dir)
        # Read-only listing after reopen in fresh CLI processes (untimed warmup excluded:
        # first read is recorded separately as cold listing).
        cold_list = ctx.run(["for-each-ref", "refs/heads/sqr04-cap-", "--format=%(refname)"], retry=True)
        cold_list_ms = cold_list.total_ms
        warm_lists: List[float] = []
        ref_lines: List[str] = []
        for _ in range(1 if ctx.cfg.quick else 3):
            r = ctx.run(["for-each-ref", "--format=%(refname)"], retry=True)
            warm_lists.append(r.total_ms)
            if not ref_lines:
                ref_lines = [x.strip() for x in r.stdout.splitlines() if x.strip()]
        cap_prefix_count = sum(1 for ref in ref_lines if ref.startswith("refs/heads/sqr04-cap-"))
        list_stats = latency_stats(warm_lists)

        growth_bytes = fp["backend_db_bytes"] - base_bytes
        marginal_bytes_per_ref = round(growth_bytes / max(created, 1), 3)
        avg_bytes_per_ref = round(fp["backend_db_bytes"] / max(created, 1), 3)
        tiers_out.append(
            {
                "target_refs": target,
                "actual_refs": cap_prefix_count,
                "created_refs_cumulative": created,
                "footprint_bytes": fp["backend_db_bytes"],
                "redb_dir_bytes": fp["redb_dir_bytes"],
                "libra_db_bytes": fp["libra_db_bytes"],
                "growth_bytes": growth_bytes,
                "cumulative_marginal_bytes_per_ref": marginal_bytes_per_ref,
                "average_db_bytes_per_ref": avg_bytes_per_ref,
                "bytes_per_ref_within_ceiling": marginal_bytes_per_ref <= CAPACITY_REF_BYTES_CEILING,
                "batch_count": len(batch_latencies),
                "batch_latency_ms": latency_stats(batch_latencies),
                "list_refs_latency_ms": list_stats,
                "cold_first_list_ms": round(cold_list_ms, 3),
                "checks": {
                    "exact_ref_count": cap_prefix_count == target,
                    "footprint_nonzero": fp["backend_db_bytes"] > 0,
                    "growth_within_ceiling": marginal_bytes_per_ref <= CAPACITY_REF_BYTES_CEILING,
                },
            }
        )

    all_tiers_ok = all(all(t["checks"].values()) for t in tiers_out)
    return {
        "baseline_footprint_bytes": base_bytes,
        "batch_size": BATCH_SIZE,
        "ref_bytes_ceiling": CAPACITY_REF_BYTES_CEILING,
        "tiers": tiers_out,
        "checks": {
            "all_tiers_exact_and_bounded": all_tiers_ok,
            "tiers_non_empty": len(tiers_out) > 0,
            "footprint_positive": all(t["footprint_bytes"] > 0 for t in tiers_out),
        },
    }


def _ctx_head_oid_value(self: ScenarioContext) -> str:
    return self.must_run(["rev-parse", "HEAD"]).stdout.strip()


ScenarioContext.head_oid_value = _ctx_head_oid_value  # type: ignore[attr-defined]


def run_queue_reopen_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    rounds = {}
    listing = ["--json", "agent", "session", "list", "--limit", "500"]
    for phase in ("cold", "warm"):
        repo, env = build_seeded_repo(ctx, ctx.scenario_root / phase, "queue")
        if phase == "warm":
            ctx.run(listing, cwd=repo, env_override=env)
        rss = []
        elapsed_ms = 0.0

        def invoke(args: List[str], body: Optional[str] = None) -> CliResult:
            nonlocal elapsed_ms
            result = ctx.run(args, cwd=repo, env_override=env, input_text=body, retry=False)
            if not result.ok:
                raise RuntimeError("%s failed: %s" % (args, result.stderr[:300]))
            elapsed_ms += result.total_ms
            rss.append(result.peak_rss_bytes)
            return result

        expected = ["sqr04-%d-%d" % (ctx.cfg.seed, i) for i in range(ctx.cfg.iterations)]
        samples = []
        for sid in expected:
            body = json.dumps({"hook_event_name": "SessionStart", "session_id": sid,
                               "cwd": str(repo.resolve())})
            samples.append(invoke(["agent", "hooks", "claude-code", "session-start"], body).total_ms)
        # The detached worker may own the drain lock. Allow it to publish
        # before comparing every page of a fresh process listing.
        private = repo / ".libra" / "private"
        lane = "queue" if ctx.backend == "redb" else "spool"
        if not (private / ("capture-" + lane)).is_dir():
            raise RuntimeError("missing capture-%s after SessionStart" % lane)
        deadline = ctx.deadline
        reopen_samples = []
        while True:
            ctx.remaining()
            invoke(["__capture-%s-drain" % lane])
            actual = []
            cursor = None
            for _ in range(1 + len(expected) // 500):
                page = invoke(listing + (["--cursor", cursor] if cursor else []))
                reopen_samples.append(page.total_ms)
                data = json.loads(page.stdout)["data"]
                actual.extend(row["session_id"] for row in data["sessions"])
                cursor = data["next_cursor"]
                if not cursor:
                    break
            if len(actual) >= len(expected):
                break
            wait_start = time.monotonic()
            time.sleep(min(0.05, max(0.0, deadline - wait_start)))
            elapsed_ms += (time.monotonic() - wait_start) * 1000
        rounds[phase] = {
            "lane": lane, "requested": len(expected), "reopened": len(actual),
            "exact_sessions": not cursor and sorted(actual) == sorted("claude__" + sid for sid in expected),
            "raw_latencies_ms": reopen_samples, "latency_ms": latency_stats(reopen_samples),
            "enqueue_raw_latencies_ms": samples, "enqueue_latency_ms": latency_stats(samples),
            "throughput_ops_per_s": len(expected) * 1000 / max(elapsed_ms, 1e-6),
            "foreground_peak_rss_bytes": max(rss) if all(rss) else None,
        }
    return {"rounds": rounds, "checks": {
        "zero_loss_or_duplicates": all(r["exact_sessions"] for r in rounds.values()),
    }}


def run_frozen_memory_query_scenario(ctx: ScenarioContext) -> Dict[str, Any]:
    term = "sqrrareterm"
    ctx.init_repo()
    ctx.must_run(["config", "--local", "user.name", "SQR04"])
    ctx.must_run(["config", "--local", "user.email", "sqr04@example.invalid"])
    (ctx.repo_dir / "fixture.txt").write_text("frozen corpus\n", encoding="utf-8")
    ctx.must_run(["add", "fixture.txt"])
    ctx.must_run(["commit", "-m", term])
    ctx.must_run(["memory", "rebuild"])
    rounds = {}
    smoke = ctx.cfg.mode == "current-smoke"
    expected = {"hit"} if ctx.backend == "sqlite" else {"LBR-MEMORY-004"}
    if smoke:
        expected.add("hit")
    for phase, count in (("cold", 1), ("warm", ctx.cfg.iterations)):
        samples, outcomes = [], []
        for _ in range(count):
            args = ["memory", "search", term, "--limit", "1"]
            if ctx.backend == "sqlite" or smoke:
                args.insert(0, "--json")
            res = ctx.run(args, retry=False, track=ctx.backend == "sqlite")
            samples.append(res.total_ms)
            outcome = "unexpected"
            if res.ok and not res.panic_detected and (ctx.backend == "sqlite" or smoke):
                hits = json.loads(res.stdout)["data"]["hits"]
                if len(hits) == 1 and hits[0]["title"] == term:
                    outcome = "hit"
            elif (ctx.backend == "redb" and res.returncode > 0 and not res.timed_out
                  and not res.panic_detected and "LBR-MEMORY-004" in (res.stderr + (res.stdout if smoke else ""))):
                outcome = "LBR-MEMORY-004"
            outcomes.append(outcome)
        rounds[phase] = {"latency_ms": latency_stats(samples), "raw_latencies_ms": samples,
                         "outcomes": outcomes}
    return {"query": term, "limit": 1, "rounds": rounds, "checks": {
        "expected_behavior": all(all(v in expected for v in r["outcomes"]) for r in rounds.values()),
    }}


SCENARIO_RUNNERS = {
    "init": run_init_scenario,
    "burst": run_burst_scenario,
    "concurrent_rw": run_concurrent_rw_scenario,
    "worktree": run_worktree_scenario,
    "capacity": run_capacity_scenario,
    "queue_reopen": run_queue_reopen_scenario,
    "frozen_memory_query": run_frozen_memory_query_scenario,
}


# ---------------------------------------------------------------------------
# Report assembly, SQR-04 comparisons, and schema validation
# ---------------------------------------------------------------------------


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def binary_identity(path: str, timeout_secs: float = 20.0, digest: Optional[str] = None) -> Dict[str, Any]:
    p = Path(path)
    digest = digest or sha256_file(path)
    with tempfile.TemporaryDirectory(prefix="sqr04-probe-") as tmp:
        cwd = Path(tmp) / "empty"
        cwd.mkdir()
        res = subprocess.run(
            [str(p.resolve()), "--version"], cwd=cwd, env=make_gc14_env(Path(tmp) / "gc14"),
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout_secs,
        )
    if res.returncode or not res.stdout.strip():
        raise ValueError("failed --version probe for %s" % path)
    return {
        "path": str(p), "sha256": digest, "size_bytes": p.stat().st_size,
        "version": res.stdout.strip().splitlines()[0][:160],
    }


def verify_inputs(cfg: BenchmarkConfig, inputs: Dict[str, Any]) -> bool:
    """Collect preflight evidence even when an artifact fails verification."""
    for key, path, flag in (("sqlite_bin", cfg.sqlite_bin, cfg.expect_sqlite_sha256),
                            ("redb_bin", cfg.redb_bin, cfg.expect_redb_sha256)):
        inputs[key] = {"path": path, "sha256": sha256_file(path), "expected_sha256": flag}
    frozen = cfg.mode == "frozen-baseline"
    if frozen:
        if cfg.frozen_manifest is not None:
            manifest = json.loads(Path(cfg.frozen_manifest).read_text(encoding="utf-8"))
            if not isinstance(manifest, dict):
                raise ValueError("frozen manifest must be a JSON object")
            for backend in ("sqlite", "redb"):
                item = inputs[backend + "_bin"]
                value = manifest.get(backend + "_sha256")
                if not isinstance(value, str) or not re.fullmatch("[a-fA-F0-9]{64}", value):
                    raise ValueError("missing or malformed manifest %s SHA-256" % backend)
                flag = item["expected_sha256"]
                if flag is not None and flag.lower() != value.lower():
                    raise ValueError("conflicting frozen %s SHA-256 values" % backend)
                item["expected_sha256"] = value
        if inputs["sqlite_bin"]["sha256"] == inputs["redb_bin"]["sha256"]:
            raise ValueError("frozen binaries must have distinct SHA-256 digests")
        for key, item in inputs.items():
            expected = item["expected_sha256"]
            if not isinstance(expected, str) or not re.fullmatch("[a-fA-F0-9]{64}", expected):
                raise ValueError("missing or malformed frozen %s SHA-256" % key)
            item["expected_sha256"] = expected.lower()
            if expected.lower() != item["sha256"]:
                raise ValueError("frozen %s SHA-256 mismatch: expected %s, actual %s" %
                                 (key, expected, item["sha256"]))
    elif cfg.mode not in ("current-smoke", "self-test"):
        raise ValueError("invalid benchmark mode")
    # Both artifacts must pass preflight before even the first version probe.
    for item in inputs.values():
        item.update(binary_identity(item["path"], cfg.timeout_secs, item["sha256"]))
    return frozen


def _safe_ratio(numerator: Any, denominator: Any) -> Optional[float]:
    if not _is_number(numerator) or not _is_number(denominator):
        return None
    if float(numerator) < 0 or float(denominator) <= 0:
        return None
    return float(numerator) / float(denominator)


def _dig(obj: Any, *keys: str) -> Any:
    cur = obj
    for key in keys:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    return cur


def build_comparisons(backends: Mapping[str, Any], scenarios: Sequence[str]) -> Dict[str, Any]:
    redb_sc = _dig(backends, "redb", "scenarios") or {}
    sqlite_sc = _dig(backends, "sqlite", "scenarios") or {}
    common_reads: Dict[str, Any] = {}
    p95_checks: List[Optional[bool]] = []
    p99_checks: List[Optional[bool]] = []

    if "concurrent_rw" in scenarios:
        for key, label in (("status", "status"), ("log", "log"), ("for_each_ref", "for-each-ref")):
            r_ops = _dig(redb_sc, "concurrent_rw", "rounds", "warm", "operations", key)
            s_ops = _dig(sqlite_sc, "concurrent_rw", "rounds", "warm", "operations", key)
            if isinstance(r_ops, dict) and isinstance(s_ops, dict):
                r_lat = r_ops.get("latency_ms") or {}
                s_lat = s_ops.get("latency_ms") or {}
                p95_r = _safe_ratio(r_lat.get("p95"), s_lat.get("p95"))
                p99_r = _safe_ratio(r_lat.get("p99"), s_lat.get("p99"))
                tp_r = _safe_ratio(r_ops.get("throughput_ops_per_s"), s_ops.get("throughput_ops_per_s"))
                ok95 = None if p95_r is None else p95_r <= SQR04_THRESHOLDS["p95_ratio_max"]
                ok99 = None if p99_r is None else p99_r <= SQR04_THRESHOLDS["p99_ratio_max"]
                p95_checks.append(ok95)
                p99_checks.append(ok99)
                common_reads[label] = {
                    "redb_p95_ms": r_lat.get("p95"),
                    "sqlite_p95_ms": s_lat.get("p95"),
                    "redb_p99_ms": r_lat.get("p99"),
                    "sqlite_p99_ms": s_lat.get("p99"),
                    "p95_ratio": p95_r,
                    "p99_ratio": p99_r,
                    "throughput_ratio": tp_r,
                    "p95_within_budget": ok95,
                    "p99_within_budget": ok99,
                }

    comparisons: Dict[str, Any] = {
        "common_reads_warm": common_reads,
        "p95_within_budget_all": all(p95_checks) if len(p95_checks) == 3 and None not in p95_checks else None,
        "p99_within_budget_all": all(p99_checks) if len(p99_checks) == 3 and None not in p99_checks else None,
    }
    if "burst" in scenarios:
        comparisons["burst_commit_warm_p95_ratio"] = _safe_ratio(
            _dig(redb_sc, "burst", "rounds", "warm", "commit", "latency_ms", "p95"),
            _dig(sqlite_sc, "burst", "rounds", "warm", "commit", "latency_ms", "p95"),
        )
        comparisons["burst_ref_warm_p95_ratio"] = _safe_ratio(
            _dig(redb_sc, "burst", "rounds", "warm", "update_ref", "latency_ms", "p95"),
            _dig(sqlite_sc, "burst", "rounds", "warm", "update_ref", "latency_ms", "p95"),
        )
    if "worktree" in scenarios:
        comparisons["worktree_commit_warm_throughput_ratio"] = _safe_ratio(
            _dig(redb_sc, "worktree", "rounds", "warm", "operations", "commit", "throughput_ops_per_s"),
            _dig(sqlite_sc, "worktree", "rounds", "warm", "operations", "commit", "throughput_ops_per_s"),
        )
        comparisons["worktree_commit_warm_p95_ratio"] = _safe_ratio(
            _dig(redb_sc, "worktree", "rounds", "warm", "operations", "commit", "latency_ms", "p95"),
            _dig(sqlite_sc, "worktree", "rounds", "warm", "operations", "commit", "latency_ms", "p95"),
        )
    required = ["p95_within_budget_all", "p99_within_budget_all"]
    if "queue_reopen" in scenarios:
        for phase in ("cold", "warm"):
            path = ("queue_reopen", "rounds", phase)
            for metric, bound, minimum in (
                ("foreground_peak_rss_bytes", "rss_ratio_max", False),
                ("throughput_ops_per_s", "p3_throughput_ratio_min", True),
            ):
                ratio = _safe_ratio(_dig(redb_sc, *path, metric), _dig(sqlite_sc, *path, metric))
                key = "queue_reopen_%s_%s" % (phase, metric)
                comparisons[key + "_ratio"] = ratio
                limit = SQR04_THRESHOLDS[bound]
                comparisons[key + "_within_budget"] = (
                    None if ratio is None else (ratio >= limit if minimum else ratio <= limit)
                )
                required.append(key + "_within_budget")
    comparisons["budget_status"] = {
        key: "measured_pass" if comparisons[key] is True else
             "measured_fail" if comparisons[key] is False else "unavailable"
        for key in required
    }
    comparisons["performance_budget_met"] = all(comparisons[key] is True for key in required)
    return comparisons


def run_benchmark(cfg: BenchmarkConfig) -> Dict[str, Any]:
    binary_info: Dict[str, Any] = {}
    try:
        frozen_identity_verified = verify_inputs(cfg, binary_info)
    except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
        message = "sqr04 preflight failed: %s" % exc
        print(message, file=sys.stderr)
        return {
            "schema": SCHEMA_ID, "schema_version": SCHEMA_VERSION, "task": "SQR-04",
            "mode": cfg.mode, "valid": False, "validation_errors": [message],
            "inputs": binary_info, "frozen_identity_verified": False,
            "thresholds": {"performance_budget_met": False}, "integrity": {"all_passed": False},
        }
    work_root = Path(tempfile.mkdtemp(prefix="sqr04-bench-", dir=os.environ.get("TMPDIR") or None))
    backends: Dict[str, Any] = {}
    fatal_errors: List[str] = []
    try:
        for backend in ("redb", "sqlite"):
            bin_path = cfg.redb_bin if backend == "redb" else cfg.sqlite_bin
            scenario_results: Dict[str, Any] = {}
            backend_non_lock_failures = 0
            backend_panics = 0
            backend_signal_exits = 0
            for scenario in cfg.scenarios:
                # Avoid bare directory component named `redb` in repo ancestor paths:
                # Libra's discovery treats a `redb` directory marker specially and
                # refuses `init` underneath it without storage-format.json.
                scenario_root = work_root / ("%s-case" % backend) / scenario
                scenario_root.mkdir(parents=True, exist_ok=True)
                ctx = ScenarioContext(backend, scenario, bin_path, cfg, scenario_root)
                runner = SCENARIO_RUNNERS[scenario]
                try:
                    sc_result = runner(ctx)
                    ctx.remaining()
                except Exception as exc:
                    sc_result = {
                        "scenario_error": "%s: %s" % (type(exc).__name__, exc),
                        "checks": {"scenario_completed": False},
                    }
                    msg = "%s/%s raised %s: %s" % (backend, scenario, type(exc).__name__, exc)
                    print("sqr04 scenario error: %s" % msg, file=sys.stderr, flush=True)
                    fatal_errors.append(msg)
                scenario_results[scenario] = sc_result
                backend_non_lock_failures += len(ctx.non_lock_failures)
                backend_panics += len(ctx.panic_failures)
                backend_signal_exits += len(ctx.signal_failures)
            # Aggregate integrity flags from scenario check dicts.
            scenario_checks_passed = True
            for s_name, s_val in scenario_results.items():
                checks = s_val.get("checks", {}) if isinstance(s_val, dict) else {}
                for k, v in checks.items():
                    if isinstance(v, bool) and not v:
                        scenario_checks_passed = False
            backends[backend] = {
                "scenarios": scenario_results,
                "summary": {
                    "non_lock_failure_count": backend_non_lock_failures,
                    "panic_count": backend_panics,
                    "signal_exit_count": backend_signal_exits,
                    "scenario_checks_passed": scenario_checks_passed,
                },
            }

        comparisons = build_comparisons(backends, cfg.scenarios)
        integrity = {
            "zero_non_lock_failures": all(b["summary"]["non_lock_failure_count"] == 0 for b in backends.values()),
            "zero_panics": all(b["summary"]["panic_count"] == 0 for b in backends.values()),
            "zero_signal_exits": all(b["summary"]["signal_exit_count"] == 0 for b in backends.values()),
            "scenario_checks_passed": all(b["summary"]["scenario_checks_passed"] for b in backends.values()),
            "scenario_exceptions": list(fatal_errors),
        }
        integrity["all_passed"] = (
            integrity["zero_non_lock_failures"]
            and integrity["zero_panics"]
            and integrity["zero_signal_exits"]
            and integrity["scenario_checks_passed"]
            and not fatal_errors
        )

        # Functional budgets also include SQR-04 P3-style zero loss on common workloads.
        perf_checks = comparisons.get("common_reads_warm", {})
        perf_budget_met = (frozen_identity_verified and integrity["all_passed"]
                           and comparisons["performance_budget_met"] is True)

        report: Dict[str, Any] = {
            "schema": SCHEMA_ID,
            "schema_version": SCHEMA_VERSION,
            "task": "SQR-04",
            "mode": cfg.mode,
            "quick": cfg.quick,
            "frozen_identity_verified": frozen_identity_verified,
            "seed": cfg.seed,
            "host": {
                "platform": platform.system(),
                "platform_release": platform.release(),
                "machine": platform.machine(),
                "python_version": platform.python_version(),
                "cpu_count": os.cpu_count(),
            },
            "inputs": {
                "redb_bin": binary_info["redb_bin"],
                "sqlite_bin": binary_info["sqlite_bin"],
                "scenarios": list(cfg.scenarios),
                "concurrency": cfg.concurrency,
                "iterations": cfg.iterations,
                "worktrees": cfg.worktrees,
                "capacity_tiers": list(cfg.capacity_tiers),
                "timeout_secs": cfg.timeout_secs,
                "batch_size": BATCH_SIZE,
                "retry": {
                    "lock_tokens": list(LOCK_ERROR_TOKENS),
                    "retry_budget_secs": RETRY_BUDGET_SECS,
                },
            },
            "thresholds": dict(SQR04_THRESHOLDS, performance_budget_met=bool(perf_budget_met), performance_checks=perf_checks),
            "backends": backends,
            "comparisons": comparisons,
            "integrity": integrity,
        }
        errors = validate_report(report)
        if errors:
            report["validation_errors"] = errors
            report["valid"] = False
        else:
            report["valid"] = True
        return report
    finally:
        if cfg.keep_temp:
            pass
        else:
            shutil.rmtree(str(work_root), ignore_errors=True)


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(float(value))


def _validate_latency_stats(node: Any, path: str, errors: List[str]) -> None:
    if not isinstance(node, dict):
        errors.append("%s must be an object" % path)
        return
    for key in ("count", "p50", "p95", "p99", "max"):
        if key not in node:
            errors.append("%s missing %s" % (path, key))
    if node.get("count", 0) == 0:
        return
    for key in ("p50", "p95", "p99", "max"):
        val = node.get(key)
        if not _is_number(val) or float(val) < 0:
            errors.append("%s.%s must be a non-negative finite number" % (path, key))


def validate_report(report: Any) -> List[str]:
    """Validate the deterministic SQR-04 report schema; returns error strings."""
    errors: List[str] = []
    if not isinstance(report, dict):
        return ["report must be a JSON object"]
    if report.get("schema") != SCHEMA_ID:
        errors.append("schema must equal %s" % SCHEMA_ID)
    if report.get("schema_version") != SCHEMA_VERSION:
        errors.append("schema_version must equal %s" % SCHEMA_VERSION)
    if not isinstance(report.get("seed"), int) or isinstance(report.get("seed"), bool):
        errors.append("seed must be an integer")
    if report.get("mode") not in ("frozen-baseline", "current-smoke", "self-test"):
        errors.append("invalid benchmark mode")

    inputs = report.get("inputs")
    scenarios: List[str] = []
    if not isinstance(inputs, dict):
        errors.append("inputs must be an object")
    else:
        raw_sc = inputs.get("scenarios")
        if not isinstance(raw_sc, list) or not raw_sc or any(s not in SCENARIO_NAMES for s in raw_sc):
            errors.append("inputs.scenarios must be a non-empty list of valid scenario names")
        else:
            scenarios = list(raw_sc)
        for k in ("concurrency", "iterations"):
            if not isinstance(inputs.get(k), int) or isinstance(inputs.get(k), bool) or inputs.get(k, 0) < 1:
                errors.append("inputs.%s must be an integer >= 1" % k)
        if not _is_number(inputs.get("timeout_secs")) or float(inputs.get("timeout_secs", 0)) <= 0:
            errors.append("inputs.timeout_secs must be a positive number")
        frozen = report.get("mode") == "frozen-baseline"
        if report.get("frozen_identity_verified") is not frozen:
            errors.append("frozen_identity_verified inconsistent with mode")
        digests = set()
        for key in ("sqlite_bin", "redb_bin"):
            digest = _dig(inputs, key, "sha256")
            if not isinstance(digest, str) or not re.fullmatch("[a-f0-9]{64}", digest):
                errors.append("invalid SHA-256 for " + key)
            else:
                digests.add(digest)
            if frozen and digest != _dig(inputs, key, "expected_sha256"):
                errors.append("frozen SHA-256 mismatch for " + key)
        if frozen and len(digests) != 2:
            errors.append("frozen digests must be distinct")

    thresholds = report.get("thresholds")
    if not isinstance(thresholds, dict):
        errors.append("thresholds must be an object")
    else:
        for tkey in ("p95_ratio_max", "p99_ratio_max", "rss_ratio_max", "p3_throughput_ratio_min"):
            if not _is_number(thresholds.get(tkey)):
                errors.append("thresholds.%s must be numeric" % tkey)
        if not isinstance(thresholds.get("performance_budget_met"), bool):
            errors.append("thresholds.performance_budget_met must be a boolean")

    backends = report.get("backends")
    if not isinstance(backends, dict) or "redb" not in backends or "sqlite" not in backends:
        errors.append("backends must contain 'redb' and 'sqlite'")
    else:
        for backend in ("redb", "sqlite"):
            bnode = backends[backend]
            if not isinstance(bnode, dict) or not isinstance(bnode.get("scenarios"), dict):
                errors.append("backends.%s.scenarios missing" % backend)
                continue
            sc_map = bnode["scenarios"]
            for sc in scenarios:
                if sc not in sc_map:
                    errors.append("backends.%s.scenarios missing %s" % (backend, sc))
                    continue
                snode = sc_map[sc]
                if not isinstance(snode, dict):
                    errors.append("backends.%s.scenarios.%s must be object" % (backend, sc))
                    continue
                if "scenario_error" in snode:
                    errors.append("scenario raised exception: %s/%s: %s" % (backend, sc, snode["scenario_error"]))
                checks = snode.get("checks")
                if not isinstance(checks, dict) or not checks or any(
                    not isinstance(v, bool) for v in checks.values()
                ):
                    errors.append("checks for %s/%s must be a non-empty bool map" % (backend, sc))
                prefix = "backends.%s.scenarios.%s" % (backend, sc)
                if sc == "init":
                    fp = snode.get("footprint", {})
                    if not isinstance(fp, dict):
                        errors.append("%s.footprint must be an object" % prefix)
                    else:
                        for fk in ("redb_dir_bytes", "libra_db_bytes"):
                            fv = fp.get(fk)
                            if not isinstance(fv, int) or isinstance(fv, bool) or fv < 0:
                                errors.append("%s.footprint.%s must be a non-negative int" % (prefix, fk))
                    rounds = snode.get("rounds", {})
                    for r in ("cold", "warm"):
                        if r not in rounds or not isinstance(rounds[r], dict):
                            errors.append("%s.rounds.%s missing" % (prefix, r))
                        else:
                            _validate_latency_stats(rounds[r].get("latency_ms"), "%s.rounds.%s.latency_ms" % (prefix, r), errors)
                elif sc in ("queue_reopen", "frozen_memory_query"):
                    for phase in ("cold", "warm"):
                        rn = _dig(snode, "rounds", phase)
                        path = "%s.rounds.%s" % (prefix, phase)
                        if not isinstance(rn, dict):
                            errors.append(path + " missing")
                            continue
                        _validate_latency_stats(rn.get("latency_ms"), path + ".latency_ms", errors)
                        if sc == "queue_reopen":
                            rss = rn.get("foreground_peak_rss_bytes")
                            if (rn.get("lane") != ("queue" if backend == "redb" else "spool")
                                    or rn.get("requested") != inputs.get("iterations")
                                    or not _is_number(rn.get("reopened"))
                                    or (rss is not None and (not _is_number(rss) or rss <= 0))
                                    or not isinstance(rn.get("exact_sessions"), bool)
                                    or not _is_number(rn.get("throughput_ops_per_s"))
                                    or "foreground_peak_rss_bytes" not in rn):
                                errors.append(path + " invalid queue measurement")
                            _validate_latency_stats(rn.get("enqueue_latency_ms"), path + ".enqueue_latency_ms", errors)
                        else:
                            outcomes = rn.get("outcomes")
                            count = 1 if phase == "cold" else inputs.get("iterations")
                            if not isinstance(outcomes, list) or len(outcomes) != count or any(
                                v not in ("hit", "LBR-MEMORY-004", "unexpected") for v in outcomes
                            ):
                                errors.append(path + " invalid outcomes")
                            elif frozen and any(v != ("hit" if backend == "sqlite" else "LBR-MEMORY-004")
                                                for v in outcomes):
                                errors.append(path + " unexpected frozen memory result")
                elif sc == "burst":
                    rounds = snode.get("rounds", {})
                    for r in ("cold", "warm"):
                        rn = rounds.get(r) if isinstance(rounds, dict) else None
                        if not isinstance(rn, dict):
                            errors.append("%s.rounds.%s missing" % (prefix, r))
                            continue
                        for kind in ("commit", "update_ref"):
                            kn = rn.get(kind, {})
                            _validate_latency_stats(kn.get("latency_ms"), "%s.rounds.%s.%s.latency_ms" % (prefix, r, kind), errors)
                elif sc == "concurrent_rw":
                    rounds = snode.get("rounds", {})
                    for r in ("cold", "warm"):
                        rn = rounds.get(r) if isinstance(rounds, dict) else None
                        if not isinstance(rn, dict) or not isinstance(rn.get("operations"), dict):
                            errors.append("%s.rounds.%s.operations missing" % (prefix, r))
                    if not isinstance(snode.get("lock_retry_totals"), dict):
                        errors.append("%s.lock_retry_totals missing" % prefix)
                elif sc == "worktree":
                    for fk in ("footprint_before_bytes", "footprint_after_bytes"):
                        v = snode.get(fk)
                        if not isinstance(v, int) or isinstance(v, bool) or v < 0:
                            errors.append("%s.%s must be non-negative int" % (prefix, fk))
                    rounds = snode.get("rounds", {})
                    for r in ("cold", "warm"):
                        rn = rounds.get(r) if isinstance(rounds, dict) else None
                        if not isinstance(rn, dict) or not isinstance(rn.get("operations"), dict):
                            errors.append("%s.rounds.%s.operations missing" % (prefix, r))
                elif sc == "capacity":
                    tiers = snode.get("tiers")
                    if not isinstance(tiers, list) or not tiers:
                        errors.append("%s.tiers must be a non-empty list" % prefix)
                    else:
                        for idx, t in enumerate(tiers):
                            if not isinstance(t, dict):
                                errors.append("%s.tiers[%d] must be object" % (prefix, idx))
                                continue
                            for tk in ("target_refs", "actual_refs", "footprint_bytes"):
                                v = t.get(tk)
                                if not isinstance(v, int) or isinstance(v, bool) or v < 0:
                                    errors.append("%s.tiers[%d].%s must be non-negative int" % (prefix, idx, tk))

    if not isinstance(report.get("comparisons"), dict):
        errors.append("comparisons must be an object")
    elif isinstance(backends, dict) and not errors:
        expected = build_comparisons(backends, scenarios)
        if report["comparisons"] != expected:
            errors.append("comparisons inconsistent with measurements")
        if thresholds["performance_budget_met"] and report.get("frozen_identity_verified") is not True:
            errors.append("performance_budget_met requires frozen identity")
        if thresholds["performance_budget_met"] and not expected["performance_budget_met"]:
            errors.append("performance_budget_met requires measured passes")
    integrity = report.get("integrity")
    if not isinstance(integrity, dict) or not isinstance(integrity.get("all_passed"), bool):
        errors.append("integrity.all_passed must be boolean")
    if "valid" in report and not isinstance(report.get("valid"), bool):
        errors.append("report.valid must be boolean when present")
    return errors


# ---------------------------------------------------------------------------
# Self-test with a temporary mock `libra` binary (no external repo/binaries)
# ---------------------------------------------------------------------------


_MOCK_LIBRA_PY = r'''#!/usr/bin/env python3
import fcntl
import json
import os
import sys
from pathlib import Path

args = [a for a in sys.argv[1:] if a not in ("--no-pager", "--color=never") and not a.startswith("--color=")]
backend = os.environ.get("LIBRA_STORAGE_BACKEND", "sqlite")
state_dir = Path(os.environ["HOME"]).parent
state_path = state_dir / "mock-state.json"
lock_path = state_dir / "mock-state.lock"

lock_fh = lock_path.open("a+")
MUTATING = ("init", "config", "add", "commit", "update-ref", "branch", "worktree")
needs_lock = args[0] in MUTATING and not (args[0] == "config" and "--get" in args)
fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX if needs_lock else fcntl.LOCK_SH)


def load():
    if state_path.exists():
        return json.loads(state_path.read_text())
    return {}


def save(st):
    tmp = state_path.with_name("mock-state.%d.json" % os.getpid())
    tmp.write_text(json.dumps(st))
    os.replace(str(tmp), str(state_path))


try:
    if not args:
        sys.exit(2)
    if args[0] == "--version":
        print("libra 0.0.0-sqr04-mock")
        sys.exit(0)

    st = load()
    cmd = args[0]

    def find_db_files():
        cur = Path.cwd().resolve()
        for candidate in [cur] + list(cur.parents):
            libra = candidate / ".libra"
            if libra.is_dir():
                out = []
                if (libra / "libra.db").is_file():
                    out.append(libra / "libra.db")
                rd = libra / "redb"
                if rd.is_dir():
                    out.extend(sorted(rd.glob("*.redb")))
                return out
        return []

    if cmd == "init":
        target = Path(args[1]).resolve() if len(args) > 1 else Path.cwd().resolve()
        libra = target / ".libra"
        libra.mkdir(parents=True, exist_ok=True)
        if backend == "redb":
            rd = libra / "redb"
            rd.mkdir(exist_ok=True)
            (rd / "git.gen-00000001.redb").write_bytes(b"r" * 8192)
            (libra / "storage-format.json").write_text(json.dumps({"backend": "redb"}))
        else:
            (libra / "libra.db").write_bytes(b"s" * 16384)
        rkey = "%s:%s" % (backend, str(target))
        repos = st.setdefault("repos", {})
        repos.setdefault(rkey, {"refs": {}, "config": {}, "commits": 0, "db_dir": str(libra)})
        save(st)
        print("Initialized mock repository")
        sys.exit(0)

    repos = st.setdefault("repos", {})
    cur_str = str(Path.cwd().resolve())
    wt_entry = None
    wt_key = None
    for wpath, entry in st.get("worktrees", {}).items():
        if cur_str == wpath or cur_str.startswith(wpath + os.sep):
            if wt_key is None or len(wpath) > len(wt_key):
                wt_key = wpath
                wt_entry = entry

    main_key = None
    for rk in repos:
        if rk.startswith(backend + ":"):
            main_key = rk
            break
    if main_key is None:
        print("mock repo not initialized", file=sys.stderr)
        sys.exit(1)
    repo = repos[main_key]
    db_files = find_db_files()

    def bump_db(n):
        targets = db_files
        if not targets and "db_dir" in repo:
            d = Path(repo["db_dir"])
            if backend == "sqlite":
                p = d / "libra.db"
            else:
                found = list((d / "redb").glob("*.redb"))
                p = found[0] if found else None
            if p is not None:
                targets = [p]
        for f in targets[:1]:
            with f.open("ab") as fh:
                fh.write(b"x" * n)

    if args[:3] == ["agent", "hooks", "claude-code"]:
        lane = "capture-queue" if backend == "redb" else "capture-spool"
        (Path(repo["db_dir"]) / "private" / lane).mkdir(parents=True, exist_ok=True)
        repo.setdefault("pending", []).append(json.load(sys.stdin)["session_id"])
        save(st)
        sys.exit(0)
    if cmd.startswith("__capture-"):
        repo.setdefault("sessions", []).extend(repo.pop("pending", []))
        save(st)
        sys.exit(0)
    if args[1:4] == ["agent", "session", "list"]:
        rows = [{"session_id": "claude__" + sid} for sid in repo.get("sessions", [])]
        print(json.dumps({"data": {"sessions": rows, "next_cursor": None}}))
        sys.exit(0)
    if args == ["memory", "rebuild"]:
        sys.exit(0)
    if "search" in args:
        if backend == "redb":
            print("Error-Code: LBR-MEMORY-004", file=sys.stderr)
            sys.exit(1)
        print(json.dumps({"data": {"hits": [{"title": "sqrrareterm"}]}}))
        sys.exit(0)

    if cmd == "config":
        rest = args[1:]
        if "--get" in rest:
            idx = rest.index("--get")
            name = rest[idx + 1]
            print(repo["config"].get(name, ""))
            sys.exit(0)
        nonflag = [a for a in rest if not a.startswith("--")]
        if len(nonflag) >= 2:
            repo["config"][nonflag[0]] = nonflag[1]
            bump_db(32)
            save(st)
            print("Set local: %s" % nonflag[0])
        sys.exit(0)

    if cmd == "add":
        bump_db(32)
        sys.exit(0)

    if cmd == "commit":
        if wt_entry is not None:
            wt_entry["commits"] += 1
            repo["refs"][wt_entry["branch"]] = "%040d" % (wt_entry["commits"] + 100)
        else:
            repo["commits"] = repo.get("commits", 0) + 1
            repo["refs"]["refs/heads/main"] = "%040d" % max(1, repo["commits"])
        bump_db(128)
        save(st)
        print("[branch abcdef1] mock commit")
        sys.exit(0)

    if cmd == "rev-parse":
        print(repo["refs"]["refs/heads/main" if args[1] == "HEAD" else args[1]])
        sys.exit(0)

    if cmd == "cat-file":
        print("commit")
        sys.exit(0)

    if cmd == "update-ref":
        if "--stdin" in args:
            data = sys.stdin.read()
            count = 0
            for line in data.splitlines():
                parts = line.split()
                if len(parts) == 3 and parts[0] in ("create", "update"):
                    repo["refs"][parts[1]] = parts[2]
                    count += 1
            bump_db(max(64, count * 64))
            save(st)
            sys.exit(0)
        pos = [a for a in args[1:] if not a.startswith("-")]
        if len(pos) >= 2:
            repo["refs"][pos[0]] = repo["refs"]["refs/heads/main"] if pos[1] == "HEAD" else pos[1]
            bump_db(128)
            save(st)
        sys.exit(0)

    if cmd == "branch":
        name = args[-1]
        repo["refs"]["refs/heads/" + name] = "1" * 40
        bump_db(64)
        save(st)
        sys.exit(0)

    if cmd == "worktree":
        if args[1] == "add":
            wt = Path(args[2]).resolve()
            wt.mkdir(parents=True, exist_ok=True)
            br = args[args.index("-b") + 1] if "-b" in args else "wt"
            full_br = "refs/heads/" + br
            repo["refs"][full_br] = "1" * 40
            st.setdefault("worktrees", {})[str(wt)] = {
                "branch": full_br,
                "commits": max(1, repo.get("commits", 1)),
            }
            save(st)
        sys.exit(0)

    if cmd == "status":
        sys.exit(0)

    if cmd == "log":
        n = 10
        if "-n" in args:
            n = int(args[args.index("-n") + 1])
        for i in range(min(n, max(1, repo.get("commits", 1)))):
            print("abcdef%d mock commit %d" % (i, i))
        sys.exit(0)

    if cmd == "rev-list":
        if "--count" not in args:
            for i in range(repo["commits"], 0, -1):
                print("%040d" % i)
        elif wt_entry is not None:
            print(wt_entry["commits"])
        else:
            print(max(1, repo.get("commits", 0)))
        sys.exit(0)

    if cmd == "for-each-ref":
        refs = sorted(repo["refs"].keys())
        prefix = None
        for a in args[1:]:
            if not a.startswith("-"):
                prefix = a
                break
        for r in refs:
            if prefix and not r.startswith(prefix):
                continue
            print(r)
        sys.exit(0)

    sys.exit(0)
finally:
    fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)
'''


def run_self_test() -> Tuple[Dict[str, Any], List[str]]:
    """Run pure unit assertions plus an end-to-end mock-backed benchmark run."""
    unit_failures: List[str] = []

    # 1. Nearest-rank percentile contract.
    s = latency_stats([40.0, 10.0, 30.0, 20.0])
    if not (s["p50"] == 20.0 and s["p95"] == 40.0 and s["max"] == 40.0):
        unit_failures.append("percentile nearest-rank mismatch: %r" % s)
    if latency_stats([])["count"] != 0 or latency_stats([7.5])["max"] != 7.5:
        unit_failures.append("empty/singleton latency_stats mismatch")

    # 2. Lock error classifier.
    if not is_lock_error(128, "Error-Code: LBR-CONFLICT-002"):
        unit_failures.append("LBR-CONFLICT-002 not classified as lock error")
    if not is_lock_error(1, "Error: database is locked"):
        unit_failures.append("database is locked not classified as lock error")
    if is_lock_error(0, "LBR-CONFLICT-002") or is_lock_error(129, "LBR-CLI-003 invalid arguments"):
        unit_failures.append("lock classifier false positive")

    # 3. GC-14 env isolation per scenario root and backend.
    tmp = Path(tempfile.mkdtemp(prefix="sqr04-selftest-", dir=os.environ.get("TMPDIR") or None))
    try:
        e1 = make_gc14_env(tmp / "sc1" / "redb", backend="redb", base_env={"HOME": "/host/home", "PATH": "/usr/bin"})
        e2 = make_gc14_env(tmp / "sc2" / "sqlite", backend="sqlite", base_env={"HOME": "/host/home", "PATH": "/usr/bin"})
        for k in ("HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "LIBRA_CONFIG_GLOBAL_DB", "LIBRA_CONFIG_SYSTEM_DB"):
            if not e1.get(k) or e1[k] == e2[k] or e1[k] == "/host/home":
                unit_failures.append("GC-14 isolation failed for key %s" % k)
        if e1.get("LIBRA_STORAGE_BACKEND") != "redb" or e2.get("LIBRA_STORAGE_BACKEND") != "sqlite":
            unit_failures.append("LIBRA_STORAGE_BACKEND pinning failed")

        # 4. Mock binary end-to-end across all scenarios on both backends.
        mock_path = tmp / "mock_libra.py"
        mock_path.write_text(_MOCK_LIBRA_PY, encoding="utf-8")
        mock_path.chmod(0o755)
        # Run through sys.executable wrapper if direct script execution is restricted on the mount.
        wrapper = tmp / "mock-libra-bin"
        wrapper.write_text('#!/bin/sh\nexec "%s" "%s" "$@"\n' % (sys.executable, mock_path), encoding="utf-8")
        wrapper.chmod(0o755)
        mock_cmd = str(wrapper)

        cfg = BenchmarkConfig(
            redb_bin=mock_cmd,
            sqlite_bin=mock_cmd,
            scenarios=list(SCENARIO_NAMES),
            concurrency=2,
            iterations=2,
            output=None,
            timeout_secs=30.0,
            worktrees=2,
            capacity_tiers=[8, 16],
            seed=DEFAULT_SEED,
            quick=True,
            mode="self-test",
        )
        report = run_benchmark(cfg)
        schema_errors = validate_report(report)
        unit_failures.extend(schema_errors)

        # Negative schema controls: validator must reject corrupted reports.
        bad1 = json.loads(json.dumps(report))
        bad1["backends"]["redb"]["scenarios"].pop("burst", None)
        if not validate_report(bad1):
            unit_failures.append("validator accepted report missing burst scenario")
        bad2 = json.loads(json.dumps(report))
        bad2["thresholds"]["p95_ratio_max"] = float("nan")
        if not validate_report(bad2):
            unit_failures.append("validator accepted NaN threshold")

        if not report["integrity"]["all_passed"]:
            unit_failures.append("mock benchmark integrity checks failed: %r" % report["integrity"])

        return report, unit_failures
    finally:
        shutil.rmtree(str(tmp), ignore_errors=True)


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def write_json_atomic(path: Path, payload: Mapping[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".tmp-%d" % os.getpid())
    with tmp.open("w", encoding="utf-8") as fh:
        json.dump(payload, fh, indent=2, sort_keys=True, allow_nan=False)
        fh.write("\n")
    os.replace(str(tmp), str(path))


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    cfg = config_from_args(args, parser)

    if cfg.mode == "self-test":
        report, failures = run_self_test()
        if cfg.output:
            write_json_atomic(Path(cfg.output), report)
        summary = {
            "self_test": "pass" if not failures and report.get("valid") else "fail",
            "schema": report["schema"],
            "seed": report["seed"],
            "integrity_all_passed": report["integrity"]["all_passed"],
            "failures": failures + report.get("validation_errors", []),
        }
        print(json.dumps(summary, sort_keys=True))
        return 0 if summary["self_test"] == "pass" else 1

    if cfg.output and any(Path(cfg.output).resolve() == Path(path).resolve()
                          for path in (cfg.sqlite_bin, cfg.redb_bin, cfg.frozen_manifest) if path):
        parser.error("--output must be separate from the benchmark inputs")
    report = run_benchmark(cfg)
    if cfg.output:
        write_json_atomic(Path(cfg.output), report)
    # Compact stdout summary always points readers to the report file.
    stdout_summary = {
        "schema": report["schema"],
        "mode": report["mode"],
        "frozen_identity_verified": report["frozen_identity_verified"],
        "valid": report.get("valid", False),
        "integrity_all_passed": report["integrity"]["all_passed"],
        "performance_budget_met": report["thresholds"]["performance_budget_met"],
        "scenarios": cfg.scenarios,
        "output": cfg.output,
        "validation_errors": report.get("validation_errors", []),
    }
    print(json.dumps(stdout_summary, sort_keys=True))
    if not report.get("valid") or not report["integrity"]["all_passed"]:
        return 1
    if cfg.enforce_budgets and not report["thresholds"]["performance_budget_met"]:
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
