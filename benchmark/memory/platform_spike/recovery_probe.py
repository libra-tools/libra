#!/usr/bin/env python3
"""BM-06 non-production spike prototype: Failure recovery & attempt retention probe.

Answers ADR-BM-03 / BM-06 capability questions with `model_requests = 0`:
  AC1: Timeout retains an independent failed attempt (`failed_timeout`).
  AC2: Cancellation retains an independent failed attempt (`failed_cancelled`).
  AC3: Restart does not blindly re-execute unknown-state tasks; it inspects
       state/process registry first, reconciles unknown state to an explicit
       terminal attempt, and refuses blind re-dispatch.
  AC4: Upload failure only retransmits the whitelisted artifact/export payload
       with an idempotency key and never re-runs the agent stub.
  AC5: Regrade executes ONLY a new pristine verifier against the preserved
       `candidate.patch` and `config_sha256` with a distinct `evaluation_id`,
       never re-running the agent stub.
  AC6: New retry attempts are append-only and never overwrite prior failures
       (byte-level ledger prefix immutability + duplicate key/run_id rejection).
  AC7: Fault-batch export matches the complete append-only ledger 1:1 with
       zero dropped failures and strict public allowlist enforcement.

Subcommands:
  run-controls  Run all 7 recovery controls + negative controls in an exclusive
                `BENCH_RUN_DIR`, writing `ledger.jsonl`, `evaluations.jsonl`,
                `export.jsonl`, `upload_log.jsonl`, `state_journal.json`, and
                `run_controls_receipt.json`.
  reconcile     Independently reconcile ledger, evaluations, export, upload log,
                prefix immutability, allowlists, negative controls, and Docker
                cleanup in the same `BENCH_RUN_DIR`, writing
                `reconcile_receipt.json`.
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
import signal
import stat
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import batch_probe as bp  # noqa: E402
import patch_controls as pc  # noqa: E402
import private_verifier as pv  # noqa: E402

HARBOR_PIN = bp.HARBOR_PIN
DEFAULT_TASK_CONFIG = SCRIPT_DIR / "harbor_task_config.json"
DEFAULT_JOB_CONFIG = SCRIPT_DIR / "harbor_job_config_m0.json"

RECEIPT_NAMES = {
    "run-controls": "run_controls_receipt.json",
    "reconcile": "reconcile_receipt.json",
}

EMPTY_PATCH_SHA256 = hashlib.sha256(b"").hexdigest()

REQUIRED_CAPABILITY_KEYS = (
    "ac1_timeout_retains_failed_attempt",
    "ac2_cancel_retains_failed_attempt",
    "ac3_restart_no_blind_rerun_unknown",
    "ac4_upload_failure_retransmits_only",
    "ac5_regrade_pristine_verifier_only",
    "ac6_new_attempt_preserves_old_failures",
    "ac7_fault_batch_export_matches_ledger",
)

ALLOWED_EXPORT_FIELDS = frozenset(
    set(bp.ALLOWED_EXPORT_FIELDS)
    | {
        "evaluation_id",
        "failure_reason",
        "regrade_count",
        "upload_attempts",
    }
)

EXPORT_FIELD_TYPES: dict[str, Any] = {
    **bp.EXPORT_FIELD_TYPES,
    "runner_exit_code": (int, type(None)),
    "evaluation_id": (str, type(None)),
    "failure_reason": (str, type(None)),
    "regrade_count": int,
    "upload_attempts": int,
}

ALLOWED_EVALUATION_FIELDS = frozenset(
    {
        "schema_version",
        "evaluation_id",
        "task_alias",
        "arm",
        "seed",
        "attempt",
        "run_id",
        "is_regrade",
        "parent_evaluation_id",
        "patch_sha256",
        "config_sha256",
        "resolved",
        "runner_exit_code",
        "f2p_passed",
        "f2p_failed",
        "p2p_passed",
        "p2p_failed",
        "junit_parsed_count",
        "model_requests",
        "pristine_base_sha256",
        "agent_dirty_marker_absent",
        "created_utc",
    }
)

FORBIDDEN_KEYS = frozenset(
    set(bp.FORBIDDEN_EXPORT_FIELDS)
    | {
        "bm06_private_sentinel",
        "_internal_sentinel",
    }
)

PRIVATE_LEAK_SENTINELS = (
    *bp.PRIVATE_LEAK_SENTINELS,
    "BM06_PRIVATE_SENTINEL_DO_NOT_EXPORT",
)


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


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

    base = Path(tempfile.gettempdir()) / "libra-bm06-runs"
    base.mkdir(parents=True, exist_ok=True)
    run_id = (
        f"libra-bm06-run-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}"
        f"-{secrets.token_hex(4)}"
    )
    run_dir = base / run_id
    os.mkdir(run_dir, 0o700)
    return run_dir, run_id


def check_field_type(value: Any, expected: Any) -> bool:
    if expected is int:
        return isinstance(value, int) and not isinstance(value, bool)
    if expected is bool:
        return isinstance(value, bool)
    if isinstance(expected, tuple):
        return any(check_field_type(value, item) for item in expected)
    return isinstance(value, expected)


def scan_forbidden_keys_recursive(obj: Any, prefix: str = "") -> list[str]:
    hits: list[str] = []
    if isinstance(obj, dict):
        for key, value in obj.items():
            key_str = str(key)
            full = f"{prefix}.{key_str}" if prefix else key_str
            if key_str in FORBIDDEN_KEYS:
                hits.append(full)
            hits.extend(scan_forbidden_keys_recursive(value, full))
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            hits.extend(scan_forbidden_keys_recursive(item, f"{prefix}[{idx}]"))
    return hits


def validate_export_rows(rows: list[dict[str, Any]]) -> dict[str, Any]:
    """Validate strict allowlist, types, forbidden keys, and private sentinel absence."""
    extra_keys: list[str] = []
    missing_keys: list[str] = []
    type_errors: list[str] = []
    forbidden_hits: list[str] = []
    leaked_substrings: list[str] = []

    for idx, row in enumerate(rows):
        if not isinstance(row, dict):
            type_errors.append(f"row[{idx}] is not a JSON object")
            continue
        keys = set(row.keys())
        extras = sorted(keys - ALLOWED_EXPORT_FIELDS)
        missing = sorted(ALLOWED_EXPORT_FIELDS - keys)
        for k in extras:
            extra_keys.append(f"row[{idx}].{k}")
        for k in missing:
            missing_keys.append(f"row[{idx}].{k}")
        for k, expected in EXPORT_FIELD_TYPES.items():
            if k in row and not check_field_type(row[k], expected):
                type_errors.append(
                    f"row[{idx}].{k}: got {type(row[k]).__name__}, expected {expected}"
                )
        forbidden_hits.extend(scan_forbidden_keys_recursive(row, f"row[{idx}]"))
        serialized = json.dumps(row, sort_keys=True)
        for sentinel in PRIVATE_LEAK_SENTINELS:
            if sentinel in serialized:
                leaked_substrings.append(f"row[{idx}]:{sentinel}")

    return {
        "ok": not (
            extra_keys or missing_keys or type_errors or forbidden_hits or leaked_substrings
        ),
        "extra_keys": extra_keys,
        "missing_keys": missing_keys,
        "type_errors": type_errors,
        "forbidden_key_hits": forbidden_hits,
        "leaked_private_substrings": leaked_substrings,
    }


def make_trial_key(row: dict[str, Any]) -> tuple[str, str, int, int]:
    return (
        str(row["task_alias"]),
        str(row["arm"]),
        int(row["seed"]),
        int(row["attempt"]),
    )


class AppendOnlyLedger:
    """Append-only trial ledger enforcing ADR-BM-03 immutability and uniqueness."""

    def __init__(self, path: Path) -> None:
        self.path = path
        self._seen_keys: set[tuple[str, str, int, int]] = set()
        self._seen_run_ids: set[str] = set()
        self.rows: list[dict[str, Any]] = []

    def append(self, row: dict[str, Any]) -> None:
        key = make_trial_key(row)
        run_id = str(row["run_id"])
        if key in self._seen_keys:
            raise ValueError(f"duplicate trial key rejected: {key}")
        if run_id in self._seen_run_ids:
            raise ValueError(f"duplicate run_id rejected: {run_id}")
        bp.append_jsonl_nofollow(self.path, row)
        self._seen_keys.add(key)
        self._seen_run_ids.add(run_id)
        self.rows.append(row)

    def raw_bytes(self) -> bytes:
        return bp.read_bytes_nofollow(self.path)

    def raw_sha256(self) -> str:
        return sha256_bytes(self.raw_bytes())


class RefusedBlindRestartError(RuntimeError):
    """Raised when a restart attempts to re-run an unresolved unknown-state task."""


class RestartController:
    """Inspects persisted state journal and refuses blind re-execution on restart."""

    def __init__(self, journal_path: Path) -> None:
        self.journal_path = journal_path

    def write_journal(self, state: dict[str, Any]) -> None:
        tmp = self.journal_path.with_suffix(".json.tmp")
        raw = (json.dumps(state, indent=2, sort_keys=True) + "\n").encode("utf-8")
        flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0)
        fd = os.open(str(tmp), flags, 0o600)
        try:
            os.write(fd, raw)
            os.fsync(fd)
        finally:
            os.close(fd)
        os.replace(tmp, self.journal_path)

    def read_journal(self) -> dict[str, Any]:
        return json.loads(bp.read_text_nofollow(self.journal_path))

    def dispatch_next_attempt(self, task_alias: str, arm: str, seed: int) -> None:
        journal = self.read_journal()
        for entry in journal.get("inflight", []):
            if (
                entry.get("task_alias") == task_alias
                and entry.get("arm") == arm
                and entry.get("seed") == seed
                and entry.get("status") == "unknown_interrupted"
            ):
                raise RefusedBlindRestartError(
                    f"refusing blind restart for unresolved unknown-state run {entry['run_id']}"
                )

    def reconcile_unknown(self, active_pids: set[int]) -> list[dict[str, Any]]:
        journal = self.read_journal()
        reconciled: list[dict[str, Any]] = []
        remaining: list[dict[str, Any]] = []
        for entry in journal.get("inflight", []):
            if entry.get("status") == "unknown_interrupted":
                pid = int(entry["worker_pid"])
                was_alive = pid in active_pids
                if was_alive:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        was_alive = False
                entry["status"] = "reconciled_terminal"
                entry["was_alive_at_restart"] = was_alive
                entry["reconciled_utc"] = utc_now()
                reconciled.append(entry)
            else:
                remaining.append(entry)
        journal["inflight"] = remaining
        journal.setdefault("reconciled", []).extend(reconciled)
        self.write_journal(journal)
        return reconciled


class LoopbackUploadServer:
    """Loopback-only HTTP server that injects N transient 503 failures then accepts."""

    def __init__(self, fail_first_n: int = 2) -> None:
        self.fail_first_n = fail_first_n
        self.lock = threading.Lock()
        self.requests_received: list[dict[str, Any]] = []
        self.accepted_keys: dict[str, str] = {}
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.port: int = 0

    def start(self) -> None:
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:  # noqa: N802
                if self.path != "/api/upload":
                    self.send_response(404)
                    self.end_headers()
                    return
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                idem_key = self.headers.get("X-Idempotency-Key", "")
                body_sha = sha256_bytes(body)
                with parent.lock:
                    attempt_num = len(parent.requests_received) + 1
                    try:
                        parsed = json.loads(body.decode("utf-8"))
                    except Exception:
                        parsed = None
                    forbidden = scan_forbidden_keys_recursive(parsed) if isinstance(parsed, dict) else ["invalid_json"]
                    if forbidden:
                        status = 400
                        resp = {"ok": False, "error": "forbidden_fields", "hits": forbidden}
                    elif idem_key in parent.accepted_keys:
                        if parent.accepted_keys[idem_key] != body_sha:
                            status = 409
                            resp = {
                                "ok": False,
                                "error": "idempotency_key_payload_mismatch",
                                "idempotency_key": idem_key,
                                "expected_payload_sha256": parent.accepted_keys[idem_key],
                                "received_payload_sha256": body_sha,
                            }
                        else:
                            status = 200
                            resp = {
                                "ok": True,
                                "deduplicated": True,
                                "idempotency_key": idem_key,
                                "payload_sha256": parent.accepted_keys[idem_key],
                            }
                    elif attempt_num <= parent.fail_first_n:
                        status = 503
                        resp = {
                            "ok": False,
                            "error": "injected_transient_upload_failure",
                            "attempt_num": attempt_num,
                        }
                    else:
                        status = 200
                        parent.accepted_keys[idem_key] = body_sha
                        resp = {
                            "ok": True,
                            "deduplicated": False,
                            "idempotency_key": idem_key,
                            "payload_sha256": body_sha,
                        }
                    parent.requests_received.append(
                        {
                            "attempt_num": attempt_num,
                            "http_status": status,
                            "idempotency_key": idem_key,
                            "payload_sha256": body_sha,
                            "deduplicated": bool(resp.get("deduplicated", False)),
                            "utc": utc_now(),
                        }
                    )
                encoded = json.dumps(resp, sort_keys=True).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None


def upload_with_retransmit(
    url: str, payload: dict[str, Any], idempotency_key: str, max_attempts: int = 5
) -> tuple[bool, list[dict[str, Any]]]:
    """Retransmit whitelisted upload payload ONLY — never re-runs agent stub."""
    body = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    body_sha = sha256_bytes(body)
    attempts_log: list[dict[str, Any]] = []
    for n in range(1, max_attempts + 1):
        req = urllib.request.Request(
            url,
            data=body,
            method="POST",
            headers={
                "Content-Type": "application/json",
                "X-Idempotency-Key": idempotency_key,
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                resp_body = json.loads(resp.read().decode("utf-8"))
                attempts_log.append(
                    {
                        "attempt": n,
                        "http_status": int(resp.status),
                        "payload_sha256": body_sha,
                        "idempotency_key": idempotency_key,
                        "response": resp_body,
                    }
                )
                if (
                    int(resp.status) == 200
                    and resp_body.get("ok") is True
                    and resp_body.get("payload_sha256") == body_sha
                ):
                    return True, attempts_log
        except urllib.error.HTTPError as err:
            attempts_log.append(
                {
                    "attempt": n,
                    "http_status": int(err.code),
                    "payload_sha256": body_sha,
                    "idempotency_key": idempotency_key,
                    "error": f"HTTP {err.code}",
                }
            )
    return False, attempts_log


def check_lingering_containers(prefix: str = "libra-bm06-") -> tuple[bool, list[str], str]:
    try:
        proc = subprocess.run(
            ["docker", "ps", "-a", "--filter", f"name={prefix}", "--format", "{{.Names}}"],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
    except FileNotFoundError:
        return False, [], "docker_not_installed_unverified"
    except subprocess.TimeoutExpired:
        return False, [], "docker_ps_timeout"
    if proc.returncode != 0:
        return False, [], f"docker_ps_exit_{proc.returncode}"
    names = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    return len(names) == 0, names, "ok"


def make_ledger_row(
    *,
    task_alias: str,
    arm: str,
    job_name: str,
    seed: int,
    attempt: int,
    run_id: str,
    qualification_kind: str,
    terminal_status: str,
    resolved: bool,
    runner_exit_code: int | None,
    f2p_passed: int,
    f2p_failed: int,
    p2p_passed: int,
    p2p_failed: int,
    config_sha256: str,
    patch_sha256: str,
    evaluation_id: str | None,
    failure_reason: str | None,
    regrade_count: int,
    upload_attempts: int,
) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "task_alias": task_alias,
        "arm": arm,
        "job_name": job_name,
        "seed": seed,
        "attempt": attempt,
        "run_id": run_id,
        "phase": "bm06_recovery_spike",
        "qualification_kind": qualification_kind,
        "terminal_status": terminal_status,
        "resolved": resolved,
        "runner_exit_code": runner_exit_code,
        "f2p_passed": f2p_passed,
        "f2p_failed": f2p_failed,
        "p2p_passed": p2p_passed,
        "p2p_failed": p2p_failed,
        "model_requests": 0,
        "config_sha256": config_sha256,
        "patch_sha256": patch_sha256,
        "label_only_arm": False,
        "evaluation_id": evaluation_id,
        "failure_reason": failure_reason,
        "regrade_count": regrade_count,
        "upload_attempts": upload_attempts,
    }


def run_controls(args: argparse.Namespace) -> int:
    start_time = time.monotonic()
    run_dir, batch_run_id = resolve_run_dir(args.run_dir, "run-controls")
    task_cfg_path = Path(args.task_config) if args.task_config else DEFAULT_TASK_CONFIG
    job_cfg_path = Path(args.job_config) if args.job_config else DEFAULT_JOB_CONFIG

    task_bytes = bp.read_bytes_nofollow(task_cfg_path)
    job_bytes = bp.read_bytes_nofollow(job_cfg_path)
    task_cfg = json.loads(task_bytes.decode("utf-8"))
    job_cfg = json.loads(job_bytes.decode("utf-8"))

    task_sha256 = sha256_bytes(task_bytes)
    job_sha256 = sha256_bytes(job_bytes)
    task_alias = str(task_cfg["task_alias"])
    qualification_kind = str(task_cfg["qualification_kind"])
    arm = str(job_cfg["agent"]["arm"])
    job_name = str(job_cfg["job_name"])
    seed = 42

    ledger_path = run_dir / "ledger.jsonl"
    eval_path = run_dir / "evaluations.jsonl"
    export_path = run_dir / "export.jsonl"
    upload_log_path = run_dir / "upload_log.jsonl"
    journal_path = run_dir / "state_journal.json"
    artifact_dir = run_dir / "artifacts"
    os.mkdir(artifact_dir, 0o700)

    ledger = AppendOnlyLedger(ledger_path)
    stub_invocations = 0
    model_requests_total = 0
    capabilities: dict[str, dict[str, Any]] = {}
    ephemeral_dirs: list[Path] = []
    upload_server = LoopbackUploadServer(fail_first_n=2)

    try:
        # ------------------------------------------------------------------
        # AC1: Timeout retains an independent failed attempt
        # ------------------------------------------------------------------
        timeout_run_id = f"{batch_run_id}-att1-timeout"
        t0 = time.monotonic()
        timeout_proc = subprocess.Popen(
            [sys.executable, "-I", "-c", "import time; time.sleep(30)"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        timed_out = False
        try:
            timeout_proc.communicate(timeout=0.35)
        except subprocess.TimeoutExpired:
            timed_out = True
            timeout_proc.kill()
            timeout_proc.communicate(timeout=5)
        timeout_elapsed = round(time.monotonic() - t0, 4)
        timeout_reaped = timeout_proc.poll() is not None
        timeout_rc = timeout_proc.returncode

        att1_row = make_ledger_row(
            task_alias=task_alias,
            arm=arm,
            job_name=job_name,
            seed=seed,
            attempt=1,
            run_id=timeout_run_id,
            qualification_kind=qualification_kind,
            terminal_status="failed_timeout",
            resolved=False,
            runner_exit_code=124 if timed_out else timeout_rc,
            f2p_passed=0,
            f2p_failed=0,
            p2p_passed=0,
            p2p_failed=0,
            config_sha256=job_sha256,
            patch_sha256=EMPTY_PATCH_SHA256,
            evaluation_id=None,
            failure_reason="stage_timeout_exceeded",
            regrade_count=0,
            upload_attempts=0,
        )
        ledger.append(att1_row)
        ac1_pass = timed_out and timeout_reaped and (timeout_rc is not None and timeout_rc != 0)
        capabilities["ac1_timeout_retains_failed_attempt"] = {
            "status": "pass" if ac1_pass else "fail",
            "attempt": 1,
            "run_id": timeout_run_id,
            "timed_out": timed_out,
            "raw_process_returncode": timeout_rc,
            "recorded_exit_code": att1_row["runner_exit_code"],
            "process_reaped": timeout_reaped,
            "elapsed_secs": timeout_elapsed,
            "terminal_status": att1_row["terminal_status"],
        }

        # ------------------------------------------------------------------
        # AC2: Cancellation retains an independent failed attempt
        # ------------------------------------------------------------------
        cancel_run_id = f"{batch_run_id}-att2-cancel"
        t0 = time.monotonic()
        cancel_proc = subprocess.Popen(
            [sys.executable, "-I", "-c", "import time; time.sleep(30)"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        time.sleep(0.1)
        cancel_proc.send_signal(signal.SIGTERM)
        cancel_proc.communicate(timeout=5)
        cancel_elapsed = round(time.monotonic() - t0, 4)
        cancel_reaped = cancel_proc.poll() is not None
        cancel_rc = cancel_proc.returncode

        att2_row = make_ledger_row(
            task_alias=task_alias,
            arm=arm,
            job_name=job_name,
            seed=seed,
            attempt=2,
            run_id=cancel_run_id,
            qualification_kind=qualification_kind,
            terminal_status="failed_cancelled",
            resolved=False,
            runner_exit_code=143 if cancel_rc == -signal.SIGTERM else cancel_rc,
            f2p_passed=0,
            f2p_failed=0,
            p2p_passed=0,
            p2p_failed=0,
            config_sha256=job_sha256,
            patch_sha256=EMPTY_PATCH_SHA256,
            evaluation_id=None,
            failure_reason="cancelled_by_sigterm",
            regrade_count=0,
            upload_attempts=0,
        )
        ledger.append(att2_row)
        ac2_pass = (
            cancel_reaped
            and cancel_rc == -signal.SIGTERM
            and len(ledger.rows) == 2
            and ledger.rows[0]["run_id"] == timeout_run_id
        )
        capabilities["ac2_cancel_retains_failed_attempt"] = {
            "status": "pass" if ac2_pass else "fail",
            "attempt": 2,
            "run_id": cancel_run_id,
            "signal": "SIGTERM",
            "raw_process_returncode": cancel_rc,
            "recorded_exit_code": att2_row["runner_exit_code"],
            "process_reaped": cancel_reaped,
            "elapsed_secs": cancel_elapsed,
            "terminal_status": att2_row["terminal_status"],
        }

        # ------------------------------------------------------------------
        # AC3: Restart does not blindly re-execute unknown-state tasks
        # ------------------------------------------------------------------
        unknown_run_id = f"{batch_run_id}-att3-unknown"
        orphan_proc = subprocess.Popen(
            [sys.executable, "-I", "-c", "import time; time.sleep(30)"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        controller = RestartController(journal_path)
        controller.write_journal(
            {
                "schema_version": 1,
                "batch_run_id": batch_run_id,
                "inflight": [
                    {
                        "task_alias": task_alias,
                        "arm": arm,
                        "seed": seed,
                        "attempt": 3,
                        "run_id": unknown_run_id,
                        "worker_pid": orphan_proc.pid,
                        "status": "unknown_interrupted",
                        "started_utc": utc_now(),
                    }
                ],
                "reconciled": [],
            }
        )

        # Simulate controller restart: blind dispatch MUST be refused.
        stub_before_restart = stub_invocations
        blind_restart_refused = False
        blind_restart_error = ""
        try:
            controller.dispatch_next_attempt(task_alias, arm, seed)
        except RefusedBlindRestartError as exc:
            blind_restart_refused = True
            blind_restart_error = str(exc)

        # Reconcile unknown state (detects live worker PID, stops it, reaps it, logs terminal attempt).
        active_pids = {orphan_proc.pid} if orphan_proc.poll() is None else set()
        reconciled_entries = controller.reconcile_unknown(active_pids)
        orphan_proc.communicate(timeout=5)
        orphan_reaped = orphan_proc.poll() is not None
        stub_delta_on_restart = stub_invocations - stub_before_restart

        att3_row = make_ledger_row(
            task_alias=task_alias,
            arm=arm,
            job_name=job_name,
            seed=seed,
            attempt=3,
            run_id=unknown_run_id,
            qualification_kind=qualification_kind,
            terminal_status="failed_unknown_reconciled",
            resolved=False,
            runner_exit_code=137,
            f2p_passed=0,
            f2p_failed=0,
            p2p_passed=0,
            p2p_failed=0,
            config_sha256=job_sha256,
            patch_sha256=EMPTY_PATCH_SHA256,
            evaluation_id=None,
            failure_reason="restart_reconciled_unknown_inflight",
            regrade_count=0,
            upload_attempts=0,
        )
        ledger.append(att3_row)

        # After reconciliation, dispatching a NEW attempt must now be allowed.
        post_reconcile_dispatch_allowed = True
        try:
            controller.dispatch_next_attempt(task_alias, arm, seed)
        except RefusedBlindRestartError:
            post_reconcile_dispatch_allowed = False

        ac3_pass = (
            blind_restart_refused
            and stub_delta_on_restart == 0
            and len(reconciled_entries) == 1
            and reconciled_entries[0]["was_alive_at_restart"] is True
            and orphan_reaped
            and post_reconcile_dispatch_allowed
        )
        capabilities["ac3_restart_no_blind_rerun_unknown"] = {
            "status": "pass" if ac3_pass else "fail",
            "attempt": 3,
            "run_id": unknown_run_id,
            "blind_restart_refused": blind_restart_refused,
            "blind_restart_error": blind_restart_error,
            "stub_invocations_delta_during_restart": stub_delta_on_restart,
            "reconciled_unknown_count": len(reconciled_entries),
            "orphan_worker_reaped": orphan_reaped,
            "post_reconcile_dispatch_allowed": post_reconcile_dispatch_allowed,
        }

        # Freeze byte-level prefix of the 3 prior failure attempts BEFORE attempt 4.
        prefix_bytes_before_att4 = ledger.raw_bytes()
        prefix_sha256_before_att4 = sha256_bytes(prefix_bytes_before_att4)
        prefix_len_before_att4 = len(prefix_bytes_before_att4)

        # ------------------------------------------------------------------
        # Execute model-free stub ONCE for attempt 4 + pristine evaluation #1
        # ------------------------------------------------------------------
        att4_run_id = f"{batch_run_id}-att4-retry"
        agent_sandbox_dir = run_dir / "agent_sandbox_att4"
        os.mkdir(agent_sandbox_dir, 0o700)
        ephemeral_dirs.append(agent_sandbox_dir)
        # Plant a dirty marker in the agent sandbox to prove verifier never inherits it.
        bp.write_bytes_exclusive_nofollow(
            agent_sandbox_dir / "AGENT_DIRTY_MARKER.txt", b"agent-sandbox-dirty\n"
        )
        # Model-free stub produces empty candidate.patch once.
        stub_invocations += 1
        patch_path = artifact_dir / f"{att4_run_id}.candidate.patch"
        bp.write_bytes_exclusive_nofollow(patch_path, b"")
        patch_bytes = bp.read_bytes_nofollow(patch_path)
        patch_sha256 = sha256_bytes(patch_bytes)

        # Build frozen synthetic tox fixture (aligned with BM-02/BM-03/BM-04).
        fixture_root = run_dir / "ephemeral_fixture"
        os.mkdir(fixture_root, 0o700)
        ephemeral_dirs.append(fixture_root)
        fixture = pv.build_frozen_tox_shaped_fixture(fixture_root)
        trusted_out_parent = fixture_root / "trusted_output"
        os.mkdir(trusted_out_parent, 0o700)

        eval1_id = f"{att4_run_id}-eval-001"
        eval1_dir = run_dir / "ephemeral_verifier_eval1"
        eval1_art_dir = run_dir / "ephemeral_artifact_eval1"
        os.mkdir(eval1_dir, 0o700)
        os.mkdir(eval1_art_dir, 0o700)
        ephemeral_dirs.extend([eval1_dir, eval1_art_dir])
        bp.write_bytes_exclusive_nofollow(eval1_art_dir / "candidate.patch", patch_bytes)
        eval1, _ = pc.evaluate_candidate_artifact(
            control_id="bm06_att4_initial",
            run_id=eval1_id,
            fixture=fixture,
            artifact_dir=eval1_art_dir,
            patch_bytes=patch_bytes,
            work_root=eval1_dir,
            trusted_output_root=trusted_out_parent,
            timeout_secs=60,
        )
        eval1_dirty_absent = not (eval1_dir / "AGENT_DIRTY_MARKER.txt").exists()
        eval1_record = {
            "schema_version": 1,
            "evaluation_id": eval1_id,
            "task_alias": task_alias,
            "arm": arm,
            "seed": seed,
            "attempt": 4,
            "run_id": att4_run_id,
            "is_regrade": False,
            "parent_evaluation_id": None,
            "patch_sha256": patch_sha256,
            "config_sha256": job_sha256,
            "resolved": bool(eval1["resolved"]),
            "runner_exit_code": int(eval1["runner_exit_code"]),
            "f2p_passed": int(eval1["f2p_passed"]),
            "f2p_failed": int(eval1["f2p_failed"]),
            "p2p_passed": int(eval1["p2p_passed"]),
            "p2p_failed": int(eval1["p2p_failed"]),
            "junit_parsed_count": len(
                pv.parse_junit_xml(trusted_out_parent / "bm06_att4_initial" / "junit.xml")
            ),
            "model_requests": 0,
            "pristine_base_sha256": fixture["base_archive_sha256"],
            "agent_dirty_marker_absent": eval1_dirty_absent,
            "created_utc": utc_now(),
        }
        bp.append_jsonl_nofollow(eval_path, eval1_record)

        # ------------------------------------------------------------------
        # AC5: Regrade executes ONLY a new pristine verifier (never re-runs stub)
        # ------------------------------------------------------------------
        stub_before_regrade = stub_invocations
        eval2_id = f"{att4_run_id}-eval-002-regrade"
        eval2_dir = run_dir / "ephemeral_verifier_eval2_regrade"
        eval2_art_dir = run_dir / "ephemeral_artifact_eval2_regrade"
        os.mkdir(eval2_dir, 0o700)
        os.mkdir(eval2_art_dir, 0o700)
        ephemeral_dirs.extend([eval2_dir, eval2_art_dir])
        regrade_patch_bytes = bp.read_bytes_nofollow(patch_path)
        regrade_patch_sha256 = sha256_bytes(regrade_patch_bytes)
        bp.write_bytes_exclusive_nofollow(eval2_art_dir / "candidate.patch", regrade_patch_bytes)
        eval2, _ = pc.evaluate_candidate_artifact(
            control_id="bm06_att4_regrade",
            run_id=eval2_id,
            fixture=fixture,
            artifact_dir=eval2_art_dir,
            patch_bytes=regrade_patch_bytes,
            work_root=eval2_dir,
            trusted_output_root=trusted_out_parent,
            timeout_secs=60,
        )
        eval2_dirty_absent = not (eval2_dir / "AGENT_DIRTY_MARKER.txt").exists()
        stub_delta_during_regrade = stub_invocations - stub_before_regrade

        eval2_record = {
            "schema_version": 1,
            "evaluation_id": eval2_id,
            "task_alias": task_alias,
            "arm": arm,
            "seed": seed,
            "attempt": 4,
            "run_id": att4_run_id,
            "is_regrade": True,
            "parent_evaluation_id": eval1_id,
            "patch_sha256": regrade_patch_sha256,
            "config_sha256": job_sha256,
            "resolved": bool(eval2["resolved"]),
            "runner_exit_code": int(eval2["runner_exit_code"]),
            "f2p_passed": int(eval2["f2p_passed"]),
            "f2p_failed": int(eval2["f2p_failed"]),
            "p2p_passed": int(eval2["p2p_passed"]),
            "p2p_failed": int(eval2["p2p_failed"]),
            "junit_parsed_count": len(
                pv.parse_junit_xml(trusted_out_parent / "bm06_att4_regrade" / "junit.xml")
            ),
            "model_requests": 0,
            "pristine_base_sha256": fixture["base_archive_sha256"],
            "agent_dirty_marker_absent": eval2_dirty_absent,
            "created_utc": utc_now(),
        }
        bp.append_jsonl_nofollow(eval_path, eval2_record)

        ac5_pass = (
            stub_delta_during_regrade == 0
            and eval1_id != eval2_id
            and eval1_dir != eval2_dir
            and regrade_patch_sha256 == patch_sha256 == EMPTY_PATCH_SHA256
            and eval1_dirty_absent
            and eval2_dirty_absent
            and eval1_record["runner_exit_code"] == 1
            and eval2_record["runner_exit_code"] == 1
            and eval1_record["f2p_passed"] == 0
            and eval2_record["f2p_passed"] == 0
            and eval1_record["f2p_failed"] == 2
            and eval2_record["f2p_failed"] == 2
            and eval1_record["p2p_passed"] == 166
            and eval2_record["p2p_passed"] == 166
            and eval1_record["p2p_failed"] == 0
            and eval2_record["p2p_failed"] == 0
            and eval1_record["junit_parsed_count"] == 186
            and eval2_record["junit_parsed_count"] == 186
            and eval1_record["resolved"] is False
            and eval2_record["resolved"] is False
        )
        capabilities["ac5_regrade_pristine_verifier_only"] = {
            "status": "pass" if ac5_pass else "fail",
            "initial_evaluation_id": eval1_id,
            "regrade_evaluation_id": eval2_id,
            "stub_invocations_delta_during_regrade": stub_delta_during_regrade,
            "patch_sha256": regrade_patch_sha256,
            "config_sha256": job_sha256,
            "pristine_dirs_distinct": eval1_dir != eval2_dir,
            "agent_dirty_marker_absent": eval1_dirty_absent and eval2_dirty_absent,
            "initial_verdict": {
                "runner_exit_code": eval1_record["runner_exit_code"],
                "f2p_failed": eval1_record["f2p_failed"],
                "p2p_passed": eval1_record["p2p_passed"],
                "junit_parsed_count": eval1_record["junit_parsed_count"],
                "resolved": eval1_record["resolved"],
            },
            "regrade_verdict": {
                "runner_exit_code": eval2_record["runner_exit_code"],
                "f2p_failed": eval2_record["f2p_failed"],
                "p2p_passed": eval2_record["p2p_passed"],
                "junit_parsed_count": eval2_record["junit_parsed_count"],
                "resolved": eval2_record["resolved"],
            },
        }

        # ------------------------------------------------------------------
        # AC4: Upload failure only retransmits whitelisted payload (never re-runs stub)
        # ------------------------------------------------------------------
        upload_server.start()
        upload_url = f"http://127.0.0.1:{upload_server.port}/api/upload"
        upload_payload = {
            "schema_version": 1,
            "task_alias": task_alias,
            "arm": arm,
            "job_name": job_name,
            "seed": seed,
            "attempt": 4,
            "run_id": att4_run_id,
            "evaluation_id": eval2_id,
            "patch_sha256": patch_sha256,
            "config_sha256": job_sha256,
            "resolved": False,
            "model_requests": 0,
        }
        idempotency_key = sha256_bytes(
            f"{att4_run_id}:{eval2_id}:{patch_sha256}:{job_sha256}".encode("utf-8")
        )
        stub_before_upload = stub_invocations
        upload_ok, upload_attempts_log = upload_with_retransmit(
            upload_url, upload_payload, idempotency_key, max_attempts=5
        )
        # Duplicate delivery after success must be deduplicated cleanly (idempotency check).
        dedup_ok, dedup_log = upload_with_retransmit(
            upload_url, upload_payload, idempotency_key, max_attempts=1
        )
        stub_delta_during_upload = stub_invocations - stub_before_upload

        # Negative control 1: payload with forbidden private field must be rejected (HTTP 400).
        forged_payload = {**upload_payload, "reference_patch": "FORBIDDEN_SECRET_PATCH"}
        forged_ok, forged_log = upload_with_retransmit(
            upload_url, forged_payload, f"{idempotency_key}-forged", max_attempts=1
        )
        # Negative control 2: reusing the same idempotency key with a changed payload must be rejected (HTTP 409).
        changed_payload = {**upload_payload, "resolved": True}
        changed_ok, changed_log = upload_with_retransmit(
            upload_url, changed_payload, idempotency_key, max_attempts=1
        )

        for entry in upload_attempts_log:
            bp.append_jsonl_nofollow(upload_log_path, entry)

        upload_payload_hashes = {entry["payload_sha256"] for entry in upload_attempts_log}
        upload_statuses = [entry["http_status"] for entry in upload_attempts_log]
        dedup_confirmed = (
            dedup_ok
            and len(dedup_log) == 1
            and dedup_log[0].get("response", {}).get("deduplicated") is True
            and dedup_log[0].get("response", {}).get("payload_sha256")
            == next(iter(upload_payload_hashes))
        )
        forged_rejected = (
            not forged_ok and len(forged_log) == 1 and forged_log[0]["http_status"] == 400
        )
        changed_payload_rejected = (
            not changed_ok and len(changed_log) == 1 and changed_log[0]["http_status"] == 409
        )

        ac4_pass = (
            upload_ok
            and upload_statuses == [503, 503, 200]
            and len(upload_payload_hashes) == 1
            and stub_delta_during_upload == 0
            and stub_invocations == 1
            and dedup_confirmed
            and forged_rejected
            and changed_payload_rejected
        )
        capabilities["ac4_upload_failure_retransmits_only"] = {
            "status": "pass" if ac4_pass else "fail",
            "bind_host": "127.0.0.1",
            "public_bind": False,
            "idempotency_key": idempotency_key,
            "upload_statuses": upload_statuses,
            "upload_attempts": len(upload_attempts_log),
            "payload_sha256_stable": len(upload_payload_hashes) == 1,
            "payload_sha256": next(iter(upload_payload_hashes)),
            "stub_invocations_total": stub_invocations,
            "stub_invocations_delta_during_upload": stub_delta_during_upload,
            "duplicate_retransmit_deduplicated": dedup_confirmed,
            "forbidden_payload_rejected_http_400": forged_rejected,
            "changed_payload_same_key_rejected_http_409": changed_payload_rejected,
        }

        # ------------------------------------------------------------------
        # AC6: New attempt does not overwrite old failures
        # ------------------------------------------------------------------
        att4_row = make_ledger_row(
            task_alias=task_alias,
            arm=arm,
            job_name=job_name,
            seed=seed,
            attempt=4,
            run_id=att4_run_id,
            qualification_kind=qualification_kind,
            terminal_status="completed_unresolved",
            resolved=False,
            runner_exit_code=int(eval2_record["runner_exit_code"]),
            f2p_passed=int(eval2_record["f2p_passed"]),
            f2p_failed=int(eval2_record["f2p_failed"]),
            p2p_passed=int(eval2_record["p2p_passed"]),
            p2p_failed=int(eval2_record["p2p_failed"]),
            config_sha256=job_sha256,
            patch_sha256=patch_sha256,
            evaluation_id=eval2_id,
            failure_reason=None,
            regrade_count=1,
            upload_attempts=len(upload_attempts_log),
        )
        ledger.append(att4_row)

        ledger_bytes_after_att4 = ledger.raw_bytes()
        prefix_sha256_after_att4 = sha256_bytes(ledger_bytes_after_att4[:prefix_len_before_att4])
        prefix_immutable = prefix_sha256_before_att4 == prefix_sha256_after_att4

        # Negative controls: duplicate trial key & duplicate run_id must be rejected.
        dup_key_rejected = False
        try:
            ledger.append({**att1_row, "run_id": f"{batch_run_id}-att1-overwrite-attempt"})
        except ValueError:
            dup_key_rejected = True

        dup_run_id_rejected = False
        try:
            ledger.append({**att4_row, "attempt": 99, "run_id": timeout_run_id})
        except ValueError:
            dup_run_id_rejected = True

        ac6_pass = (
            prefix_immutable
            and len(ledger.rows) == 4
            and [r["attempt"] for r in ledger.rows] == [1, 2, 3, 4]
            and [r["terminal_status"] for r in ledger.rows]
            == [
                "failed_timeout",
                "failed_cancelled",
                "failed_unknown_reconciled",
                "completed_unresolved",
            ]
            and dup_key_rejected
            and dup_run_id_rejected
        )
        capabilities["ac6_new_attempt_preserves_old_failures"] = {
            "status": "pass" if ac6_pass else "fail",
            "prefix_bytes_len": prefix_len_before_att4,
            "prefix_sha256_before_att4": prefix_sha256_before_att4,
            "prefix_sha256_after_att4": prefix_sha256_after_att4,
            "prefix_byte_immutable": prefix_immutable,
            "total_attempts_retained": len(ledger.rows),
            "retained_terminal_statuses": [r["terminal_status"] for r in ledger.rows],
            "duplicate_trial_key_rejected": dup_key_rejected,
            "duplicate_run_id_rejected": dup_run_id_rejected,
        }

        # ------------------------------------------------------------------
        # AC7: Fault-batch export matches complete ledger 1:1 (strict allowlist)
        # ------------------------------------------------------------------
        export_rows: list[dict[str, Any]] = []
        for row in ledger.rows:
            exported = {k: row[k] for k in sorted(ALLOWED_EXPORT_FIELDS)}
            bp.append_jsonl_nofollow(export_path, exported)
            export_rows.append(exported)

        allowlist_check = validate_export_rows(export_rows)
        # Negative control 1: injected forbidden private field must fail allowlist validation.
        neg_forbidden_check = validate_export_rows(
            [{**export_rows[0], "reference_patch": "SECRET", "bm06_private_sentinel": "LEAK"}]
        )
        # Negative control 2: nested private sentinel must fail allowlist validation.
        neg_sentinel_check = validate_export_rows(
            [{**export_rows[0], "failure_reason": "BM06_PRIVATE_SENTINEL_DO_NOT_EXPORT"}]
        )
        rows_match_1to1 = export_rows == ledger.rows
        failed_rows_exported = sum(
            1 for r in export_rows if str(r["terminal_status"]).startswith("failed_")
        )

        ac7_pass = (
            rows_match_1to1
            and len(export_rows) == 4
            and failed_rows_exported == 3
            and allowlist_check["ok"]
            and not neg_forbidden_check["ok"]
            and not neg_sentinel_check["ok"]
        )
        capabilities["ac7_fault_batch_export_matches_ledger"] = {
            "status": "pass" if ac7_pass else "fail",
            "ledger_row_count": len(ledger.rows),
            "export_row_count": len(export_rows),
            "failed_rows_exported": failed_rows_exported,
            "rows_match_ledger_1to1": rows_match_1to1,
            "allowlist_ok": allowlist_check["ok"],
            "extra_keys": allowlist_check["extra_keys"],
            "forbidden_key_hits": allowlist_check["forbidden_key_hits"],
            "leaked_private_substrings": allowlist_check["leaked_private_substrings"],
            "neg_forbidden_field_rejected": not neg_forbidden_check["ok"],
            "neg_private_sentinel_rejected": not neg_sentinel_check["ok"],
        }

    finally:
        upload_server.stop()
        for ephem in ephemeral_dirs:
            if ephem.exists():
                shutil.rmtree(ephem, ignore_errors=False)

    ephemeral_removed = all(not d.exists() for d in ephemeral_dirs)
    docker_clean, lingering_containers, docker_check_status = check_lingering_containers()

    passed_count = sum(
        1 for key in REQUIRED_CAPABILITY_KEYS if capabilities.get(key, {}).get("status") == "pass"
    )
    all_pass = (
        passed_count == len(REQUIRED_CAPABILITY_KEYS)
        and model_requests_total == 0
        and ephemeral_removed
        and docker_clean
    )
    verdict = "go" if all_pass else "no-go"

    ledger_sha256 = sha256_bytes(bp.read_bytes_nofollow(ledger_path))
    eval_sha256 = sha256_bytes(bp.read_bytes_nofollow(eval_path))
    export_sha256 = sha256_bytes(bp.read_bytes_nofollow(export_path))
    upload_log_sha256 = sha256_bytes(bp.read_bytes_nofollow(upload_log_path))
    journal_sha256 = sha256_bytes(bp.read_bytes_nofollow(journal_path))

    receipt = {
        "schema_version": 1,
        "command": "run-controls",
        "card": "BM-06",
        "utc": utc_now(),
        "batch_run_id": batch_run_id,
        "harbor_ref": HARBOR_PIN,
        "harbor_cli_available": shutil.which("harbor") is not None,
        "harbor_runtime_exercised": False,
        "harbor_runtime_status": "not-run (local protocol-level recovery probe; live pinned Harbor CLI not invoked)",
        "bridge_mode": "harbor-protocol-recovery-probe",
        "fixture_mode": "synthetic-tox-shaped-186-cases",
        "task_config_sha256": task_sha256,
        "job_config_sha256": job_sha256,
        "model_requests": model_requests_total,
        "stub_invocations_total": stub_invocations,
        "elapsed_secs": round(time.monotonic() - start_time, 4),
        "capabilities_passed": passed_count,
        "capabilities_total": len(REQUIRED_CAPABILITY_KEYS),
        "capabilities": capabilities,
        "artifacts": {
            "ledger_sha256": ledger_sha256,
            "evaluations_sha256": eval_sha256,
            "export_sha256": export_sha256,
            "upload_log_sha256": upload_log_sha256,
            "state_journal_sha256": journal_sha256,
            "candidate_patch_sha256": patch_sha256,
        },
        "cleanup": {
            "ephemeral_dirs_removed": ephemeral_removed,
            "docker_check_status": docker_check_status,
            "lingering_containers": lingering_containers,
        },
        "verdict": verdict,
    }
    receipt_sha256 = bp.write_json_exclusive_nofollow(run_dir / RECEIPT_NAMES["run-controls"], receipt)
    summary = {
        "command": "run-controls",
        "batch_run_id": batch_run_id,
        "utc": receipt["utc"],
        "verdict": verdict,
        "capabilities_passed": f"{passed_count}/{len(REQUIRED_CAPABILITY_KEYS)}",
        "model_requests": model_requests_total,
        "stub_invocations_total": stub_invocations,
        "elapsed_secs": receipt["elapsed_secs"],
        "run_controls_receipt_sha256": receipt_sha256,
        "ledger_sha256": ledger_sha256,
        "evaluations_sha256": eval_sha256,
        "export_sha256": export_sha256,
        "upload_log_sha256": upload_log_sha256,
        "state_journal_sha256": journal_sha256,
    }
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0 if all_pass else 1


def read_jsonl_nofollow(path: Path) -> tuple[list[dict[str, Any]], str]:
    raw = bp.read_bytes_nofollow(path)
    rows: list[dict[str, Any]] = []
    for idx, line in enumerate(raw.decode("utf-8").splitlines(), start=1):
        if not line.strip():
            continue
        parsed = json.loads(line)
        if not isinstance(parsed, dict):
            raise RuntimeError(f"{path.name}:{idx} is not a JSON object")
        rows.append(parsed)
    return rows, sha256_bytes(raw)


def reconcile_batch(
    run_dir: Path,
    ledger_rows: list[dict[str, Any]],
    export_rows: list[dict[str, Any]],
    eval_rows: list[dict[str, Any]],
    upload_rows: list[dict[str, Any]],
    journal: dict[str, Any],
    run_receipt: dict[str, Any],
) -> list[str]:
    """Independent reconciliation engine (reusable by both reconcile and negative controls)."""
    discrepancies: list[str] = []

    if run_receipt.get("verdict") != "go":
        discrepancies.append(f"run-controls receipt verdict is not go: {run_receipt.get('verdict')}")
    recorded_cleanup = run_receipt.get("cleanup", {})
    if not isinstance(recorded_cleanup, dict):
        discrepancies.append("run-controls receipt missing cleanup object")
    else:
        if recorded_cleanup.get("ephemeral_dirs_removed") is not True:
            discrepancies.append(
                f"run-controls recorded ephemeral_dirs_removed={recorded_cleanup.get('ephemeral_dirs_removed')}"
            )
        if recorded_cleanup.get("docker_check_status") != "ok":
            discrepancies.append(
                f"run-controls recorded docker_check_status={recorded_cleanup.get('docker_check_status')}"
            )
        if recorded_cleanup.get("lingering_containers") != []:
            discrepancies.append(
                f"run-controls recorded lingering_containers={recorded_cleanup.get('lingering_containers')}"
            )
    if run_receipt.get("model_requests") != 0:
        discrepancies.append(f"non-zero model_requests: {run_receipt.get('model_requests')}")
    if run_receipt.get("stub_invocations_total") != 1:
        discrepancies.append(
            f"expected stub_invocations_total=1, got {run_receipt.get('stub_invocations_total')}"
        )

    # Check required capabilities
    caps = run_receipt.get("capabilities", {})
    for key in REQUIRED_CAPABILITY_KEYS:
        if caps.get(key, {}).get("status") != "pass":
            discrepancies.append(f"capability not pass: {key}")

    # Check ledger uniqueness & required statuses
    seen_keys: set[tuple[str, str, int, int]] = set()
    seen_run_ids: set[str] = set()
    for idx, row in enumerate(ledger_rows):
        key = make_trial_key(row)
        rid = str(row["run_id"])
        if key in seen_keys:
            discrepancies.append(f"duplicate trial key in ledger at row {idx}: {key}")
        if rid in seen_run_ids:
            discrepancies.append(f"duplicate run_id in ledger at row {idx}: {rid}")
        seen_keys.add(key)
        seen_run_ids.add(rid)
        if row.get("model_requests") != 0:
            discrepancies.append(f"ledger row {idx} has non-zero model_requests")

    statuses = [r.get("terminal_status") for r in ledger_rows]
    expected_statuses = [
        "failed_timeout",
        "failed_cancelled",
        "failed_unknown_reconciled",
        "completed_unresolved",
    ]
    if statuses != expected_statuses:
        discrepancies.append(f"ledger statuses {statuses} != expected {expected_statuses}")

    # Check 1:1 ledger <-> export agreement and strict allowlist
    if len(export_rows) != len(ledger_rows):
        discrepancies.append(
            f"export row count ({len(export_rows)}) != ledger row count ({len(ledger_rows)})"
        )
    if export_rows != ledger_rows:
        discrepancies.append("export rows do not match ledger rows 1:1")
    allowlist_res = validate_export_rows(export_rows)
    if not allowlist_res["ok"]:
        discrepancies.append(f"export allowlist failed: {allowlist_res}")

    # Check evaluations (initial + regrade, distinct eval IDs, same patch & config hash)
    if len(eval_rows) != 2:
        discrepancies.append(f"expected 2 evaluation records (initial + regrade), got {len(eval_rows)}")
    else:
        e0, e1 = eval_rows[0], eval_rows[1]
        for idx, erow in enumerate(eval_rows):
            extra = sorted(set(erow.keys()) - ALLOWED_EVALUATION_FIELDS)
            if extra:
                discrepancies.append(f"eval[{idx}] unexpected keys: {extra}")
        if e0.get("evaluation_id") == e1.get("evaluation_id"):
            discrepancies.append("regrade reused initial evaluation_id")
        if e0.get("is_regrade") is not False or e1.get("is_regrade") is not True:
            discrepancies.append("evaluation is_regrade flags mismatch")
        if e1.get("parent_evaluation_id") != e0.get("evaluation_id"):
            discrepancies.append("regrade parent_evaluation_id mismatch")
        if e0.get("patch_sha256") != e1.get("patch_sha256"):
            discrepancies.append("regrade patch_sha256 diverged from original")
        if e0.get("config_sha256") != e1.get("config_sha256"):
            discrepancies.append("regrade config_sha256 diverged from original")
        if not (e0.get("agent_dirty_marker_absent") and e1.get("agent_dirty_marker_absent")):
            discrepancies.append("verifier directory not pristine")
        for idx, erow in enumerate(eval_rows):
            if erow.get("runner_exit_code") != 1:
                discrepancies.append(f"eval[{idx}] runner_exit_code={erow.get('runner_exit_code')} != 1")
            if erow.get("resolved") is not False:
                discrepancies.append(f"eval[{idx}] resolved={erow.get('resolved')} != False")
            if erow.get("f2p_passed") != 0:
                discrepancies.append(f"eval[{idx}] f2p_passed={erow.get('f2p_passed')} != 0")
            if erow.get("f2p_failed") != 2:
                discrepancies.append(f"eval[{idx}] f2p_failed={erow.get('f2p_failed')} != 2")
            if erow.get("p2p_passed") != 166:
                discrepancies.append(f"eval[{idx}] p2p_passed={erow.get('p2p_passed')} != 166")
            if erow.get("p2p_failed") != 0:
                discrepancies.append(f"eval[{idx}] p2p_failed={erow.get('p2p_failed')} != 0")
            if erow.get("junit_parsed_count") != 186:
                discrepancies.append(
                    f"eval[{idx}] junit_parsed_count={erow.get('junit_parsed_count')} != 186"
                )

    # Check upload log (2 transient failures + 1 success, identical payload SHA-256)
    upload_statuses = [u.get("http_status") for u in upload_rows]
    if upload_statuses != [503, 503, 200]:
        discrepancies.append(f"upload statuses {upload_statuses} != [503, 503, 200]")
    if len({u.get("payload_sha256") for u in upload_rows}) != 1:
        discrepancies.append("upload payload_sha256 varied across retransmits")
    if len({u.get("idempotency_key") for u in upload_rows}) != 1:
        discrepancies.append("upload idempotency_key varied across retransmits")

    # Check journal reconciled cleanly (zero unresolved inflight)
    if journal.get("inflight"):
        discrepancies.append(f"unresolved inflight entries remain in journal: {journal['inflight']}")
    if len(journal.get("reconciled", [])) != 1:
        discrepancies.append("expected exactly 1 reconciled unknown-state entry in journal")

    # Verify artifact digests recorded in receipt match files on disk
    recorded = run_receipt.get("artifacts", {})
    for filename, key in (
        ("ledger.jsonl", "ledger_sha256"),
        ("evaluations.jsonl", "evaluations_sha256"),
        ("export.jsonl", "export_sha256"),
        ("upload_log.jsonl", "upload_log_sha256"),
        ("state_journal.json", "state_journal_sha256"),
    ):
        actual_sha = sha256_bytes(bp.read_bytes_nofollow(run_dir / filename))
        if actual_sha != recorded.get(key):
            discrepancies.append(f"digest mismatch for {filename}: {actual_sha} != {recorded.get(key)}")

    return discrepancies


def reconcile(args: argparse.Namespace) -> int:
    run_dir, batch_run_id = resolve_run_dir(args.run_dir, "reconcile")

    run_receipt_bytes = bp.read_bytes_nofollow(run_dir / RECEIPT_NAMES["run-controls"])
    run_receipt_sha256 = sha256_bytes(run_receipt_bytes)
    run_receipt = json.loads(run_receipt_bytes.decode("utf-8"))

    ledger_rows, ledger_sha256 = read_jsonl_nofollow(run_dir / "ledger.jsonl")
    export_rows, export_sha256 = read_jsonl_nofollow(run_dir / "export.jsonl")
    eval_rows, eval_sha256 = read_jsonl_nofollow(run_dir / "evaluations.jsonl")
    upload_rows, upload_log_sha256 = read_jsonl_nofollow(run_dir / "upload_log.jsonl")
    journal = json.loads(bp.read_text_nofollow(run_dir / "state_journal.json"))

    discrepancies = reconcile_batch(
        run_dir,
        ledger_rows,
        export_rows,
        eval_rows,
        upload_rows,
        journal,
        run_receipt,
    )

    # Reconciler self-check negative controls (prove the reconciler catches tampering).
    neg_dropped_failure_caught = bool(
        reconcile_batch(
            run_dir,
            ledger_rows,
            export_rows[1:],  # drop attempt 1 timeout failure
            eval_rows,
            upload_rows,
            journal,
            run_receipt,
        )
    )
    neg_tampered_status_caught = bool(
        reconcile_batch(
            run_dir,
            ledger_rows,
            [{**export_rows[0], "terminal_status": "completed_resolved"}, *export_rows[1:]],
            eval_rows,
            upload_rows,
            journal,
            run_receipt,
        )
    )
    neg_duplicate_eval_id_caught = bool(
        reconcile_batch(
            run_dir,
            ledger_rows,
            export_rows,
            [eval_rows[0], {**eval_rows[1], "evaluation_id": eval_rows[0]["evaluation_id"]}],
            upload_rows,
            journal,
            run_receipt,
        )
    )
    neg_tampered_junit_count_caught = bool(
        reconcile_batch(
            run_dir,
            ledger_rows,
            export_rows,
            [eval_rows[0], {**eval_rows[1], "junit_parsed_count": 185}],
            upload_rows,
            journal,
            run_receipt,
        )
    )
    neg_failed_run_receipt_caught = bool(
        reconcile_batch(
            run_dir,
            ledger_rows,
            export_rows,
            eval_rows,
            upload_rows,
            journal,
            {**run_receipt, "verdict": "no-go"},
        )
    )
    if not (
        neg_dropped_failure_caught
        and neg_tampered_status_caught
        and neg_duplicate_eval_id_caught
        and neg_tampered_junit_count_caught
        and neg_failed_run_receipt_caught
    ):
        discrepancies.append("reconciler negative self-control failed to catch injected tampering")

    docker_clean, lingering_containers, docker_check_status = check_lingering_containers()
    if not docker_clean:
        discrepancies.append(
            f"docker cleanup check failed ({docker_check_status}): {lingering_containers}"
        )

    ok = len(discrepancies) == 0
    verdict = "go" if ok else "no-go"

    reconcile_receipt = {
        "schema_version": 1,
        "command": "reconcile",
        "card": "BM-06",
        "utc": utc_now(),
        "batch_run_id": batch_run_id,
        "harbor_runtime_exercised": False,
        "harbor_runtime_status": "not-run (local protocol-level recovery probe; live pinned Harbor CLI not invoked)",
        "run_controls_receipt_sha256": run_receipt_sha256,
        "ledger_sha256": ledger_sha256,
        "export_sha256": export_sha256,
        "evaluations_sha256": eval_sha256,
        "upload_log_sha256": upload_log_sha256,
        "reconciled_attempts": len(ledger_rows),
        "reconciled_evaluations": len(eval_rows),
        "reconciled_upload_events": len(upload_rows),
        "negative_controls": {
            "dropped_failure_row_caught": neg_dropped_failure_caught,
            "tampered_terminal_status_caught": neg_tampered_status_caught,
            "duplicate_evaluation_id_caught": neg_duplicate_eval_id_caught,
            "tampered_junit_count_caught": neg_tampered_junit_count_caught,
            "failed_run_controls_verdict_caught": neg_failed_run_receipt_caught,
        },
        "docker_check_status": docker_check_status,
        "lingering_containers": lingering_containers,
        "discrepancies": discrepancies,
        "verdict": verdict,
    }
    reconcile_receipt_sha256 = bp.write_json_exclusive_nofollow(
        run_dir / RECEIPT_NAMES["reconcile"], reconcile_receipt
    )
    summary = {
        "command": "reconcile",
        "batch_run_id": batch_run_id,
        "utc": reconcile_receipt["utc"],
        "verdict": verdict,
        "reconciled_attempts": len(ledger_rows),
        "reconciled_evaluations": len(eval_rows),
        "reconciled_upload_events": len(upload_rows),
        "discrepancies": discrepancies,
        "negative_controls": reconcile_receipt["negative_controls"],
        "run_controls_receipt_sha256": run_receipt_sha256,
        "reconcile_receipt_sha256": reconcile_receipt_sha256,
    }
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0 if ok else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="BM-06 non-production spike: failure recovery & attempt retention probe"
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_run = sub.add_parser("run-controls", help="Run BM-06 failure recovery & attempt retention controls")
    p_run.add_argument("--run-dir", help="Exclusive non-existing run directory (or BENCH_RUN_DIR)")
    p_run.add_argument("--task-config", help="Path to native task config JSON")
    p_run.add_argument("--job-config", help="Path to native job config JSON")

    p_rec = sub.add_parser("reconcile", help="Reconcile BM-06 ledger, evaluations, export, and controls")
    p_rec.add_argument("--run-dir", help="Existing run-controls directory (or BENCH_RUN_DIR)")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.subcommand == "run-controls":
            return run_controls(args)
        if args.subcommand == "reconcile":
            return reconcile(args)
        parser.error(f"unknown subcommand: {args.subcommand}")
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}, indent=2), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
