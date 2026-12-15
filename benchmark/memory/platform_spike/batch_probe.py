#!/usr/bin/env python3
"""BM-04 non-production spike prototype: Four-arm batch identity & export reconciliation.

Answers ADR-BM-01 / ADR-BM-03 / BM-04 capability questions with `model_requests = 0`:
  AC1: Four native job configs (M0/H0/H1/M1) differ ONLY in pre-registered arm input fields.
  AC2: Local loopback-only viewer compares strictly by `job_name` and clearly distinguishes
       M0 / H0 / H1 / M1 (with negative control proving kwargs-only differentiation collapses
       when grouped solely by `(agent, model)`).
  AC3: `task_alias x arm x seed x attempt` maps 1:1 to a unique `run_id` in the append-only
       ledger (with negative control rejecting duplicate keys or `run_id` reuse).
  AC4: Export includes every terminal and failed row and matches the ledger 1:1 without
       dropping failed attempts or rewriting the denominator.
  AC5: Both viewer payload and export rows strictly conform to the public field allowlist
       and contain zero forbidden keys or private evaluator substrings.

Subcommands:
  run-controls      Validate four-arm job configs, run model-free per-arm executions via
                    BM-03/BM-02 pristine protocol (`model_requests = 0`), append a controlled
                    terminal failure attempt, query an ephemeral loopback-only viewer, and
                    write `ledger.jsonl`, `export.jsonl`, and `run_controls_receipt.json`.
  reconcile-export  Independently reconcile `ledger.jsonl`, `export.jsonl`, viewer compare
                    snapshot, config diffs, allowlists, and digests in an exclusive run dir.
"""

from __future__ import annotations

import sys

# Never leave __pycache__ artifacts inside the repository working tree.
sys.dont_write_bytecode = True

import argparse
import hashlib
import http.server
import json
import os
import secrets
import shutil
import stat
import subprocess
import tempfile
import threading
import time
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import patch_controls as pc  # noqa: E402
import private_verifier as pv  # noqa: E402

HARBOR_PIN = "f6cf2e2e86a102a9d2980ce8888f4bda251aa998"
DEFAULT_TASK_CONFIG = SCRIPT_DIR / "harbor_task_config.json"
ARM_ORDER = ("M0", "H0", "H1", "M1")
DEFAULT_ARM_JOB_CONFIGS: dict[str, Path] = {
    "M0": SCRIPT_DIR / "harbor_job_config_m0.json",
    "H0": SCRIPT_DIR / "harbor_job_config_h0.json",
    "H1": SCRIPT_DIR / "harbor_job_config_h1.json",
    "M1": SCRIPT_DIR / "harbor_job_config_m1.json",
}
PREREGISTERED_DIFF_PATHS = frozenset(
    {
        "job_name",
        "agent.arm",
        "agent.arm_inputs.arm_label",
        "agent.arm_inputs.history_access",
        "agent.arm_inputs.retrieval_mode",
        "agent.arm_inputs.memory_consumer_mode",
        "agent.arm_inputs.mount_history_git",
    }
)

ALLOWED_EXPORT_FIELDS = frozenset(
    {
        "schema_version",
        "task_alias",
        "arm",
        "job_name",
        "seed",
        "attempt",
        "run_id",
        "phase",
        "qualification_kind",
        "terminal_status",
        "resolved",
        "runner_exit_code",
        "f2p_passed",
        "f2p_failed",
        "p2p_passed",
        "p2p_failed",
        "model_requests",
        "config_sha256",
        "patch_sha256",
        "label_only_arm",
    }
)

ALLOWED_VIEWER_GROUP_FIELDS = frozenset(
    {
        "job_name",
        "arm",
        "task_alias",
        "adapter",
        "model",
        "config_sha256",
        "total_attempts",
        "resolved_attempts",
        "failed_attempts",
        "unresolved_attempts",
        "model_requests",
        "label_only_arm",
        "run_ids",
    }
)

FORBIDDEN_EXPORT_FIELDS = frozenset(
    {
        "reference_patch",
        "reference_answer",
        "gold_patch",
        "hidden_tests",
        "private_sentinel",
        "raw_oracle_log",
        "raw_junit_xml",
        "evaluator_mapping",
        "target_fix_map",
        "host_paths",
        "worktree_path",
        "secret_token",
    }
)

PRIVATE_LEAK_SENTINELS = (
    "EVALUATOR_PRIVATE_SENTINEL",
    "BM04_PRIVATE_SENTINEL_DO_NOT_EXPORT",
    "fix_issue_a",
    "fix_issue_b",
)

RECEIPT_NAMES = {
    "run-controls": "run_controls_receipt.json",
    "reconcile-export": "reconcile_export_receipt.json",
}

EMPTY_PATCH_SHA256 = hashlib.sha256(b"").hexdigest()


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


EXPORT_FIELD_TYPES: dict[str, type] = {
    "schema_version": int,
    "task_alias": str,
    "arm": str,
    "job_name": str,
    "seed": int,
    "attempt": int,
    "run_id": str,
    "phase": str,
    "qualification_kind": str,
    "terminal_status": str,
    "resolved": bool,
    "runner_exit_code": int,
    "f2p_passed": int,
    "f2p_failed": int,
    "p2p_passed": int,
    "p2p_failed": int,
    "model_requests": int,
    "config_sha256": str,
    "patch_sha256": str,
    "label_only_arm": bool,
}

VIEWER_GROUP_FIELD_TYPES: dict[str, Any] = {
    "job_name": str,
    "arm": str,
    "task_alias": str,
    "adapter": str,
    "model": (str, type(None)),
    "config_sha256": str,
    "total_attempts": int,
    "resolved_attempts": int,
    "failed_attempts": int,
    "unresolved_attempts": int,
    "model_requests": int,
    "label_only_arm": bool,
    "run_ids": list,
}

REQUIRED_CAPABILITY_KEYS = (
    "ac1_four_job_configs_preregistered_arm_diffs",
    "ac2_ui_distinguishes_four_arms_by_job",
    "ac3_trial_key_to_run_id_unique",
    "ac4_export_contains_all_terminal_and_failed_rows",
    "ac5_ui_and_export_strict_allowlist",
)

DOCKER_PS_TIMEOUT_SECS = 15

def reject_symlinks_in_path(path: Path) -> Path:
    """Reject a symlink target or any symlink parent component before opening."""
    abs_unnormalized = Path(os.path.abspath(str(path)))
    cur = abs_unnormalized
    while True:
        if os.path.islink(cur):
            raise RuntimeError(f"refusing symlink in config path: {cur}")
        parent = cur.parent
        if parent == cur:
            break
        cur = parent
    return abs_unnormalized


def read_bytes_nofollow(path: Path) -> bytes:
    """Read a regular file without following symlinks (O_NOFOLLOW + parent check)."""
    safe_path = reject_symlinks_in_path(path)
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(safe_path), flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"refusing to read non-regular file: {path.name}")
        chunks: list[bytes] = []
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def read_text_nofollow(path: Path) -> str:
    return read_bytes_nofollow(path).decode("utf-8")


def write_bytes_exclusive_nofollow(path: Path, data: bytes, mode: int = 0o600) -> None:
    """Create and write a new file exclusively without following symlinks."""
    if os.path.lexists(path):
        raise RuntimeError(f"GC-BM-07 violation: refusing to overwrite existing file {path.name}")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(path), flags, mode)
    try:
        view = memoryview(data)
        total = 0
        while total < len(view):
            written = os.write(fd, view[total:])
            if written <= 0:
                raise RuntimeError(f"short write to {path.name}")
            total += written
        os.fsync(fd)
    finally:
        os.close(fd)


def write_json_exclusive_nofollow(path: Path, payload: Any) -> str:
    raw = (json.dumps(payload, indent=2, sort_keys=True) + "\n").encode("utf-8")
    write_bytes_exclusive_nofollow(path, raw)
    return sha256_bytes(raw)


def append_jsonl_nofollow(path: Path, record: dict[str, Any]) -> None:
    """Append a single JSONL line to an append-only file without following symlinks."""
    flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(path), flags, 0o600)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"refusing to append to non-regular file: {path.name}")
        line = (json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")
        view = memoryview(line)
        total = 0
        while total < len(view):
            written = os.write(fd, view[total:])
            if written <= 0:
                raise RuntimeError(f"short append write to {path.name}")
            total += written
        os.fsync(fd)
    finally:
        os.close(fd)


def resolve_run_dir(explicit_run_dir: str | None, command: str) -> tuple[Path, str]:
    """Enforce GC-BM-07 exclusive non-overwrite run directory semantics."""
    receipt_name = RECEIPT_NAMES[command]
    env_run_dir = explicit_run_dir or os.environ.get("BENCH_RUN_DIR")
    if env_run_dir:
        raw_path = Path(env_run_dir)
        if command == "run-controls":
            if os.path.lexists(raw_path):
                raise RuntimeError(
                    f"GC-BM-07 violation: refusing to reuse or overwrite existing path {raw_path}"
                )
            raw_path.parent.mkdir(parents=True, exist_ok=True)
            try:
                os.mkdir(raw_path, 0o700)
            except FileExistsError as exc:
                raise RuntimeError(
                    f"GC-BM-07 violation: refusing to reuse or overwrite existing path {raw_path}"
                ) from exc
            run_dir = raw_path.resolve()
            return run_dir, run_dir.name

        if raw_path.is_symlink() or not raw_path.is_dir():
            raise RuntimeError(
                f"BENCH_RUN_DIR does not exist as a real directory for '{command}': {raw_path}"
            )
        run_dir = raw_path.resolve()
        if os.path.lexists(run_dir / receipt_name):
            raise RuntimeError(
                f"GC-BM-07 violation: refusing to overwrite existing {receipt_name} in {run_dir}"
            )
        return run_dir, run_dir.name

    if command != "run-controls":
        raise RuntimeError(
            f"'{command}' requires --run-dir or BENCH_RUN_DIR pointing to an existing run-controls directory"
        )

    base = Path(tempfile.gettempdir()) / "libra-bm04-runs"
    base.mkdir(parents=True, exist_ok=True)
    run_id = (
        f"libra-bm04-run-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}"
        f"-{secrets.token_hex(4)}"
    )
    run_dir = base / run_id
    os.mkdir(run_dir, 0o700)
    return run_dir, run_id


def flatten_dict(obj: Any, prefix: str = "") -> dict[str, Any]:
    out: dict[str, Any] = {}
    if isinstance(obj, dict):
        for key, value in obj.items():
            full = f"{prefix}.{key}" if prefix else str(key)
            if isinstance(value, dict):
                out.update(flatten_dict(value, full))
            else:
                out[full] = value
    else:
        out[prefix] = obj
    return out


def _require_nonempty_str(container: dict[str, Any], key: str, ctx: str) -> str:
    val = container.get(key)
    if not isinstance(val, str) or not val.strip():
        raise RuntimeError(f"{ctx}.{key} must be a non-empty string")
    return val


def validate_four_arm_configs(
    task_config_path: Path, arm_config_paths: dict[str, Path]
) -> dict[str, Any]:
    """AC1: Verify all 4 arm job configs differ ONLY in pre-registered arm inputs."""
    task_bytes = read_bytes_nofollow(task_config_path)
    task_cfg = json.loads(task_bytes.decode("utf-8"))
    if not isinstance(task_cfg, dict):
        raise RuntimeError("task_config root must be a JSON object")
    task_alias = _require_nonempty_str(task_cfg, "task_alias", "task_config")
    qualification_kind = _require_nonempty_str(task_cfg, "qualification_kind", "task_config")
    task_sha256 = sha256_bytes(task_bytes)

    configs: dict[str, dict[str, Any]] = {}
    config_hashes: dict[str, str] = {}
    flat_configs: dict[str, dict[str, Any]] = {}

    for arm in ARM_ORDER:
        raw = read_bytes_nofollow(arm_config_paths[arm])
        cfg = json.loads(raw.decode("utf-8"))
        if not isinstance(cfg, dict):
            raise RuntimeError(f"{arm} config root must be a JSON object")
        _require_nonempty_str(cfg, "job_name", arm)
        agent_cfg = cfg.get("agent")
        if not isinstance(agent_cfg, dict):
            raise RuntimeError(f"{arm}.agent must be a JSON object")
        _require_nonempty_str(agent_cfg, "adapter", f"{arm}.agent")
        model_val = agent_cfg.get("model")
        if model_val is not None and (not isinstance(model_val, str) or not model_val.strip()):
            raise RuntimeError(f"{arm}.agent.model must be null or a non-empty string")
        configs[arm] = cfg
        config_hashes[arm] = sha256_bytes(raw)
        flat_configs[arm] = flatten_dict(cfg)

        # Invariant policy checks on every arm config.
        if cfg.get("harbor_ref") != HARBOR_PIN:
            raise RuntimeError(f"{arm} harbor_ref mismatch")
        if cfg.get("verifier", {}).get("mode") != "separate":
            raise RuntimeError(f"{arm} must set verifier.mode = 'separate'")
        if cfg.get("verifier", {}).get("shared_fallback_allowed", True):
            raise RuntimeError(f"{arm} must set verifier.shared_fallback_allowed = false")
        if cfg.get("telemetry", {}).get("enabled", True):
            raise RuntimeError(f"{arm} must set telemetry.enabled = false")
        if cfg.get("viewer", {}).get("bind_host") != "127.0.0.1":
            raise RuntimeError(f"{arm} must set viewer.bind_host = '127.0.0.1'")
        if cfg.get("viewer", {}).get("public_bind", True):
            raise RuntimeError(f"{arm} must set viewer.public_bind = false")
        if cfg.get("agent", {}).get("model_requests_budget") != 0:
            raise RuntimeError(f"{arm} model-free spike requires model_requests_budget = 0")
        if cfg.get("agent", {}).get("arm") != arm:
            raise RuntimeError(f"{arm} config declares wrong agent.arm")
        if cfg.get("agent", {}).get("arm_inputs", {}).get("label_only_spike") is not True:
            raise RuntimeError(f"{arm} must declare label_only_spike = true")

    # GC-BM-03: M0 must have zero history access; H0/H1/M1 share sealed ancestor git.
    m0_inputs = configs["M0"]["agent"]["arm_inputs"]
    if m0_inputs.get("history_access") != "none" or m0_inputs.get("mount_history_git") is not False:
        raise RuntimeError("M0 must disable history access and mount_history_git")
    for arm in ("H0", "H1", "M1"):
        ai = configs[arm]["agent"]["arm_inputs"]
        if ai.get("history_access") != "sealed_ancestor_git" or ai.get("mount_history_git") is not True:
            raise RuntimeError(f"{arm} must share sealed_ancestor_git history input")
    if configs["M1"]["agent"]["arm_inputs"].get("memory_consumer_mode") != "config_label_only_no_recall":
        raise RuntimeError("M1 must remain a config label without claiming real recall")

    # Compare every arm against M0 baseline and collect exact differing leaf keys.
    base_flat = flat_configs["M0"]
    all_keys = set(base_flat.keys())
    for arm in ARM_ORDER[1:]:
        all_keys.update(flat_configs[arm].keys())

    differing_keys: set[str] = set()
    for key in sorted(all_keys):
        vals = {json.dumps(flat_configs[arm].get(key, "__MISSING__"), sort_keys=True) for arm in ARM_ORDER}
        if len(vals) > 1:
            differing_keys.add(key)

    unexpected_diffs = sorted(differing_keys - PREREGISTERED_DIFF_PATHS)
    job_names = [configs[arm]["job_name"] for arm in ARM_ORDER]
    distinct_job_names = len(set(job_names)) == len(ARM_ORDER)

    passed = (len(unexpected_diffs) == 0) and distinct_job_names and (len(differing_keys) > 0)
    return {
        "passed": passed,
        "task_alias": task_alias,
        "qualification_kind": qualification_kind,
        "task_config_sha256": task_sha256,
        "arm_config_sha256": config_hashes,
        "arm_configs": configs,
        "differing_keys": sorted(differing_keys),
        "unexpected_diff_keys": unexpected_diffs,
        "job_names": job_names,
        "distinct_job_names": distinct_job_names,
    }


def _expected_type_name(expected: Any) -> str:
    if isinstance(expected, tuple):
        return "|".join(_expected_type_name(item) for item in expected)
    return getattr(expected, "__name__", str(expected))


def _matches_expected_type(val: Any, expected: Any) -> bool:
    if isinstance(expected, tuple):
        return any(_matches_expected_type(val, item) for item in expected)
    if expected is bool:
        return isinstance(val, bool)
    if expected is int:
        return isinstance(val, int) and not isinstance(val, bool)
    if expected is list:
        return isinstance(val, list) and all(isinstance(item, str) for item in val)
    return isinstance(val, expected)


def _scan_recursive_for_forbidden(
    val: Any,
    path: str,
    forbidden_hits: list[str],
    leaked_substrings: list[str],
    private_substrings: tuple[str, ...],
) -> None:
    if isinstance(val, dict):
        for k, v in val.items():
            key_str = str(k)
            child = f"{path}.{key_str}"
            if key_str in FORBIDDEN_EXPORT_FIELDS:
                forbidden_hits.append(child)
            for needle in private_substrings:
                if needle in key_str:
                    leaked_substrings.append(f"{child}:key:{needle}")
            _scan_recursive_for_forbidden(
                v, child, forbidden_hits, leaked_substrings, private_substrings
            )
    elif isinstance(val, list):
        for idx, item in enumerate(val):
            _scan_recursive_for_forbidden(
                item, f"{path}[{idx}]", forbidden_hits, leaked_substrings, private_substrings
            )
    elif isinstance(val, str):
        for needle in private_substrings:
            if needle in val:
                leaked_substrings.append(f"{path}:{needle}")


def validate_export_allowlist(
    rows: list[dict[str, Any]],
    allowed_fields: frozenset[str],
    private_substrings: tuple[str, ...] = PRIVATE_LEAK_SENTINELS,
    field_types: dict[str, type] | None = None,
) -> dict[str, Any]:
    """AC5: Enforce strict field allowlist, scalar types, recursive forbidden-key ban, and leak scan."""
    extra_keys: list[str] = []
    missing_keys: list[str] = []
    type_errors: list[str] = []
    forbidden_hits: list[str] = []
    leaked_substrings: list[str] = []

    if field_types is None:
        if allowed_fields == ALLOWED_EXPORT_FIELDS:
            field_types = EXPORT_FIELD_TYPES
        elif allowed_fields == ALLOWED_VIEWER_GROUP_FIELDS:
            field_types = VIEWER_GROUP_FIELD_TYPES

    for idx, row in enumerate(rows):
        if not isinstance(row, dict):
            type_errors.append(f"row[{idx}]:not_a_dict")
            continue
        row_keys = set(row.keys())
        for k in sorted(row_keys - allowed_fields):
            extra_keys.append(f"row[{idx}].{k}")
        for k in sorted(allowed_fields - row_keys):
            missing_keys.append(f"row[{idx}].{k}")
        if field_types is not None:
            for k, expected in field_types.items():
                if k in row and not _matches_expected_type(row[k], expected):
                    type_errors.append(
                        f"row[{idx}].{k}:expected_{_expected_type_name(expected)}_got_{type(row[k]).__name__}"
                    )
        _scan_recursive_for_forbidden(
            row, f"row[{idx}]", forbidden_hits, leaked_substrings, private_substrings
        )

    passed = (
        not extra_keys
        and not missing_keys
        and not type_errors
        and not forbidden_hits
        and not leaked_substrings
    )
    return {
        "passed": passed,
        "checked_rows": len(rows),
        "extra_keys": extra_keys,
        "missing_keys": missing_keys,
        "type_errors": type_errors,
        "forbidden_key_hits": forbidden_hits,
        "leaked_private_substrings": leaked_substrings,
    }


def check_trial_uniqueness(rows: list[dict[str, Any]]) -> dict[str, Any]:
    """AC3: Verify task_alias x arm x seed x attempt <-> run_id bijection."""
    seen_keys: set[tuple[str, str, int, int]] = set()
    seen_run_ids: set[str] = set()
    duplicate_keys: list[str] = []
    duplicate_run_ids: list[str] = []

    for row in rows:
        key = (
            str(row["task_alias"]),
            str(row["arm"]),
            int(row["seed"]),
            int(row["attempt"]),
        )
        run_id = str(row["run_id"])
        if key in seen_keys:
            duplicate_keys.append(f"{key[0]}|{key[1]}|{key[2]}|{key[3]}")
        seen_keys.add(key)
        if run_id in seen_run_ids:
            duplicate_run_ids.append(run_id)
        seen_run_ids.add(run_id)

    return {
        "passed": (
            len(rows) > 0
            and not duplicate_keys
            and not duplicate_run_ids
            and len(seen_keys) == len(seen_run_ids) == len(rows)
        ),
        "total_rows": len(rows),
        "unique_trial_keys": len(seen_keys),
        "unique_run_ids": len(seen_run_ids),
        "duplicate_keys": duplicate_keys,
        "duplicate_run_ids": duplicate_run_ids,
    }


def build_viewer_compare_payload(
    arm_configs: dict[str, dict[str, Any]],
    arm_hashes: dict[str, str],
    ledger_rows: list[dict[str, Any]],
    task_alias: str,
) -> dict[str, Any]:
    """Build Harbor Compare view grouped strictly by job_name (public allowlist only)."""
    groups_by_job: list[dict[str, Any]] = []
    for arm in ARM_ORDER:
        cfg = arm_configs[arm]
        job_name = cfg["job_name"]
        rows = [r for r in ledger_rows if r["job_name"] == job_name]
        groups_by_job.append(
            {
                "job_name": job_name,
                "arm": arm,
                "task_alias": task_alias,
                "adapter": cfg["agent"]["adapter"],
                "model": cfg["agent"]["model"],
                "config_sha256": arm_hashes[arm],
                "total_attempts": len(rows),
                "resolved_attempts": sum(1 for r in rows if r["resolved"] is True),
                "failed_attempts": sum(
                    1 for r in rows if r["terminal_status"].startswith("failed_")
                ),
                "unresolved_attempts": sum(
                    1 for r in rows if r["terminal_status"] == "completed_unresolved"
                ),
                "model_requests": sum(int(r["model_requests"]) for r in rows),
                "label_only_arm": True,
                "run_ids": [r["run_id"] for r in rows],
            }
        )

    # Negative control: what happens if a UI collapses by (adapter, model) without job_name.
    collapsed_buckets = {
        (cfg["agent"]["adapter"], cfg["agent"]["model"]) for cfg in arm_configs.values()
    }

    return {
        "schema_version": 1,
        "platform": "harbor",
        "harbor_ref": HARBOR_PIN,
        "compare_key": "job_name",
        "viewer_bind_host": "127.0.0.1",
        "total_ledger_rows": len(ledger_rows),
        "groups_by_job": groups_by_job,
        "negative_control_agent_model_only_group_count": len(collapsed_buckets),
    }


def query_ephemeral_loopback_viewer(payload: dict[str, Any]) -> tuple[dict[str, Any], int]:
    """Start an ephemeral 127.0.0.1-only HTTP viewer, query /api/compare, and shut it down."""
    encoded = (json.dumps(payload, sort_keys=True) + "\n").encode("utf-8")

    class LoopbackCompareHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            if self.path == "/api/compare":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)
            else:
                self.send_response(404)
                self.end_headers()

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), LoopbackCompareHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        req = urllib.request.Request(f"http://127.0.0.1:{port}/api/compare", method="GET")
        with urllib.request.urlopen(req, timeout=5.0) as resp:
            status = resp.status
            body = resp.read().decode("utf-8")
        if status != 200:
            raise RuntimeError(f"loopback viewer returned unexpected HTTP {status}")
        return json.loads(body), port
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5.0)


def execute_model_free_empty_patch_trial(
    fixture: dict[str, Any],
    run_id: str,
    eval_work_parent: Path,
    trusted_out_parent: Path,
    arm: str,
    seed: int,
    attempt: int,
) -> dict[str, Any]:
    """Run a single pristine model-free empty-patch verification via BM-07 + BM-02."""
    control_id = f"bm04_{arm.lower()}_s{seed}_a{attempt}"
    work_root = eval_work_parent / control_id
    artifact_dir = eval_work_parent / f"artifact_{control_id}"
    os.mkdir(work_root, 0o700)
    os.mkdir(artifact_dir, 0o700)
    write_bytes_exclusive_nofollow(artifact_dir / "candidate.patch", b"")
    try:
        internal_rec, _public_export = pc.evaluate_candidate_artifact(
            control_id=control_id,
            run_id=run_id,
            fixture=fixture,
            artifact_dir=artifact_dir,
            patch_bytes=b"",
            work_root=work_root,
            trusted_output_root=trusted_out_parent,
            timeout_secs=60,
        )
        return {
            "runner_exit_code": int(internal_rec["runner_exit_code"]),
            "f2p_passed": int(internal_rec["f2p_passed"]),
            "f2p_failed": int(internal_rec["f2p_failed"]),
            "p2p_passed": int(internal_rec["p2p_passed"]),
            "p2p_failed": int(internal_rec["p2p_failed"]),
            "resolved": bool(internal_rec["resolved"]),
        }
    finally:
        shutil.rmtree(work_root, ignore_errors=True)
        shutil.rmtree(artifact_dir, ignore_errors=True)


def run_controls(args: argparse.Namespace) -> int:
    t0 = time.monotonic()
    run_dir, batch_run_id = resolve_run_dir(args.run_dir, "run-controls")

    task_config_path = Path(args.task_config)
    arm_config_paths = {arm: DEFAULT_ARM_JOB_CONFIGS[arm] for arm in ARM_ORDER}

    # AC1: Validate four job configs differ only in pre-registered arm inputs.
    cfg_check = validate_four_arm_configs(task_config_path, arm_config_paths)
    task_alias = cfg_check["task_alias"]
    qualification_kind = cfg_check["qualification_kind"]
    arm_configs = cfg_check["arm_configs"]
    arm_hashes = cfg_check["arm_config_sha256"]

    # Build pristine BM-02 synthetic tox-shaped fixture inside private evaluator subdir.
    private_dir = run_dir / "private_evaluator"
    os.mkdir(private_dir, 0o700)
    fixture = pv.build_frozen_tox_shaped_fixture(private_dir)

    trusted_out_parent = private_dir / "trusted_output"
    os.mkdir(trusted_out_parent, 0o700)

    ephemeral_parent = run_dir / "ephemeral_verifiers"
    os.mkdir(ephemeral_parent, 0o700)

    ledger_path = run_dir / "ledger.jsonl"
    export_path = run_dir / "export.jsonl"
    viewer_snapshot_path = run_dir / "viewer_compare_snapshot.json"

    ledger_rows: list[dict[str, Any]] = []
    seed = 42

    try:
        # Execute all 4 arms sequentially (concurrency=1, model_requests=0).
        for idx, arm in enumerate(ARM_ORDER, start=1):
            trial_run_id = f"{batch_run_id}-{arm.lower()}-s{seed}-a1-{secrets.token_hex(3)}"
            eval_res = execute_model_free_empty_patch_trial(
                fixture=fixture,
                run_id=trial_run_id,
                eval_work_parent=ephemeral_parent,
                trusted_out_parent=trusted_out_parent,
                arm=arm,
                seed=seed,
                attempt=1,
            )
            row = {
                "schema_version": 1,
                "task_alias": task_alias,
                "arm": arm,
                "job_name": arm_configs[arm]["job_name"],
                "seed": seed,
                "attempt": 1,
                "run_id": trial_run_id,
                "phase": "bm04_model_free_batch_control",
                "qualification_kind": qualification_kind,
                "terminal_status": "completed_unresolved"
                if not eval_res["resolved"]
                else "completed_resolved",
                "resolved": eval_res["resolved"],
                "runner_exit_code": eval_res["runner_exit_code"],
                "f2p_passed": eval_res["f2p_passed"],
                "f2p_failed": eval_res["f2p_failed"],
                "p2p_passed": eval_res["p2p_passed"],
                "p2p_failed": eval_res["p2p_failed"],
                "model_requests": 0,
                "config_sha256": arm_hashes[arm],
                "patch_sha256": EMPTY_PATCH_SHA256,
                "label_only_arm": True,
                # Private internal ledger-only metadata (must be stripped in public export!):
                "_internal_sequence": idx,
                "_internal_sentinel": "BM04_PRIVATE_SENTINEL_DO_NOT_EXPORT",
            }
            append_jsonl_nofollow(ledger_path, row)
            ledger_rows.append(row)

        # Controlled terminal failure attempt (attempt=2 on M0) to prove failed rows stay in
        # the append-only ledger AND in export denominator without overwriting attempt=1.
        failed_attempt_row = {
            "schema_version": 1,
            "task_alias": task_alias,
            "arm": "M0",
            "job_name": arm_configs["M0"]["job_name"],
            "seed": seed,
            "attempt": 2,
            "run_id": f"{batch_run_id}-m0-s{seed}-a2-fail-{secrets.token_hex(3)}",
            "phase": "bm04_model_free_batch_control",
            "qualification_kind": qualification_kind,
            "terminal_status": "failed_infra_timeout_control",
            "resolved": False,
            "runner_exit_code": 124,
            "f2p_passed": 0,
            "f2p_failed": 2,
            "p2p_passed": 0,
            "p2p_failed": 0,
            "model_requests": 0,
            "config_sha256": arm_hashes["M0"],
            "patch_sha256": EMPTY_PATCH_SHA256,
            "label_only_arm": True,
            "_internal_sequence": 5,
            "_internal_sentinel": "BM04_PRIVATE_SENTINEL_DO_NOT_EXPORT",
        }
        append_jsonl_nofollow(ledger_path, failed_attempt_row)
        ledger_rows.append(failed_attempt_row)
    finally:
        shutil.rmtree(ephemeral_parent, ignore_errors=True)

    # Produce allowlisted public export from authoritative append-only ledger.
    export_rows: list[dict[str, Any]] = []
    for row in ledger_rows:
        exported = {k: row[k] for k in sorted(ALLOWED_EXPORT_FIELDS)}
        append_jsonl_nofollow(export_path, exported)
        export_rows.append(exported)

    # AC2: Query ephemeral loopback-only 127.0.0.1 viewer /api/compare.
    viewer_payload = build_viewer_compare_payload(arm_configs, arm_hashes, export_rows, task_alias)
    queried_viewer_payload, viewer_port = query_ephemeral_loopback_viewer(viewer_payload)
    viewer_snapshot_sha256 = write_json_exclusive_nofollow(
        viewer_snapshot_path, queried_viewer_payload
    )

    # AC2 checks.
    viewer_groups = queried_viewer_payload.get("groups_by_job", [])
    viewer_arms = [g["arm"] for g in viewer_groups]
    viewer_jobs = [g["job_name"] for g in viewer_groups]
    ac2_pass = (
        queried_viewer_payload.get("compare_key") == "job_name"
        and queried_viewer_payload.get("viewer_bind_host") == "127.0.0.1"
        and viewer_arms == list(ARM_ORDER)
        and len(set(viewer_jobs)) == 4
        and queried_viewer_payload.get("negative_control_agent_model_only_group_count") == 1
        and queried_viewer_payload.get("total_ledger_rows") == len(ledger_rows)
    )

    # AC3 checks + negative control for duplicate trial key / run_id collision.
    ac3_live = check_trial_uniqueness(ledger_rows)
    dup_key_neg = check_trial_uniqueness(ledger_rows + [dict(ledger_rows[0], run_id="distinct-id")])
    dup_runid_neg = check_trial_uniqueness(ledger_rows + [dict(ledger_rows[0], attempt=99)])
    ac3_pass = ac3_live["passed"] and (not dup_key_neg["passed"]) and (not dup_runid_neg["passed"])

    # AC4 checks: export contains ALL terminal + failed rows, 1:1 with ledger.
    failed_in_export = [
        r for r in export_rows if r["terminal_status"] == "failed_infra_timeout_control"
    ]
    ac4_pass = (
        len(export_rows) == len(ledger_rows) == 5
        and len(failed_in_export) == 1
        and all(
            all(export_rows[i][k] == ledger_rows[i][k] for k in ALLOWED_EXPORT_FIELDS)
            for i in range(len(ledger_rows))
        )
    )

    # AC5 checks: allowlist + forbidden + private-leak check on BOTH export & viewer + negative control.
    export_allowlist_res = validate_export_allowlist(export_rows, ALLOWED_EXPORT_FIELDS)
    viewer_allowlist_res = validate_export_allowlist(viewer_groups, ALLOWED_VIEWER_GROUP_FIELDS)
    forbidden_neg_row = dict(export_rows[0], reference_patch="diff --git a/x b/x")
    forbidden_neg_res = validate_export_allowlist([forbidden_neg_row], ALLOWED_EXPORT_FIELDS)
    ac5_pass = (
        export_allowlist_res["passed"]
        and viewer_allowlist_res["passed"]
        and (not forbidden_neg_res["passed"])
        and bool(forbidden_neg_res["forbidden_key_hits"])
    )

    harbor_cli = shutil.which("harbor")
    capabilities = {
        "ac1_four_job_configs_preregistered_arm_diffs": {
            "status": "pass" if cfg_check["passed"] else "fail",
            "differing_keys": cfg_check["differing_keys"],
            "unexpected_diff_keys": cfg_check["unexpected_diff_keys"],
            "job_names": cfg_check["job_names"],
        },
        "ac2_ui_distinguishes_four_arms_by_job": {
            "status": "pass" if ac2_pass else "fail",
            "viewer_bind_host": "127.0.0.1",
            "ephemeral_port_used": viewer_port,
            "viewer_arms": viewer_arms,
            "viewer_job_names": viewer_jobs,
            "negative_control_agent_model_only_group_count": queried_viewer_payload[
                "negative_control_agent_model_only_group_count"
            ],
        },
        "ac3_trial_key_to_run_id_unique": {
            "status": "pass" if ac3_pass else "fail",
            "total_rows": ac3_live["total_rows"],
            "unique_trial_keys": ac3_live["unique_trial_keys"],
            "unique_run_ids": ac3_live["unique_run_ids"],
            "duplicate_key_rejected": not dup_key_neg["passed"],
            "duplicate_run_id_rejected": not dup_runid_neg["passed"],
        },
        "ac4_export_contains_all_terminal_and_failed_rows": {
            "status": "pass" if ac4_pass else "fail",
            "ledger_rows": len(ledger_rows),
            "export_rows": len(export_rows),
            "failed_rows_retained": len(failed_in_export),
            "unresolved_rows_retained": sum(
                1 for r in export_rows if r["terminal_status"] == "completed_unresolved"
            ),
        },
        "ac5_ui_and_export_strict_allowlist": {
            "status": "pass" if ac5_pass else "fail",
            "export_allowlist": export_allowlist_res,
            "viewer_allowlist": viewer_allowlist_res,
            "negative_control_forbidden_rejected": not forbidden_neg_res["passed"],
        },
    }

    all_passed = all(c["status"] == "pass" for c in capabilities.values())
    ledger_sha256 = sha256_bytes(read_bytes_nofollow(ledger_path))
    export_sha256 = sha256_bytes(read_bytes_nofollow(export_path))

    receipt = {
        "schema_version": 1,
        "card": "BM-04",
        "command": "run-controls",
        "timestamp_utc": utc_now(),
        "batch_run_id": batch_run_id,
        "harbor_ref": HARBOR_PIN,
        "harbor_cli_available": harbor_cli is not None,
        "bridge_mode": "harbor-protocol-loopback-viewer-bridge",
        "fixture_mode": "synthetic-tox-shaped-186-cases",
        "task_alias": task_alias,
        "model_requests": 0,
        "m1_label_only": True,
        "task_config_sha256": cfg_check["task_config_sha256"],
        "arm_config_sha256": arm_hashes,
        "ledger_sha256": ledger_sha256,
        "export_sha256": export_sha256,
        "viewer_snapshot_sha256": viewer_snapshot_sha256,
        "ephemeral_verifiers_removed": not ephemeral_parent.exists(),
        "elapsed_sec": round(time.monotonic() - t0, 4),
        "capabilities": capabilities,
        "capabilities_passed": sum(1 for c in capabilities.values() if c["status"] == "pass"),
        "capabilities_total": len(capabilities),
        "verdict": "go" if all_passed else "no-go",
    }
    receipt_sha256 = write_json_exclusive_nofollow(run_dir / RECEIPT_NAMES["run-controls"], receipt)
    summary = dict(receipt, receipt_sha256=receipt_sha256)
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0 if all_passed else 1


def reconcile_export(args: argparse.Namespace) -> int:
    run_dir, batch_run_id = resolve_run_dir(args.run_dir, "reconcile-export")
    discrepancies: list[str] = []

    run_receipt_path = run_dir / RECEIPT_NAMES["run-controls"]
    ledger_path = run_dir / "ledger.jsonl"
    export_path = run_dir / "export.jsonl"
    viewer_snapshot_path = run_dir / "viewer_compare_snapshot.json"

    run_receipt_bytes = read_bytes_nofollow(run_receipt_path)
    run_receipt = json.loads(run_receipt_bytes.decode("utf-8"))
    run_receipt_sha256 = sha256_bytes(run_receipt_bytes)

    ledger_bytes = read_bytes_nofollow(ledger_path)
    export_bytes = read_bytes_nofollow(export_path)
    viewer_bytes = read_bytes_nofollow(viewer_snapshot_path)

    ledger_sha256 = sha256_bytes(ledger_bytes)
    export_sha256 = sha256_bytes(export_bytes)
    viewer_sha256 = sha256_bytes(viewer_bytes)

    if ledger_sha256 != run_receipt.get("ledger_sha256"):
        discrepancies.append("ledger_sha256_mismatch")
    if export_sha256 != run_receipt.get("export_sha256"):
        discrepancies.append("export_sha256_mismatch")
    if viewer_sha256 != run_receipt.get("viewer_snapshot_sha256"):
        discrepancies.append("viewer_snapshot_sha256_mismatch")

    ledger_rows = [
        json.loads(line)
        for line in ledger_bytes.decode("utf-8").splitlines()
        if line.strip()
    ]
    export_rows = [
        json.loads(line)
        for line in export_bytes.decode("utf-8").splitlines()
        if line.strip()
    ]
    viewer_snapshot = json.loads(viewer_bytes.decode("utf-8"))

    # Require a passing run-controls receipt (never upgrade a failed run to go).
    if run_receipt.get("verdict") != "go":
        discrepancies.append(f"run_receipt_not_go:{run_receipt.get('verdict')}")
    run_caps = run_receipt.get("capabilities")
    if not isinstance(run_caps, dict):
        discrepancies.append("run_receipt_capabilities_missing")
    else:
        for cap_key in REQUIRED_CAPABILITY_KEYS:
            cap_entry = run_caps.get(cap_key)
            if not isinstance(cap_entry, dict) or cap_entry.get("status") != "pass":
                discrepancies.append(f"run_receipt_capability_failed:{cap_key}")
    if (
        run_receipt.get("capabilities_passed") != len(REQUIRED_CAPABILITY_KEYS)
        or run_receipt.get("capabilities_total") != len(REQUIRED_CAPABILITY_KEYS)
    ):
        discrepancies.append("run_receipt_capability_count_mismatch")

    # Re-verify four-arm config invariants independently (without resolving symlinks first).
    task_config_path = Path(args.task_config)
    arm_config_paths = {arm: DEFAULT_ARM_JOB_CONFIGS[arm] for arm in ARM_ORDER}
    cfg_check = validate_four_arm_configs(task_config_path, arm_config_paths)
    if not cfg_check["passed"]:
        discrepancies.append(f"config_diff_failed:{cfg_check['unexpected_diff_keys']}")
    if cfg_check["task_config_sha256"] != run_receipt.get("task_config_sha256"):
        discrepancies.append("task_config_sha256_drift")
    if cfg_check["task_alias"] != run_receipt.get("task_alias"):
        discrepancies.append("task_alias_receipt_mismatch")
    if cfg_check["arm_config_sha256"] != run_receipt.get("arm_config_sha256"):
        discrepancies.append("arm_config_sha256_drift")

    # Line-by-line ledger <-> export reconciliation and task/arm identity check.
    expected_task_alias = cfg_check["task_alias"]
    expected_arm_hashes = cfg_check["arm_config_sha256"]
    expected_job_names = {
        arm: cfg_check["arm_configs"][arm]["job_name"] for arm in ARM_ORDER
    }
    if len(ledger_rows) != len(export_rows):
        discrepancies.append(
            f"row_count_mismatch:ledger={len(ledger_rows)} export={len(export_rows)}"
        )
    else:
        for i, (lrow, erow) in enumerate(zip(ledger_rows, export_rows)):
            for field in sorted(ALLOWED_EXPORT_FIELDS):
                if lrow.get(field) != erow.get(field):
                    discrepancies.append(f"row[{i}].{field}_mismatch")
            if lrow.get("task_alias") != expected_task_alias:
                discrepancies.append(f"row[{i}].task_alias_drift")
            arm_val = lrow.get("arm")
            if arm_val not in expected_arm_hashes:
                discrepancies.append(f"row[{i}].unknown_arm:{arm_val}")
            else:
                if lrow.get("config_sha256") != expected_arm_hashes[arm_val]:
                    discrepancies.append(f"row[{i}].config_sha256_drift")
                if lrow.get("job_name") != expected_job_names[arm_val]:
                    discrepancies.append(f"row[{i}].job_name_drift")

    # Trial key <-> run_id uniqueness on both ledger and export.
    uniq_ledger = check_trial_uniqueness(ledger_rows)
    uniq_export = check_trial_uniqueness(export_rows)
    if not uniq_ledger["passed"]:
        discrepancies.append("ledger_uniqueness_failed")
    if not uniq_export["passed"]:
        discrepancies.append("export_uniqueness_failed")

    # Strict allowlist & private leak scan on export & viewer.
    export_allow = validate_export_allowlist(
        export_rows, ALLOWED_EXPORT_FIELDS, field_types=EXPORT_FIELD_TYPES
    )
    viewer_groups = viewer_snapshot.get("groups_by_job", [])
    if not isinstance(viewer_groups, list):
        discrepancies.append("viewer_groups_not_a_list")
        viewer_groups = []
    viewer_allow = validate_export_allowlist(
        viewer_groups, ALLOWED_VIEWER_GROUP_FIELDS, field_types=VIEWER_GROUP_FIELD_TYPES
    )
    if not export_allow["passed"]:
        discrepancies.append(f"export_allowlist_violation:{export_allow}")
    if not viewer_allow["passed"]:
        discrepancies.append(f"viewer_allowlist_violation:{viewer_allow}")

    # Independently recompute and verify the full AC2 viewer payload and every group field.
    viewer_total = sum(
        int(g["total_attempts"])
        for g in viewer_groups
        if isinstance(g, dict) and isinstance(g.get("total_attempts"), int) and not isinstance(g.get("total_attempts"), bool)
    )
    if viewer_total != len(ledger_rows):
        discrepancies.append(f"viewer_denominator_mismatch:{viewer_total}!={len(ledger_rows)}")
    if export_allow["passed"]:
        expected_viewer = build_viewer_compare_payload(
            cfg_check["arm_configs"], expected_arm_hashes, export_rows, expected_task_alias
        )
        for top_key in (
            "schema_version",
            "platform",
            "harbor_ref",
            "compare_key",
            "viewer_bind_host",
            "total_ledger_rows",
            "negative_control_agent_model_only_group_count",
        ):
            if viewer_snapshot.get(top_key) != expected_viewer[top_key]:
                discrepancies.append(
                    f"viewer_{top_key}_mismatch:{viewer_snapshot.get(top_key)}!={expected_viewer[top_key]}"
                )
        extra_viewer_top_keys = sorted(set(viewer_snapshot.keys()) - set(expected_viewer.keys()))
        if extra_viewer_top_keys:
            discrepancies.append(f"viewer_unexpected_top_keys:{extra_viewer_top_keys}")

        expected_groups = expected_viewer["groups_by_job"]
        if len(viewer_groups) != len(expected_groups):
            discrepancies.append(
                f"viewer_group_count_mismatch:{len(viewer_groups)}!={len(expected_groups)}"
            )
        else:
            for idx, (actual_group, expected_group) in enumerate(zip(viewer_groups, expected_groups)):
                if not isinstance(actual_group, dict):
                    discrepancies.append(f"viewer_group[{idx}]:not_a_dict")
                    continue
                for field in sorted(ALLOWED_VIEWER_GROUP_FIELDS):
                    if actual_group.get(field) != expected_group[field]:
                        discrepancies.append(
                            f"viewer_group[{idx}].{field}_mismatch:"
                            f"{actual_group.get(field)}!={expected_group[field]}"
                        )

    if export_allow["passed"] and sum(int(r["model_requests"]) for r in export_rows) != 0:
        discrepancies.append("nonzero_model_requests")

    # Check zero ephemeral residue.
    if os.path.lexists(run_dir / "ephemeral_verifiers"):
        discrepancies.append("ephemeral_verifiers_dir_present")

    # Verify no lingering bm04 containers (bounded, fail-closed).
    lingering_containers: list[str] = []
    docker_bin = shutil.which("docker")
    if docker_bin is None:
        discrepancies.append("docker_cli_unavailable")
    else:
        try:
            proc = subprocess.run(
                [
                    docker_bin,
                    "ps",
                    "-a",
                    "--filter",
                    "name=libra-bm04-",
                    "--format",
                    "{{.Names}}",
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=DOCKER_PS_TIMEOUT_SECS,
            )
        except subprocess.TimeoutExpired:
            discrepancies.append("docker_ps_timeout")
        except OSError as exc:
            discrepancies.append(f"docker_ps_exec_error:{exc.errno}")
        else:
            if proc.returncode != 0:
                discrepancies.append(f"docker_ps_failed:rc={proc.returncode}")
            else:
                lingering_containers = [
                    line.strip() for line in proc.stdout.splitlines() if line.strip()
                ]
                if lingering_containers:
                    discrepancies.append(f"lingering_containers:{lingering_containers}")

    verdict = "go" if not discrepancies else "no-go"
    receipt = {
        "schema_version": 1,
        "card": "BM-04",
        "command": "reconcile-export",
        "timestamp_utc": utc_now(),
        "batch_run_id": batch_run_id,
        "run_controls_receipt_sha256": run_receipt_sha256,
        "ledger_sha256": ledger_sha256,
        "export_sha256": export_sha256,
        "viewer_snapshot_sha256": viewer_sha256,
        "reconciled_rows": len(export_rows),
        "viewer_group_count": len(viewer_groups),
        "viewer_denominator_sum": viewer_total,
        "export_extra_keys": export_allow["extra_keys"],
        "export_forbidden_keys": export_allow["forbidden_key_hits"],
        "export_leaked_substrings": export_allow["leaked_private_substrings"],
        "viewer_extra_keys": viewer_allow["extra_keys"],
        "viewer_forbidden_keys": viewer_allow["forbidden_key_hits"],
        "lingering_containers": lingering_containers,
        "discrepancies": discrepancies,
        "verdict": verdict,
    }
    receipt_sha256 = write_json_exclusive_nofollow(
        run_dir / RECEIPT_NAMES["reconcile-export"], receipt
    )
    print(json.dumps(dict(receipt, receipt_sha256=receipt_sha256), indent=2, sort_keys=True))
    return 0 if not discrepancies else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="BM-04 four-arm batch identity & export probe")
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run-controls", help="Run four-arm controls and loopback viewer")
    p_run.add_argument("--run-dir", default=None, help="Exclusive BENCH_RUN_DIR (GC-BM-07)")
    p_run.add_argument("--task-config", default=str(DEFAULT_TASK_CONFIG))

    p_rec = sub.add_parser("reconcile-export", help="Reconcile ledger, export, and viewer")
    p_rec.add_argument("--run-dir", default=None, help="Existing run-controls BENCH_RUN_DIR")
    p_rec.add_argument("--task-config", default=str(DEFAULT_TASK_CONFIG))

    args = parser.parse_args()
    if args.command == "run-controls":
        return run_controls(args)
    if args.command == "reconcile-export":
        return reconcile_export(args)
    raise RuntimeError(f"unknown command: {args.command}")


if __name__ == "__main__":
    raise SystemExit(main())
