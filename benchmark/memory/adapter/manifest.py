"""Bounded schema-v1 HistoryManifest generator matching `libra revision import`.

Mirrors the exact invariants enforced in `crates/libra-core/src/internal/change/import.rs`:
  - `MAX_IMPORT_COMMITS = 5000` (line 185)
  - `MAX_IMPORT_SOURCES = 128`  (line 189)
  - `MAX_IMPORT_OBJECTS = 20000` (line 197)

Never silently truncates or bypasses cutoff source rules; raises
`SourceCutoffLimitExceeded` when a benchmark fixture requires >128 cutoff sources
so product cutoff changes stay in explicit, reviewed product PRs (AC3 / DEFER-BM-03).
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import hashlib
import json
import os
import subprocess
from pathlib import Path
from typing import Any

MAX_IMPORT_COMMITS = 5000
MAX_IMPORT_SOURCES = 128
MAX_IMPORT_OBJECTS = 20000


class SourceCutoffLimitExceeded(ValueError):
    """Raised fail-closed when a manifest exceeds `import.rs:189`'s 128-source cap."""

    def __init__(self, requested: int, limit: int = MAX_IMPORT_SOURCES) -> None:
        super().__init__(
            f"history manifest requires {requested} cutoff sources, exceeding "
            f"crates/libra-core/src/internal/change/import.rs:189 limit ({limit}); "
            "do not bypass cutoff rules in the harness — open a scoped product PR if expansion is required"
        )
        self.requested = requested
        self.limit = limit


def _run_libra(
    libra_bin: str | Path,
    args: list[str],
    cwd: Path,
    env: dict[str, str] | None = None,
    input_data: str | None = None,
) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    proc = subprocess.run(
        [str(libra_bin), *args],
        cwd=str(cwd),
        env=merged_env,
        input=input_data,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"libra {' '.join(args)} failed (exit {proc.returncode}): {proc.stderr.strip()}"
        )
    return proc


def _run_libra_bytes(
    libra_bin: str | Path,
    args: list[str],
    cwd: Path,
    env: dict[str, str] | None = None,
    input_bytes: bytes | None = None,
) -> subprocess.CompletedProcess[bytes]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    proc = subprocess.run(
        [str(libra_bin), *args],
        cwd=str(cwd),
        env=merged_env,
        input=input_bytes,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"libra {' '.join(args)} failed (exit {proc.returncode}): "
            f"{proc.stderr.decode('utf-8', 'replace').strip()}"
        )
    return proc


def _parse_commit_parents_and_timestamp(raw_commit: str) -> tuple[list[str], int]:
    parents: list[str] = []
    committed_ms = 0
    for line in raw_commit.splitlines():
        if not line:
            break
        if line.startswith("parent "):
            parents.append(line.split(" ", 1)[1].strip())
        elif line.startswith("committer "):
            parts = line.rsplit(" ", 2)
            if len(parts) >= 2 and parts[1].isdigit():
                committed_ms = int(parts[1]) * 1000
    return parents, committed_ms


def _batch_read_commits(
    libra_bin: str | Path,
    commit_oids: list[str],
    cwd: Path,
    env: dict[str, str] | None = None,
) -> dict[str, tuple[list[str], int]]:
    """Read commit parents & timestamps in ONE `libra cat-file --batch` invocation."""
    batch_in = ("\n".join(commit_oids) + "\n").encode("utf-8")
    raw = _run_libra_bytes(
        libra_bin, ["cat-file", "--batch"], cwd, env=env, input_bytes=batch_in
    ).stdout
    result: dict[str, tuple[list[str], int]] = {}
    pos = 0
    total = len(raw)
    while pos < total:
        nl = raw.find(b"\n", pos)
        if nl == -1:
            break
        header = raw[pos:nl].decode("utf-8", "replace")
        pos = nl + 1
        parts = header.split(" ")
        if len(parts) < 3 or parts[1] == "missing":
            continue
        oid, kind, size_str = parts[0], parts[1], parts[2]
        size = int(size_str)
        body = raw[pos : pos + size]
        pos += size
        if pos < total and raw[pos : pos + 1] == b"\n":
            pos += 1
        if kind == "commit":
            result[oid] = _parse_commit_parents_and_timestamp(body.decode("utf-8", "replace"))
    return result


def build_history_manifest_from_libra_repo(
    repo_dir: Path,
    libra_bin: str | Path,
    *,
    base_rev: str = "HEAD",
    visibility_policy: str = "base_snapshot",
    cutoff_ms: int | None = None,
    source_commit_oids: list[str] | None = None,
    source_availability_ms: dict[str, int] | None = None,
    env: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Generate a deterministic schema-v1 `HistoryManifest` for `libra revision import`."""
    if visibility_policy not in ("base_snapshot", "strict_time"):
        raise ValueError(f"unsupported visibility_policy: {visibility_policy}")
    if visibility_policy == "strict_time" and cutoff_ms is None:
        raise ValueError("strict_time requires explicit cutoff_ms")

    repo_id = _run_libra(
        libra_bin, ["config", "--local", "--get", "libra.repoid"], repo_dir, env=env
    ).stdout.strip()
    object_format = _run_libra(
        libra_bin, ["config", "--local", "--get", "core.objectformat"], repo_dir, env=env
    ).stdout.strip()
    base_commit = _run_libra(
        libra_bin, ["rev-parse", base_rev], repo_dir, env=env
    ).stdout.strip()

    # Collect all reachable commits and objects from base_commit.
    commit_lines = _run_libra(
        libra_bin, ["rev-list", base_commit], repo_dir, env=env
    ).stdout.splitlines()
    commit_oids = [line.strip() for line in commit_lines if line.strip()]
    if not commit_oids or len(commit_oids) > MAX_IMPORT_COMMITS:
        raise ValueError(
            f"commit count {len(commit_oids)} outside import.rs bound 1..={MAX_IMPORT_COMMITS}"
        )

    if source_commit_oids is not None and len(source_commit_oids) > MAX_IMPORT_SOURCES:
        raise SourceCutoffLimitExceeded(len(source_commit_oids), MAX_IMPORT_SOURCES)

    # Filter or verify strict_time cutoff against commit timestamps using single --batch call.
    commit_meta = _batch_read_commits(libra_bin, commit_oids, repo_dir, env=env)

    if visibility_policy == "strict_time" and cutoff_ms is not None:
        allowed_commits = [oid for oid in commit_oids if commit_meta[oid][1] <= cutoff_ms]
        if base_commit not in allowed_commits:
            raise ValueError(
                f"base_commit {base_commit} timestamp exceeds strict_time cutoff_ms={cutoff_ms}"
            )
        commit_oids = allowed_commits

    commit_set = set(commit_oids)

    # Collect all reachable objects (commits, trees, blobs) via ONE --batch-check call.
    obj_lines = _run_libra(
        libra_bin, ["rev-list", "--objects", base_commit], repo_dir, env=env
    ).stdout.splitlines()
    unique_oids: list[str] = []
    seen_oids: set[str] = set()
    for line in obj_lines:
        stripped = line.strip()
        if not stripped:
            continue
        oid = stripped.split(" ", 1)[0]
        if oid not in seen_oids:
            seen_oids.add(oid)
            unique_oids.append(oid)

    batch_check_out = _run_libra(
        libra_bin,
        ["cat-file", "--batch-check"],
        repo_dir,
        env=env,
        input_data="\n".join(unique_oids) + "\n",
    ).stdout
    objects: list[dict[str, Any]] = []
    for line in batch_check_out.splitlines():
        parts = line.strip().split(" ")
        if len(parts) < 3 or parts[1] == "missing":
            continue
        oid, kind, size_str = parts[0], parts[1], parts[2]
        if kind == "commit" and oid not in commit_set:
            continue
        if kind not in ("commit", "tree", "blob"):
            continue
        objects.append({"oid": oid, "kind": kind, "size": int(size_str)})

    if not objects or len(objects) > MAX_IMPORT_OBJECTS:
        raise ValueError(
            f"object count {len(objects)} outside import.rs bound 1..={MAX_IMPORT_OBJECTS}"
        )

    # Compute shallow cuts for parents outside `commit_set`.
    shallow_cuts: list[dict[str, str]] = []
    for oid in sorted(commit_oids):
        for parent in commit_meta[oid][0]:
            if parent not in commit_set:
                shallow_cuts.append({"child": oid, "parent": parent})

    # Determine cutoff sources and strictly enforce import.rs:189 128-source cap.
    selected_sources = list(source_commit_oids) if source_commit_oids is not None else [base_commit]
    if len(selected_sources) > MAX_IMPORT_SOURCES:
        raise SourceCutoffLimitExceeded(len(selected_sources), MAX_IMPORT_SOURCES)
    if not selected_sources:
        raise ValueError("history manifest requires at least 1 source")

    sources: list[dict[str, Any]] = []
    seen_sources: set[str] = set()
    for src_oid in selected_sources:
        if src_oid in seen_sources:
            raise ValueError(f"duplicate history source: {src_oid}")
        if src_oid not in commit_set:
            raise ValueError(f"history source {src_oid} is not in sealed commit inventory")
        seen_sources.add(src_oid)
        avail = (
            source_availability_ms[src_oid]
            if source_availability_ms and src_oid in source_availability_ms
            else commit_meta[src_oid][1]
        )
        if visibility_policy == "strict_time" and cutoff_ms is not None and avail > cutoff_ms:
            raise ValueError(
                f"source {src_oid} available_at_ms={avail} exceeds strict_time cutoff_ms={cutoff_ms}"
            )
        sources.append({"commit_oid": src_oid, "available_at_ms": max(0, int(avail))})

    sorted_commits = sorted(commit_oids)
    commit_inventory_sha256 = hashlib.sha256(
        ("\n".join(sorted_commits) + "\n").encode("utf-8")
    ).hexdigest()

    sorted_obj_lines = sorted(
        f"{obj['oid']} {obj['kind']} {obj['size']}\n" for obj in objects
    )
    object_inventory_sha256 = hashlib.sha256(
        "".join(sorted_obj_lines).encode("utf-8")
    ).hexdigest()

    return {
        "schema_version": 1,
        "repo_id": repo_id,
        "object_format": object_format,
        "base_commit": base_commit,
        "visibility_policy": visibility_policy,
        "cutoff_ms": cutoff_ms,
        "commit_oids": sorted_commits,
        "commit_inventory_sha256": commit_inventory_sha256,
        "objects": sorted(objects, key=lambda o: o["oid"]),
        "object_inventory_sha256": object_inventory_sha256,
        "shallow_cuts": shallow_cuts,
        "sources": sources,
    }
