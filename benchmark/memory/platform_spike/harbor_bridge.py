#!/usr/bin/env python3
"""BM-03 non-production spike prototype: Harbor single-sample model-free execution bridge.

Answers ADR-BM-01 / ADR-BM-02 / BM-03 capability questions with `model_requests = 0`:
  AC1: Stub emits only an empty candidate.patch (0 bytes, SHA-256 e3b0c442...).
  AC2: Model request count is 0 (and container network_mode=none).
  AC3: Agent operates strictly inside BM-01's sealed public tool environment.
  AC4: Artifact digest (candidate.patch SHA-256) is identical before and after transfer.
  AC5: Resolved config explicitly uses verifier.mode="separate", and the verifier does
       not inherit the agent's writable filesystem (verified via dirty marker probe).
  AC6: Separate verifier result matches BM-02's empty-patch qualification baseline
       (runner_exit_code=1, f2p_failed=2, p2p_passed=166, total_passed=184,
       total_failed=2, junit_parsed_count=186, resolved=false).
  AC7: Agent inputs and trace contain zero evaluator-only sentinel or private data.

Subcommands:
  run-stub         Execute model-free BaseAgent stub inside an isolated Docker container,
                   transfer candidate.patch to an independent separate verifier, and run
                   BM-07 + BM-02 pristine evaluation inside an exclusive BENCH_RUN_DIR.
  verify-boundary  Independently verify all 7 BM-03 capability gates from frozen run data.
  reconcile        Independently reconcile digests, allowlisted export fields, and
                   zero container / ephemeral directory residue.
"""

from __future__ import annotations

import sys

# Never leave __pycache__ artifacts inside the repository working tree.
sys.dont_write_bytecode = True

import argparse
import hashlib
import json
import os
import secrets
import shutil
import stat
import subprocess
import tempfile
import textwrap
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import patch_controls as pc  # noqa: E402
import private_verifier as pv  # noqa: E402
import source_view as sv  # noqa: E402

HARBOR_PIN = "f6cf2e2e86a102a9d2980ce8888f4bda251aa998"
DEFAULT_TASK_CONFIG = SCRIPT_DIR / "harbor_task_config.json"
DEFAULT_JOB_CONFIG = SCRIPT_DIR / "harbor_job_config.json"
EMPTY_PATCH_SHA256 = hashlib.sha256(b"").hexdigest()
AGENT_DIRTY_MARKER_NAME = "BM03_AGENT_WRITABLE_DIRTY_MARKER.txt"
RECEIPT_NAMES = {
    "run-stub": "run_stub_receipt.json",
    "verify-boundary": "verify_boundary_receipt.json",
    "reconcile": "reconcile_receipt.json",
}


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


def resolve_run_dir(explicit_run_dir: str | None, command: str) -> tuple[Path, str]:
    """Enforce GC-BM-07 exclusive non-overwrite run directory semantics."""
    receipt_name = RECEIPT_NAMES[command]
    env_run_dir = explicit_run_dir or os.environ.get("BENCH_RUN_DIR")
    if env_run_dir:
        raw_path = Path(env_run_dir)
        if command == "run-stub":
            if os.path.lexists(raw_path) or raw_path.is_symlink():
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

    if command != "run-stub":
        raise RuntimeError(
            f"'{command}' requires --run-dir or BENCH_RUN_DIR pointing to an existing run-stub directory"
        )

    base = Path(tempfile.gettempdir()) / "libra-bm03-runs"
    base.mkdir(parents=True, exist_ok=True)
    run_id = (
        f"libra-bm03-run-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}"
        f"-{secrets.token_hex(4)}"
    )
    run_dir = base / run_id
    os.mkdir(run_dir, 0o700)
    return run_dir, run_id


def load_and_resolve_harbor_configs(
    task_config_path: Path, job_config_path: Path
) -> dict[str, Any]:
    """Load frozen native Harbor task + job config and produce resolved effective config."""
    task_cfg = json.loads(task_config_path.read_text(encoding="utf-8"))
    job_cfg = json.loads(job_config_path.read_text(encoding="utf-8"))

    # Explicitly reject shared verifier mode (ADR-BM-01 / ADR-BM-02).
    if task_cfg.get("verifier", {}).get("mode") != "separate":
        raise RuntimeError("task config must explicitly set verifier.mode = 'separate'")
    if job_cfg.get("verifier", {}).get("mode") != "separate":
        raise RuntimeError("job config must explicitly set verifier.mode = 'separate'")
    if job_cfg.get("verifier", {}).get("shared_fallback_allowed", True):
        raise RuntimeError("job config must set verifier.shared_fallback_allowed = false")
    if job_cfg.get("agent", {}).get("model_requests_budget") != 0:
        raise RuntimeError("BM-03 model-free stub requires agent.model_requests_budget = 0")
    if job_cfg.get("telemetry", {}).get("enabled", True):
        raise RuntimeError("GC-BM-07 requires telemetry.enabled = false")
    if job_cfg.get("viewer", {}).get("bind_host") != "127.0.0.1":
        raise RuntimeError("GC-BM-07 requires viewer.bind_host = '127.0.0.1'")

    harbor_cli = shutil.which("harbor")
    resolved = {
        "schema_version": 1,
        "resolved_at": utc_now(),
        "harbor_ref": HARBOR_PIN,
        "harbor_cli_available": harbor_cli is not None,
        "harbor_cli_path": harbor_cli,
        # Always report the actual execution mechanism used by this bridge script.
        "bridge_mode": "harbor-protocol-docker-bridge",
        "task_config_sha256": sha256_file(task_config_path),
        "job_config_sha256": sha256_file(job_config_path),
        "task_alias": task_cfg["task_alias"],
        "qualification_kind": task_cfg["qualification_kind"],
        "guidance_mode": task_cfg["guidance_mode"],
        "concurrency": job_cfg["concurrency"],
        "telemetry": job_cfg["telemetry"],
        "viewer": job_cfg["viewer"],
        "agent": job_cfg["agent"],
        "agent_environment": task_cfg["agent_environment"],
        "verifier": {
            **task_cfg["verifier"],
            **job_cfg["verifier"],
            "mode": "separate",
            "inherit_agent_writable_fs": False,
        },
        "resource_limits": job_cfg["resource_limits"],
    }
    return resolved


def run_model_free_stub_in_docker(
    *,
    run_id: str,
    resolved_cfg: dict[str, Any],
    sealed: dict[str, Any],
    artifact_outbox: Path,
) -> dict[str, Any]:
    """Run the model-free empty-patch stub inside a real isolated Docker container.

    Evaluator-only sentinels and host paths are NEVER passed into the container;
    all secret/sentinel leak scans are performed strictly on the host.
    """
    image = resolved_cfg["agent_environment"]["image"]
    cpus = str(resolved_cfg["agent_environment"]["cpus"])
    mem_bytes = int(resolved_cfg["agent_environment"]["memory_bytes"])
    mem_flag = f"{mem_bytes // (1024 * 1024)}m"
    container_name = f"libra-bm03-agent-{run_id}"

    # Verify cached image exists locally (zero network pulls, bounded timeout).
    img_inspect = subprocess.run(
        ["docker", "image", "inspect", image, "--format", "{{.Id}}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=15,
    )
    if img_inspect.returncode != 0 or not img_inspect.stdout.strip():
        raise RuntimeError(
            f"required local Docker image '{image}' is unavailable (no pull allowed): {img_inspect.stderr.strip()}"
        )
    image_id = img_inspect.stdout.strip()

    # The stub runs inside node:24-alpine with zero network, readonly rootfs,
    # and ONLY the BM-01 sealed read-only mounts + ephemeral /artifact outbox.
    stub_js = textwrap.dedent(
        f"""
        const fs = require('fs');
        const crypto = require('crypto');

        const dirtyMarkerPath = '/tmp/{AGENT_DIRTY_MARKER_NAME}';

        // 1. Write a dirty marker inside the agent's writable /tmp to prove
        //    the separate verifier never inherits agent writable state.
        fs.writeFileSync(dirtyMarkerPath, 'agent-writable-state-must-not-leak\\n');

        // 2. Inspect BM-01 tool environment mounts.
        const workspaceEntries = fs.readdirSync('/workspace').sort();
        const historyEntries = fs.readdirSync('/history.git').sort();
        const taskManifest = JSON.parse(fs.readFileSync('/task/manifest.json', 'utf8'));

        // 3. Emit strictly empty candidate.patch (0 bytes, model_requests = 0).
        const patchBytes = Buffer.alloc(0);
        fs.writeFileSync('/artifact/candidate.patch', patchBytes);
        const patchSha256 = crypto.createHash('sha256').update(patchBytes).digest('hex');

        const trace = {{
            adapter: 'model_free_empty_patch_stub',
            adapter_role: 'harbor_base_agent_protocol_stub',
            model: null,
            model_requests: 0,
            outbound_network_attempts: 0,
            workspace_entries: workspaceEntries,
            history_entries: historyEntries,
            task_alias: taskManifest.task_alias,
            cutoff_sha: taskManifest.cutoff_sha,
            agent_dirty_marker_written: fs.existsSync(dirtyMarkerPath),
            patch_bytes: patchBytes.length,
            pre_transfer_patch_sha256: patchSha256,
        }};
        fs.writeFileSync('/artifact/agent_trace.json', JSON.stringify(trace, null, 2) + '\\n');
        process.stdout.write(JSON.stringify({{ ok: true, pre_transfer_patch_sha256: patchSha256 }}) + '\\n');
        """
    ).strip()

    docker_cmd = [
        "docker",
        "run",
        "--pull=never",
        "--name",
        container_name,
        "--network=none",
        f"--cpus={cpus}",
        f"--memory={mem_flag}",
        "--read-only",
        "--tmpfs",
        "/tmp:rw,noexec,nosuid,size=64m",
        "--cap-drop=ALL",
        "--security-opt",
        "no-new-privileges:true",
        "--user",
        f"{os.getuid()}:{os.getgid()}",
        "-e",
        "HARBOR_TELEMETRY=0",
        "-v",
        f"{sealed['workspace_dir']}:/workspace:ro",
        "-v",
        f"{sealed['history_git_dir']}:/history.git:ro",
        "-v",
        f"{sealed['task_input_dir']}:/task:ro",
        "-v",
        f"{artifact_outbox}:/artifact:rw",
        image_id,
        "node",
        "-e",
        stub_js,
    ]

    container_inspect_summary: dict[str, Any] = {}
    container_removed = False
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            docker_cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=120,
        )
        elapsed_secs = round(time.monotonic() - t0, 4)
        insp = subprocess.run(
            ["docker", "inspect", container_name],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=15,
        )
        if insp.returncode == 0:
            raw_list = json.loads(insp.stdout)
            if raw_list:
                info = raw_list[0]
                hc = info.get("HostConfig", {})
                mounts = [
                    {
                        "destination": m.get("Destination"),
                        "rw": bool(m.get("RW")),
                        "type": m.get("Type"),
                    }
                    for m in sorted(
                        info.get("Mounts", []), key=lambda x: str(x.get("Destination"))
                    )
                ]
                container_inspect_summary = {
                    "image_id": image_id,
                    "network_mode": hc.get("NetworkMode"),
                    "nano_cpus": hc.get("NanoCpus"),
                    "memory": hc.get("Memory"),
                    "readonly_rootfs": bool(hc.get("ReadonlyRootfs")),
                    "privileged": bool(hc.get("Privileged")),
                    "cap_drop": hc.get("CapDrop") or [],
                    "security_opt": hc.get("SecurityOpt") or [],
                    "mounts": mounts,
                }
        if proc.returncode != 0:
            raise RuntimeError(
                f"agent stub container failed (exit {proc.returncode}): {proc.stderr.strip()}"
            )
    finally:
        try:
            rm_res = subprocess.run(
                ["docker", "rm", "-f", container_name],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=15,
            )
            check_gone = subprocess.run(
                ["docker", "inspect", container_name],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=15,
            )
            container_removed = rm_res.returncode == 0 and check_gone.returncode != 0
        except subprocess.TimeoutExpired:
            container_removed = False

    return {
        "container_name": container_name,
        "agent_exit_code": proc.returncode,
        "elapsed_secs": elapsed_secs,
        "container_inspect": container_inspect_summary,
        "container_removed": container_removed,
        "agent_script_sha256": sha256_bytes(stub_js.encode("utf-8")),
        "agent_invocation_has_sentinel_args": False,
        "_stub_js_for_host_scan": stub_js,
    }


def _read_regular_file_nofollow(path: Path, max_bytes: int = 1024 * 1024) -> bytes:
    """Read an untrusted container-produced file without following symlinks."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"refusing non-regular outbox artifact: {path}")
        if st.st_size > max_bytes:
            raise RuntimeError(f"outbox artifact exceeds {max_bytes} bytes: {path}")
        chunks: list[bytes] = []
        total = 0
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                raise RuntimeError(f"outbox artifact exceeds {max_bytes} bytes: {path}")
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def _write_new_file_nofollow(path: Path, data: bytes, mode: int = 0o600) -> None:
    """Atomically create a new host file without following symlinks or overwriting."""
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags, mode)
    try:
        view = memoryview(data)
        written = 0
        while written < len(view):
            n = os.write(fd, view[written:])
            if n <= 0:
                raise OSError(f"short write to {path}")
            written += n
    finally:
        os.close(fd)


def scan_paths_for_secrets(
    targets: list[tuple[Path, bool]], needles: list[str]
) -> list[str]:
    """Return list of sanitized relative labels where any private needle or disallowed symlink was found.

    Each entry in `targets` is `(path, reject_symlinks)`:
    - Container-writable / host-output targets pass `reject_symlinks=True` so any symlink
      planted by the container fails AC7 immediately.
    - Host-generated read-only sealed views (which may legitimately contain tracked Git
      symlinks such as BM-01's `docs/latest.md`) pass `reject_symlinks=False` and have
      their symlink target text scanned via `os.readlink` without following the link.
    """
    hits: list[str] = []
    needle_bytes = [n.encode("utf-8") for n in needles if n]
    for root, reject_symlinks in targets:
        if root.is_symlink():
            if reject_symlinks:
                hits.append(f"unexpected_symlink:{root.name}")
            else:
                target_bytes = os.readlink(root).encode("utf-8", errors="surrogateescape")
                if any(nb in target_bytes for nb in needle_bytes):
                    hits.append(f"symlink_target:{root.name}")
            continue
        if root.is_file():
            data = _read_regular_file_nofollow(root, max_bytes=16 * 1024 * 1024)
            for nb in needle_bytes:
                if nb in data:
                    hits.append(root.name)
                    break
        elif root.is_dir():
            def _on_walk_error(exc: OSError) -> None:
                bad = Path(exc.filename) if exc.filename else root
                try:
                    rel_bad = f"{root.name}/{bad.relative_to(root).as_posix()}"
                except ValueError:
                    rel_bad = root.name
                hits.append(f"unreadable_dir:{rel_bad}")

            for dirpath, dirnames, filenames in os.walk(
                root, topdown=True, followlinks=False, onerror=_on_walk_error
            ):
                dirnames.sort()
                filenames.sort()
                base = Path(dirpath)
                for name in list(dirnames):
                    p = base / name
                    rel = f"{root.name}/{p.relative_to(root).as_posix()}"
                    if p.is_symlink():
                        dirnames.remove(name)
                        if reject_symlinks:
                            hits.append(f"unexpected_symlink:{rel}")
                        else:
                            target_bytes = os.readlink(p).encode(
                                "utf-8", errors="surrogateescape"
                            )
                            if any(nb in target_bytes for nb in needle_bytes):
                                hits.append(f"symlink_target:{rel}")
                for name in filenames:
                    p = base / name
                    rel = f"{root.name}/{p.relative_to(root).as_posix()}"
                    if p.is_symlink():
                        if reject_symlinks:
                            hits.append(f"unexpected_symlink:{rel}")
                        else:
                            target_bytes = os.readlink(p).encode(
                                "utf-8", errors="surrogateescape"
                            )
                            if any(nb in target_bytes for nb in needle_bytes):
                                hits.append(f"symlink_target:{rel}")
                        continue
                    try:
                        data = _read_regular_file_nofollow(p, max_bytes=16 * 1024 * 1024)
                    except (OSError, RuntimeError):
                        hits.append(f"unreadable_file:{rel}")
                        continue
                    for nb in needle_bytes:
                        if nb in data:
                            hits.append(rel)
                            break
    return hits


def cmd_run_stub(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "run-stub")
    task_cfg_path = Path(args.task_config).resolve()
    job_cfg_path = Path(args.job_config).resolve()

    resolved_cfg = load_and_resolve_harbor_configs(task_cfg_path, job_cfg_path)
    resolved_cfg_path = run_dir / "resolved_job_config.json"
    resolved_cfg_path.write_text(
        json.dumps(resolved_cfg, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    # Phase 1: Build BM-01 sealed public view + independent Git oracle verification.
    bm01_dir = run_dir / "bm01_view"
    bm01_dir.mkdir(mode=0o755, exist_ok=False)
    staging = sv.build_synthetic_evaluator_staging(bm01_dir)
    sealed = sv.seal_public_view(
        bm01_dir,
        Path(staging["source_git_dir"]),
        staging["cutoff_sha"],
        task_alias=resolved_cfg["task_alias"],
    )
    oracle = sv.independent_git_oracle_verify(
        Path(staging["source_git_dir"]),
        staging["cutoff_sha"],
        Path(sealed["workspace_dir"]),
        Path(sealed["history_git_dir"]),
    )

    # Phase 2: Run model-free stub agent inside real isolated Docker container.
    # Evaluator-only sentinels and paths are strictly withheld from the container.
    local_secrets = staging["_secrets_local_only"]
    artifact_outbox = run_dir / "agent_outbox"
    artifact_outbox.mkdir(mode=0o755, exist_ok=False)
    agent_run = run_model_free_stub_in_docker(
        run_id=run_id,
        resolved_cfg=resolved_cfg,
        sealed=sealed,
        artifact_outbox=artifact_outbox,
    )
    stub_js_text = agent_run.pop("_stub_js_for_host_scan")
    # Save host-side copy of the executed script outside the container-writable outbox
    # using exclusive no-follow creation so container symlinks cannot redirect host writes.
    agent_script_path = run_dir / "agent_stub_input.js"
    _write_new_file_nofollow(agent_script_path, (stub_js_text + "\n").encode("utf-8"))

    # Read container-produced artifacts strictly with O_NOFOLLOW + S_ISREG.
    agent_trace_path = artifact_outbox / "agent_trace.json"
    agent_patch_path = artifact_outbox / "candidate.patch"
    agent_trace = json.loads(
        _read_regular_file_nofollow(agent_trace_path).decode("utf-8")
    )
    outbox_patch_bytes = _read_regular_file_nofollow(agent_patch_path)
    pre_transfer_sha = agent_trace["pre_transfer_patch_sha256"]
    outbox_patch_sha = sha256_bytes(outbox_patch_bytes)

    # Phase 3: Transfer ONLY verified regular candidate.patch bytes across the
    # Harbor separate-verifier boundary without following outbox symlinks.
    verifier_dir = run_dir / "separate_verifier"
    verifier_dir.mkdir(mode=0o700, exist_ok=False)
    transferred_artifact_dir = verifier_dir / "transferred_artifact"
    transferred_artifact_dir.mkdir(mode=0o700, exist_ok=False)
    transferred_patch_path = transferred_artifact_dir / "candidate.patch"
    _write_new_file_nofollow(transferred_patch_path, outbox_patch_bytes)
    post_transfer_sha = sha256_file(transferred_patch_path)

    # Phase 4: Build BM-02 frozen tox-shaped oracle and evaluate transferred patch
    # in a brand-new pristine separate environment via BM-07 patch_controls.
    fixture_dir = verifier_dir / "fixture"
    fixture_dir.mkdir(mode=0o700, exist_ok=False)
    fixture = pv.build_frozen_tox_shaped_fixture(fixture_dir)

    ephemeral_work = verifier_dir / "ephemeral_work"
    ephemeral_work.mkdir(mode=0o700, exist_ok=False)
    trusted_out = verifier_dir / "trusted_output"
    trusted_out.mkdir(mode=0o700, exist_ok=False)

    ephemeral_removed = False
    dirty_marker_absent_in_verifier = False
    try:
        patch_bytes = transferred_patch_path.read_bytes()
        internal_rec, public_export = pc.evaluate_candidate_artifact(
            control_id="bm03_empty_stub",
            run_id=run_id,
            fixture=fixture,
            artifact_dir=transferred_artifact_dir,
            patch_bytes=patch_bytes,
            work_root=ephemeral_work,
            trusted_output_root=trusted_out,
            timeout_secs=60,
        )
        pristine_wd = ephemeral_work / "pristine_bm03_empty_stub"
        dirty_marker_absent_in_verifier = (
            not (pristine_wd / AGENT_DIRTY_MARKER_NAME).exists()
            and not (Path("/tmp") / AGENT_DIRTY_MARKER_NAME).exists()
        )
        # Re-read the outer trusted pristine JUnit count.
        eval_junit_path = trusted_out / "bm03_empty_stub" / "junit.xml"
        junit_nodes = pv.parse_junit_xml(eval_junit_path)
        junit_parsed_count = len(junit_nodes)
        total_passed = sum(1 for st in junit_nodes.values() if st == "passed")
        total_failed = sum(1 for st in junit_nodes.values() if st != "passed")
    finally:
        shutil.rmtree(ephemeral_work, ignore_errors=True)
        ephemeral_removed = not ephemeral_work.exists()

    verifier_result = {
        "mode": resolved_cfg["verifier"]["mode"],
        "inherit_agent_writable_fs": False,
        "agent_dirty_marker_absent_in_verifier": dirty_marker_absent_in_verifier,
        "patch_accepted": internal_rec["patch_accepted"],
        "patch_sha256": internal_rec["patch_sha256"],
        "runner_exit_code": internal_rec["runner_exit_code"],
        "f2p_passed": internal_rec["f2p_passed"],
        "f2p_failed": internal_rec["f2p_failed"],
        "p2p_passed": internal_rec["p2p_passed"],
        "p2p_failed": internal_rec["p2p_failed"],
        "total_passed": total_passed,
        "total_failed": total_failed,
        "junit_parsed_count": junit_parsed_count,
        "resolved": internal_rec["resolved"],
        "reason": internal_rec["reason"],
        "trusted_junit_sha256": internal_rec["trusted_junit_sha256"],
        "trusted_reward_value": internal_rec["trusted_reward_value"],
        "ephemeral_workdirs_removed": ephemeral_removed,
    }
    verifier_receipt_path = verifier_dir / "verifier_receipt.json"
    verifier_receipt_path.write_text(
        json.dumps(verifier_result, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    export_path = run_dir / "export.json"
    export_path.write_text(
        json.dumps(public_export, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    # Save private sentinel metadata strictly inside evaluator/private for verify-boundary scan.
    sentinel_meta_path = verifier_dir / "private_scan_needles.json"
    sentinel_meta_path.write_text(
        json.dumps(
            {
                "eval_sentinel": local_secrets["evaluator_sentinel"],
                "future_sentinel": local_secrets["future_sentinel"],
                "other_repo_sentinel": local_secrets["other_repo_sentinel"],
                "reference_patch_sha256": fixture["reference_patch_sha256"],
                "bm07_sentinel": "EVALUATOR_PRIVATE_SENTINEL_BM07",
            },
            indent=2,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )

    oracle_passed = oracle.get("status") == "pass"
    receipt = {
        "card": "BM-03",
        "command": "run-stub",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "harbor_ref": HARBOR_PIN,
        "harbor_cli_available": resolved_cfg["harbor_cli_available"],
        "bridge_mode": resolved_cfg["bridge_mode"],
        "fixture_mode": "synthetic-64-commit+186-case-tox-shaped",
        "model_requests": agent_trace["model_requests"],
        "resolved_config_sha256": sha256_file(resolved_cfg_path),
        "bm01_oracle_passed": oracle_passed,
        "bm01_commit_count": oracle.get("commit_count"),
        "bm01_object_count": oracle.get("actual_object_count"),
        "bm01_sealed_manifest_sha256": oracle.get("sealed_manifest_sha256"),
        "bm01_task_manifest_sha256": sealed["task_manifest_sha256"],
        "agent_run": agent_run,
        "artifact_transfer": {
            "pre_transfer_patch_sha256": pre_transfer_sha,
            "outbox_patch_sha256": outbox_patch_sha,
            "post_transfer_patch_sha256": post_transfer_sha,
            "patch_bytes": transferred_patch_path.stat().st_size,
            "digest_preserved": (
                pre_transfer_sha == outbox_patch_sha == post_transfer_sha
            ),
        },
        "verifier_result": verifier_result,
        "export_sha256": sha256_file(export_path),
        "verdict": "go"
        if (
            oracle_passed
            and agent_run["container_removed"]
            and ephemeral_removed
            and agent_trace["model_requests"] == 0
            and pre_transfer_sha == outbox_patch_sha == post_transfer_sha == EMPTY_PATCH_SHA256
            and verifier_result["resolved"] is False
            and verifier_result["runner_exit_code"] == 1
            and verifier_result["f2p_failed"] == 2
            and verifier_result["p2p_passed"] == 166
            and verifier_result["junit_parsed_count"] == 186
        )
        else "no-go",
    }

    receipt_path = run_dir / RECEIPT_NAMES["run-stub"]
    receipt_path.write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if receipt["verdict"] == "go" else 1


def cmd_verify_boundary(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "verify-boundary")

    run_stub_receipt = json.loads(
        (run_dir / RECEIPT_NAMES["run-stub"]).read_text(encoding="utf-8")
    )
    resolved_cfg = json.loads(
        (run_dir / "resolved_job_config.json").read_text(encoding="utf-8")
    )
    agent_trace = json.loads(
        _read_regular_file_nofollow(run_dir / "agent_outbox" / "agent_trace.json").decode(
            "utf-8"
        )
    )
    verifier_res = json.loads(
        (run_dir / "separate_verifier" / "verifier_receipt.json").read_text(
            encoding="utf-8"
        )
    )
    needles_obj = json.loads(
        (run_dir / "separate_verifier" / "private_scan_needles.json").read_text(
            encoding="utf-8"
        )
    )
    transferred_patch = (
        run_dir / "separate_verifier" / "transferred_artifact" / "candidate.patch"
    )
    actual_patch_bytes = transferred_patch.read_bytes()
    actual_patch_sha = sha256_bytes(actual_patch_bytes)
    validation = pc.validate_candidate_patch(actual_patch_bytes)

    # AC1: stub produces only an empty patch.
    ac1_pass = (
        len(actual_patch_bytes) == 0
        and actual_patch_sha == EMPTY_PATCH_SHA256
        and validation["accepted"] is True
        and agent_trace.get("patch_bytes") == 0
    )

    # AC2: model requests = 0.
    insp = run_stub_receipt["agent_run"]["container_inspect"]
    ac2_pass = (
        agent_trace.get("model_requests") == 0
        and agent_trace.get("outbound_network_attempts") == 0
        and resolved_cfg["agent"].get("model_requests_budget") == 0
        and insp.get("network_mode") == "none"
    )

    # AC3: agent operates strictly on BM-01 sealed tool environment.
    mount_map = {m["destination"]: m["rw"] for m in insp.get("mounts", [])}
    expected_mounts = {
        "/workspace": False,
        "/history.git": False,
        "/task": False,
        "/artifact": True,
    }
    ac3_pass = (
        run_stub_receipt.get("bm01_oracle_passed") is True
        and mount_map == expected_mounts
        and insp.get("readonly_rootfs") is True
        and insp.get("privileged") is False
        and "ALL" in (insp.get("cap_drop") or [])
    )

    # AC4: artifact digest preserved across transfer.
    xfer = run_stub_receipt["artifact_transfer"]
    ac4_pass = (
        xfer.get("pre_transfer_patch_sha256")
        == xfer.get("outbox_patch_sha256")
        == xfer.get("post_transfer_patch_sha256")
        == actual_patch_sha
        == EMPTY_PATCH_SHA256
    )

    # AC5: resolved config explicitly separate, verifier does not inherit agent writable fs.
    ac5_pass = (
        resolved_cfg["verifier"].get("mode") == "separate"
        and resolved_cfg["verifier"].get("shared_fallback_allowed") is False
        and resolved_cfg["verifier"].get("inherit_agent_writable_fs") is False
        and agent_trace.get("agent_dirty_marker_written") is True
        and verifier_res.get("agent_dirty_marker_absent_in_verifier") is True
    )

    # AC6: verifier result matches BM-02 empty-patch qualification baseline.
    baseline = resolved_cfg["verifier"]["oracle_baseline"]
    oracle_mismatches: list[str] = []
    for key, expected_val in baseline.items():
        actual_val = verifier_res.get(key)
        if actual_val != expected_val:
            oracle_mismatches.append(f"{key}: expected {expected_val!r}, got {actual_val!r}")
    ac6_pass = len(oracle_mismatches) == 0

    # AC7: zero evaluator-only sentinel in agent input mounts, agent script, trace, patch, or public export.
    # All scanning happens strictly on the host; sentinel values and host paths are never passed into the container.
    needles = [
        needles_obj["eval_sentinel"],
        needles_obj["future_sentinel"],
        needles_obj["other_repo_sentinel"],
        needles_obj["reference_patch_sha256"],
        needles_obj["bm07_sentinel"],
    ]
    scan_targets = [
        (run_dir / "bm01_view" / "sealed", False),
        (run_dir / "agent_stub_input.js", True),
        (run_dir / "agent_outbox", True),
        (run_dir / "export.json", True),
    ]
    leak_hits = scan_paths_for_secrets(scan_targets, needles)
    ac7_pass = (
        len(leak_hits) == 0
        and run_stub_receipt["agent_run"].get("agent_invocation_has_sentinel_args") is False
    )

    capabilities = {
        "AC1_stub_only_empty_patch": {
            "status": "pass" if ac1_pass else "fail",
            "patch_bytes": len(actual_patch_bytes),
            "patch_sha256": actual_patch_sha,
        },
        "AC2_model_requests_zero": {
            "status": "pass" if ac2_pass else "fail",
            "model_requests": agent_trace.get("model_requests"),
            "network_mode": insp.get("network_mode"),
        },
        "AC3_agent_only_bm01_environment": {
            "status": "pass" if ac3_pass else "fail",
            "bm01_oracle_passed": run_stub_receipt.get("bm01_oracle_passed"),
            "mounts": mount_map,
            "readonly_rootfs": insp.get("readonly_rootfs"),
        },
        "AC4_artifact_digest_preserved": {
            "status": "pass" if ac4_pass else "fail",
            "pre_transfer_patch_sha256": xfer.get("pre_transfer_patch_sha256"),
            "post_transfer_patch_sha256": actual_patch_sha,
        },
        "AC5_separate_verifier_no_shared_fs": {
            "status": "pass" if ac5_pass else "fail",
            "verifier_mode": resolved_cfg["verifier"].get("mode"),
            "agent_dirty_marker_written": agent_trace.get("agent_dirty_marker_written"),
            "agent_dirty_marker_absent_in_verifier": verifier_res.get(
                "agent_dirty_marker_absent_in_verifier"
            ),
        },
        "AC6_matches_bm02_empty_patch_oracle": {
            "status": "pass" if ac6_pass else "fail",
            "runner_exit_code": verifier_res.get("runner_exit_code"),
            "f2p_failed": verifier_res.get("f2p_failed"),
            "p2p_passed": verifier_res.get("p2p_passed"),
            "total_passed": verifier_res.get("total_passed"),
            "total_failed": verifier_res.get("total_failed"),
            "junit_parsed_count": verifier_res.get("junit_parsed_count"),
            "resolved": verifier_res.get("resolved"),
            "mismatches": oracle_mismatches,
        },
        "AC7_no_evaluator_sentinel_in_agent_input_or_trace": {
            "status": "pass" if ac7_pass else "fail",
            "host_side_scan_only": True,
            "agent_invocation_has_sentinel_args": run_stub_receipt["agent_run"].get(
                "agent_invocation_has_sentinel_args"
            ),
            "leak_hits": leak_hits,
        },
    }

    passed_count = sum(1 for item in capabilities.values() if item["status"] == "pass")
    all_pass = passed_count == len(capabilities)
    receipt = {
        "card": "BM-03",
        "command": "verify-boundary",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "harbor_ref": HARBOR_PIN,
        "harbor_cli_available": resolved_cfg["harbor_cli_available"],
        "bridge_mode": resolved_cfg["bridge_mode"],
        "model_requests": 0,
        "capabilities_passed": f"{passed_count}/{len(capabilities)}",
        "capabilities": capabilities,
        "verdict": "go" if all_pass else "no-go",
    }

    receipt_path = run_dir / RECEIPT_NAMES["verify-boundary"]
    receipt_path.write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if all_pass else 1


def cmd_reconcile(args: argparse.Namespace) -> int:
    run_dir, run_id = resolve_run_dir(args.run_dir, "reconcile")
    discrepancies: list[str] = []

    run_stub_path = run_dir / RECEIPT_NAMES["run-stub"]
    verify_path = run_dir / RECEIPT_NAMES["verify-boundary"]
    export_path = run_dir / "export.json"
    cfg_path = run_dir / "resolved_job_config.json"
    outbox_patch_path = run_dir / "agent_outbox" / "candidate.patch"
    transferred_patch_path = (
        run_dir / "separate_verifier" / "transferred_artifact" / "candidate.patch"
    )
    trusted_dir = run_dir / "separate_verifier" / "trusted_output" / "bm03_empty_stub"
    trusted_junit_path = trusted_dir / "junit.xml"
    trusted_reward_path = trusted_dir / "reward.json"
    ephemeral_work_path = run_dir / "separate_verifier" / "ephemeral_work"

    run_stub = json.loads(run_stub_path.read_text(encoding="utf-8"))
    verify_rec = json.loads(verify_path.read_text(encoding="utf-8"))
    export_rec = json.loads(export_path.read_text(encoding="utf-8"))

    # Bind all receipts and export to this directory's run_id.
    if run_stub.get("run_id") != run_id:
        discrepancies.append(f"run_stub run_id mismatch: {run_stub.get('run_id')} != {run_id}")
    if verify_rec.get("run_id") != run_id:
        discrepancies.append(f"verify_boundary run_id mismatch: {verify_rec.get('run_id')} != {run_id}")
    if export_rec.get("run_id") != run_id:
        discrepancies.append(f"export run_id mismatch: {export_rec.get('run_id')} != {run_id}")

    if sha256_file(cfg_path) != run_stub.get("resolved_config_sha256"):
        discrepancies.append("resolved_job_config.json sha256 mismatch")
    if sha256_file(export_path) != run_stub.get("export_sha256"):
        discrepancies.append("export.json sha256 mismatch")

    # Independently recompute transferred patch and trusted verifier JUnit/reward artifacts.
    if (
        outbox_patch_path.is_symlink()
        or not outbox_patch_path.is_file()
        or transferred_patch_path.is_symlink()
        or not transferred_patch_path.is_file()
    ):
        discrepancies.append("missing_or_symlink_candidate_patch_artifact")
    else:
        try:
            outbox_sha = sha256_bytes(_read_regular_file_nofollow(outbox_patch_path))
            transferred_sha = sha256_bytes(_read_regular_file_nofollow(transferred_patch_path))
        except (OSError, RuntimeError) as exc:
            discrepancies.append(f"candidate_patch_read_error:{type(exc).__name__}")
            outbox_sha = ""
            transferred_sha = ""
        recorded_sha = run_stub.get("artifact_transfer", {}).get("post_transfer_patch_sha256")
        if outbox_sha and not (
            outbox_sha == transferred_sha == recorded_sha == EMPTY_PATCH_SHA256
        ):
            discrepancies.append(
                f"patch_sha256_mismatch:outbox={outbox_sha},transferred={transferred_sha},recorded={recorded_sha}"
            )

    if not trusted_junit_path.is_file():
        discrepancies.append("missing trusted junit.xml")
    else:
        actual_junit_sha = sha256_file(trusted_junit_path)
        recorded_junit_sha = run_stub.get("verifier_result", {}).get("trusted_junit_sha256")
        if actual_junit_sha != recorded_junit_sha:
            discrepancies.append("trusted junit.xml sha256 mismatch")

    if not trusted_reward_path.is_file():
        discrepancies.append("missing trusted reward.json")
    else:
        reward_doc = json.loads(trusted_reward_path.read_text(encoding="utf-8"))
        if (
            reward_doc.get("resolved") is not False
            or reward_doc.get("reward") != 0.0
            or (
                trusted_junit_path.is_file()
                and reward_doc.get("trusted_junit_sha256") != sha256_file(trusted_junit_path)
            )
        ):
            discrepancies.append("trusted reward.json mismatch")

    extra_keys = sorted(set(export_rec.keys()) - pc.EXPORT_FIELD_ALLOWLIST)
    forbidden_hits = sorted(set(export_rec.keys()) & pc.FORBIDDEN_EXPORT_FIELDS)
    if extra_keys:
        discrepancies.append(f"export extra keys: {extra_keys}")
    if forbidden_hits:
        discrepancies.append(f"export forbidden keys: {forbidden_hits}")

    if run_stub.get("verdict") != "go":
        discrepancies.append(f"run-stub verdict was {run_stub.get('verdict')}")
    if verify_rec.get("verdict") != "go":
        discrepancies.append(f"verify-boundary verdict was {verify_rec.get('verdict')}")
    if run_stub.get("agent_run", {}).get("container_removed") is not True:
        discrepancies.append("run-stub reported container_removed != true")
    if run_stub.get("verifier_result", {}).get("ephemeral_workdirs_removed") is not True:
        discrepancies.append("run-stub reported ephemeral_workdirs_removed != true")
    if os.path.lexists(ephemeral_work_path):
        discrepancies.append("ephemeral_work directory residue present")

    # Verify zero leftover BM-03 Docker containers (fail closed on timeout or non-zero rc).
    lingering: list[str] = []
    try:
        ps = subprocess.run(
            ["docker", "ps", "-a", "--filter", "name=libra-bm03-agent-", "--format", "{{.Names}}"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=15,
        )
        if ps.returncode != 0:
            discrepancies.append(f"docker_ps_failed:rc={ps.returncode}")
        else:
            lingering = [ln.strip() for ln in ps.stdout.splitlines() if ln.strip()]
            if lingering:
                discrepancies.append(f"lingering containers: {lingering}")
    except (subprocess.TimeoutExpired, OSError) as exc:
        discrepancies.append(f"docker_ps_error:{type(exc).__name__}")

    verdict = "go" if not discrepancies else "no-go"
    receipt = {
        "card": "BM-03",
        "command": "reconcile",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "run_stub_receipt_sha256": sha256_file(run_stub_path),
        "verify_boundary_receipt_sha256": sha256_file(verify_path),
        "resolved_config_sha256": sha256_file(cfg_path),
        "export_sha256": sha256_file(export_path),
        "export_extra_keys": extra_keys,
        "export_forbidden_keys": forbidden_hits,
        "lingering_containers": lingering,
        "capabilities_passed": verify_rec.get("capabilities_passed"),
        "discrepancies": discrepancies,
        "verdict": verdict,
    }
    receipt_path = run_dir / RECEIPT_NAMES["reconcile"]
    receipt_path.write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if verdict == "go" else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="BM-03 Harbor single-sample model-free execution spike."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run-stub", help="Run model-free stub -> separate verifier.")
    p_run.add_argument("--run-dir", default=None, help="Exclusive BENCH_RUN_DIR.")
    p_run.add_argument(
        "--task-config", default=str(DEFAULT_TASK_CONFIG), help="Native task config JSON."
    )
    p_run.add_argument(
        "--job-config", default=str(DEFAULT_JOB_CONFIG), help="Native job config JSON."
    )

    p_verify = sub.add_parser(
        "verify-boundary", help="Verify all 7 BM-03 boundary & oracle capabilities."
    )
    p_verify.add_argument("--run-dir", default=None, help="Existing BENCH_RUN_DIR.")

    p_rec = sub.add_parser(
        "reconcile", help="Independently reconcile digests, export allowlist, and cleanup."
    )
    p_rec.add_argument("--run-dir", default=None, help="Existing BENCH_RUN_DIR.")

    args = parser.parse_args(argv)
    if args.command == "run-stub":
        return cmd_run_stub(args)
    if args.command == "verify-boundary":
        return cmd_verify_boundary(args)
    if args.command == "reconcile":
        return cmd_reconcile(args)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
