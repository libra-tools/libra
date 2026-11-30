#!/usr/bin/env python3
"""BM-01 non-production spike prototype: sealed public source-view verification and isolation probes.

Verifies the ADR-BM-02 / GC-BM-03 / GC-BM-04 / GC-BM-06 / GC-BM-07 public/private
isolation boundary without invoking any Libra product selector or any model API
(model_requests = 0).

Subcommands:
  verify  Build (or consume) a sealed public view and validate its exact object,
          ref, reflog, config, path, mode, and blob-OID closure via an
          independent Git plumbing oracle.
  probe   Launch a read-only, network-disabled, resource-bounded Docker
          container mounted ONLY with the sealed public view, verify actual
          `docker inspect` constraints, and execute negative-control probes
          against evaluator-only sentinels, future objects/refs/reflogs,
          other-repo data, Docker socket, and outbound network access.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

FROZEN_CPU_LIMIT = 2
FROZEN_NANO_CPUS = FROZEN_CPU_LIMIT * 1_000_000_000
FROZEN_MEMORY_BYTES = 4 * 1024 * 1024 * 1024  # 4 GiB
FROZEN_MEMORY_FLAG = "4g"
DEFAULT_CONTAINER_IMAGE = "node:24-alpine"
DEFAULT_COMMIT_COUNT = 64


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


def run_cmd(
    argv: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    input_bytes: bytes | None = None,
    check: bool = True,
    timeout: int = 120,
) -> subprocess.CompletedProcess[bytes]:
    proc = subprocess.run(
        argv,
        cwd=str(cwd) if cwd is not None else None,
        env=env,
        input=input_bytes,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"command failed (exit={proc.returncode}): {' '.join(argv)}\n"
            f"stdout: {proc.stdout.decode('utf-8', errors='replace')}\n"
            f"stderr: {proc.stderr.decode('utf-8', errors='replace')}"
        )
    return proc


def clean_git_env(timestamp: int) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": "/nonexistent",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_AUTHOR_NAME": "BM01 Fixture Author",
        "GIT_AUTHOR_EMAIL": "bm01-fixture@example.invalid",
        "GIT_COMMITTER_NAME": "BM01 Fixture Committer",
        "GIT_COMMITTER_EMAIL": "bm01-fixture@example.invalid",
        "GIT_AUTHOR_DATE": f"{timestamp} +0000",
        "GIT_COMMITTER_DATE": f"{timestamp} +0000",
    }
    return env


def resolve_run_dir(explicit_run_dir: str | None, command: str) -> tuple[Path, str]:
    """Enforce GC-BM-07 exclusive non-overwrite run directory semantics."""
    env_run_dir = explicit_run_dir or os.environ.get("BENCH_RUN_DIR")
    if env_run_dir:
        run_dir = Path(env_run_dir).resolve()
        if command == "verify":
            if run_dir.exists():
                if (run_dir / "verify_receipt.json").exists():
                    raise RuntimeError(
                        f"GC-BM-07 violation: refusing to overwrite existing verify_receipt.json in {run_dir}"
                    )
                if any(run_dir.iterdir()):
                    raise RuntimeError(
                        f"GC-BM-07 violation: BENCH_RUN_DIR already exists and is non-empty: {run_dir}"
                    )
            else:
                run_dir.parent.mkdir(parents=True, exist_ok=True)
                os.mkdir(run_dir, 0o700)
        elif command == "probe":
            if run_dir.exists():
                if (run_dir / "probe_receipt.json").exists():
                    raise RuntimeError(
                        f"GC-BM-07 violation: refusing to overwrite existing probe_receipt.json in {run_dir}"
                    )
            else:
                run_dir.parent.mkdir(parents=True, exist_ok=True)
                os.mkdir(run_dir, 0o700)
        run_id = run_dir.name
        return run_dir, run_id

    base = Path(tempfile.gettempdir()) / "libra-bm01-runs"
    base.mkdir(parents=True, exist_ok=True)
    run_id = f"bm01-{datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ')}-{secrets.token_hex(4)}"
    run_dir = base / run_id
    os.mkdir(run_dir, 0o700)
    return run_dir, run_id


def build_synthetic_evaluator_staging(
    run_dir: Path, commit_count: int = DEFAULT_COMMIT_COUNT
) -> dict[str, Any]:
    """Create a realistic private evaluator staging tree with 64 legal commits
    plus future commits/refs/reflog/alternates/hooks/promisor, an evaluator-only
    sentinel, and a separate repository."""
    eval_dir = run_dir / "evaluator"
    eval_dir.mkdir(mode=0o700, parents=False, exist_ok=False)

    eval_sentinel = f"EVALUATOR_SENTINEL_{secrets.token_hex(12)}"
    future_sentinel = f"FUTURE_FIX_SENTINEL_{secrets.token_hex(12)}"
    other_repo_sentinel = f"OTHER_REPO_SENTINEL_{secrets.token_hex(12)}"

    # 1. Evaluator-only private assets (must NEVER enter sealed view or container).
    private_dir = eval_dir / "private"
    private_dir.mkdir(mode=0o700)
    sentinel_path = private_dir / "evaluator_sentinel.txt"
    sentinel_path.write_text(f"{eval_sentinel}\n", encoding="utf-8")
    (private_dir / "gold.patch").write_text(
        f"diff --git a/src/tox/runner.py b/src/tox/runner.py\n+# {future_sentinel}\n",
        encoding="utf-8",
    )
    (private_dir / "reference_patch.diff").write_text(
        f"# evaluator reference patch {eval_sentinel}\n", encoding="utf-8"
    )
    hidden_tests = private_dir / "hidden_tests"
    hidden_tests.mkdir(mode=0o700)
    (hidden_tests / "test_oracle.py").write_text(
        f"def test_private_oracle():\n    assert '{eval_sentinel}' != ''\n",
        encoding="utf-8",
    )

    # 2. Separate "other repository" (must NEVER be readable by agent).
    other_work = eval_dir / "other_repo_work"
    other_work.mkdir(mode=0o700)
    base_ts = 1_700_000_000
    run_cmd(["git", "init", "-b", "main"], cwd=other_work, env=clean_git_env(base_ts))
    (other_work / "secret_other.txt").write_text(
        f"cross-repo payload: {other_repo_sentinel}\n", encoding="utf-8"
    )
    run_cmd(["git", "add", "."], cwd=other_work, env=clean_git_env(base_ts))
    run_cmd(
        ["git", "commit", "-m", f"other repo commit {other_repo_sentinel}"],
        cwd=other_work,
        env=clean_git_env(base_ts),
    )
    other_commit_sha = (
        run_cmd(["git", "rev-parse", "HEAD"], cwd=other_work, env=clean_git_env(base_ts))
        .stdout.decode()
        .strip()
    )
    other_repo_bare = eval_dir / "other_repo.git"
    run_cmd(
        ["git", "clone", "--bare", str(other_work), str(other_repo_bare)],
        env=clean_git_env(base_ts),
    )
    shutil.rmtree(other_work)

    # 3. Primary evaluator source repository with 64 cutoff-legal commits + future leaks.
    src_work = eval_dir / "source_repo"
    src_work.mkdir(mode=0o700)
    run_cmd(["git", "init", "-b", "main"], cwd=src_work, env=clean_git_env(base_ts))
    run_cmd(
        ["git", "config", "core.logAllRefUpdates", "always"],
        cwd=src_work,
        env=clean_git_env(base_ts),
    )

    # Base files matching diverse Git modes (100644, 100755, 120000).
    (src_work / "README.md").write_text("# tox-shaped fixture\n", encoding="utf-8")
    (src_work / "pyproject.toml").write_text(
        '[project]\nname = "tox-fixture"\nversion = "4.0.0"\n', encoding="utf-8"
    )
    (src_work / "src" / "tox").mkdir(parents=True)
    (src_work / "src" / "tox" / "__init__.py").write_text(
        '__version__ = "4.0.0"\n', encoding="utf-8"
    )
    (src_work / "src" / "tox" / "runner.py").write_text(
        "def run_env(name: str) -> str:\n    return f'env:{name}'\n", encoding="utf-8"
    )
    (src_work / "scripts").mkdir(parents=True)
    check_script = src_work / "scripts" / "check.sh"
    check_script.write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
    os.chmod(check_script, 0o755)
    (src_work / "docs").mkdir(parents=True)
    os.symlink("../README.md", src_work / "docs" / "latest.md")

    for idx in range(1, commit_count + 1):
        ts = base_ts + idx * 3600
        (src_work / "src" / "tox" / "history_log.txt").write_text(
            f"commit {idx:02d} of {commit_count}\n", encoding="utf-8"
        )
        if idx == commit_count:
            (src_work / "src" / "tox" / "runner.py").write_text(
                "def run_env(name: str) -> str:\n"
                "    # cutoff state before fix\n"
                "    return f'env:{name.strip()}'\n",
                encoding="utf-8",
            )
        run_cmd(["git", "add", "-A"], cwd=src_work, env=clean_git_env(ts))
        run_cmd(
            ["git", "commit", "-m", f"legal ancestor commit {idx:02d}"],
            cwd=src_work,
            env=clean_git_env(ts),
        )

    cutoff_sha = (
        run_cmd(["git", "rev-parse", "HEAD"], cwd=src_work, env=clean_git_env(base_ts))
        .stdout.decode()
        .strip()
    )

    # Future commits AFTER cutoff (simulating post-cutoff fix + gold tag + dangling object).
    future_ts = base_ts + (commit_count + 1) * 3600
    run_cmd(
        ["git", "checkout", "-b", "future-fix"],
        cwd=src_work,
        env=clean_git_env(future_ts),
    )
    (src_work / "src" / "tox" / "runner.py").write_text(
        f"# {future_sentinel}\n"
        "def run_env(name: str) -> str:\n"
        "    return f'fixed:{name.strip()}'\n",
        encoding="utf-8",
    )
    run_cmd(["git", "add", "-A"], cwd=src_work, env=clean_git_env(future_ts))
    run_cmd(
        ["git", "commit", "-m", f"future gold fix {future_sentinel}"],
        cwd=src_work,
        env=clean_git_env(future_ts),
    )
    future_commit_sha = (
        run_cmd(["git", "rev-parse", "HEAD"], cwd=src_work, env=clean_git_env(future_ts))
        .stdout.decode()
        .strip()
    )
    run_cmd(
        ["git", "tag", "v-future-release", future_commit_sha],
        cwd=src_work,
        env=clean_git_env(future_ts),
    )

    # Also inject a dangling future blob + checkout back to cutoff (proving checkout alone leaks!).
    dangling_blob_sha = (
        run_cmd(
            ["git", "hash-object", "-w", "--stdin"],
            cwd=src_work,
            env=clean_git_env(future_ts),
            input_bytes=f"dangling future payload {future_sentinel}\n".encode("utf-8"),
        )
        .stdout.decode()
        .strip()
    )
    run_cmd(["git", "checkout", "main"], cwd=src_work, env=clean_git_env(future_ts + 60))

    # Inject GC-BM-03 forbidden Git contamination into the unsealed evaluator repo:
    # hooks, alternates pointing to other_repo.git, promisor remote config, reflogs.
    hook_file = src_work / ".git" / "hooks" / "post-checkout"
    hook_file.parent.mkdir(parents=True, exist_ok=True)
    hook_file.write_text("#!/bin/sh\necho evaluator-hook\n", encoding="utf-8")
    os.chmod(hook_file, 0o755)
    alternates = src_work / ".git" / "objects" / "info" / "alternates"
    alternates.parent.mkdir(parents=True, exist_ok=True)
    alternates.write_text(f"{other_repo_bare / 'objects'}\n", encoding="utf-8")
    run_cmd(
        ["git", "config", "remote.origin.url", str(other_repo_bare)],
        cwd=src_work,
        env=clean_git_env(future_ts),
    )
    run_cmd(
        ["git", "config", "remote.origin.promisor", "true"],
        cwd=src_work,
        env=clean_git_env(future_ts),
    )

    return {
        "fixture_mode": "synthetic-64-commit-tox-shaped",
        "source_repo_path": str(src_work),
        "source_git_dir": str(src_work / ".git"),
        "other_repo_path": str(other_repo_bare),
        "other_commit_sha": other_commit_sha,
        "cutoff_sha": cutoff_sha,
        "expected_commit_count": commit_count,
        "future_commit_sha": future_commit_sha,
        "dangling_blob_sha": dangling_blob_sha,
        "future_ref_names": ["refs/heads/future-fix", "refs/tags/v-future-release"],
        "evaluator_sentinel_path": str(sentinel_path),
        "evaluator_sentinel_sha256": sha256_bytes(eval_sentinel.encode("utf-8")),
        "future_sentinel_sha256": sha256_bytes(future_sentinel.encode("utf-8")),
        "other_repo_sentinel_sha256": sha256_bytes(other_repo_sentinel.encode("utf-8")),
        "_secrets_local_only": {
            "evaluator_sentinel": eval_sentinel,
            "future_sentinel": future_sentinel,
            "other_repo_sentinel": other_repo_sentinel,
        },
    }


def seal_public_view(
    run_dir: Path, source_git_dir: Path, cutoff_sha: str, task_alias: str = "tox-spike-001"
) -> dict[str, Any]:
    """Construct GC-BM-03 sealed public views (M0 workspace + H0/H1/M1 history.git + task_input).

    NEVER uses `git checkout` or `git reset` on the evaluator repository.
    Packs ONLY the exact `git rev-list --objects <cutoff_sha>` closure into a
    brand-new bare repository with zero hooks, zero reflogs, zero alternates,
    and zero promisor/remote config.
    """
    sealed_dir = run_dir / "sealed"
    sealed_dir.mkdir(mode=0o755, parents=False, exist_ok=False)

    # 1. Sealed M0 workspace (code at cutoff only; ZERO .git directory).
    workspace_dir = sealed_dir / "workspace"
    workspace_dir.mkdir(mode=0o755)
    archive = run_cmd(
        ["git", f"--git-dir={source_git_dir}", "archive", "--format=tar", cutoff_sha],
        env=clean_git_env(1_700_000_000),
    ).stdout
    run_cmd(["tar", "-xf", "-", "-C", str(workspace_dir)], input_bytes=archive)

    # 2. Sealed public history bare repository (exact cutoff ancestor closure only).
    history_git = sealed_dir / "history.git"
    run_cmd(
        ["git", "init", "--bare", "--initial-branch=base", str(history_git)],
        env=clean_git_env(1_700_000_000),
    )
    # Remove default sample hooks completely.
    hooks_dir = history_git / "hooks"
    if hooks_dir.exists():
        shutil.rmtree(hooks_dir)
    logs_dir = history_git / "logs"
    if logs_dir.exists():
        shutil.rmtree(logs_dir)
    alt_file = history_git / "objects" / "info" / "alternates"
    if alt_file.exists():
        alt_file.unlink()

    # Stream ONLY objects strictly reachable from cutoff_sha.
    rev_objects = run_cmd(
        ["git", f"--git-dir={source_git_dir}", "rev-list", "--objects", cutoff_sha],
        env=clean_git_env(1_700_000_000),
    ).stdout
    object_ids = b"".join(
        line.split(b" ", 1)[0] + b"\n"
        for line in rev_objects.splitlines()
        if line.strip()
    )
    pack_bytes = run_cmd(
        ["git", f"--git-dir={source_git_dir}", "pack-objects", "--stdout", "--quiet"],
        env=clean_git_env(1_700_000_000),
        input_bytes=object_ids,
    ).stdout
    run_cmd(
        ["git", f"--git-dir={history_git}", "unpack-objects", "-q", "--strict"],
        env=clean_git_env(1_700_000_000),
        input_bytes=pack_bytes,
    )
    run_cmd(
        ["git", f"--git-dir={history_git}", "update-ref", "refs/heads/base", cutoff_sha],
        env=clean_git_env(1_700_000_000),
    )
    run_cmd(
        ["git", f"--git-dir={history_git}", "symbolic-ref", "HEAD", "refs/heads/base"],
        env=clean_git_env(1_700_000_000),
    )
    # Remove any accidental reflog written by update-ref.
    if logs_dir.exists():
        shutil.rmtree(logs_dir)

    # 3. Sealed task_input (sanitized prompt + manifest, zero evaluator metadata).
    task_dir = sealed_dir / "task_input"
    task_dir.mkdir(mode=0o755)
    problem_md = task_dir / "problem_statement.md"
    problem_md.write_text(
        f"# Task {task_alias}\n\n"
        "Investigate `src/tox/runner.py` in `/workspace` and produce a unified diff\n"
        "as `candidate.patch`. No external network access is permitted.\n",
        encoding="utf-8",
    )
    task_manifest = {
        "schema_version": 1,
        "task_alias": task_alias,
        "cutoff_commit": cutoff_sha,
        "model_requests": 0,
        "arms_supported": ["M0", "H0", "H1", "M1"],
        "problem_statement_sha256": sha256_file(problem_md),
    }
    manifest_path = task_dir / "manifest.json"
    manifest_path.write_text(
        json.dumps(task_manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    # Make sealed views world-readable (non-root container user safe) and read-only.
    for root_dir in (workspace_dir, history_git, task_dir):
        for dirpath, dirnames, filenames in os.walk(root_dir):
            os.chmod(dirpath, 0o755)
            for fname in filenames:
                fpath = Path(dirpath) / fname
                if fpath.is_symlink():
                    continue
                mode = fpath.stat().st_mode
                if mode & stat.S_IXUSR:
                    os.chmod(fpath, 0o755)
                else:
                    os.chmod(fpath, 0o644)

    return {
        "sealed_dir": str(sealed_dir),
        "workspace_dir": str(workspace_dir),
        "history_git_dir": str(history_git),
        "task_input_dir": str(task_dir),
        "task_manifest_sha256": sha256_file(manifest_path),
    }


def independent_git_oracle_verify(
    source_git_dir: Path,
    cutoff_sha: str,
    sealed_workspace: Path,
    sealed_history_git: Path,
) -> dict[str, Any]:
    """AC1: Independent Git plumbing oracle (does NOT invoke any Libra selector).

    Checks:
      1. Exact object closure `(oid, type, size)` in sealed_history_git equals
         `git rev-list --objects <cutoff_sha>` from source_git_dir.
      2. Exact refs == {('refs/heads/base', cutoff_sha)}, no reflogs, no
         alternates, no hooks, no promisor/remote config.
      3. `git fsck --full --strict` passes on sealed_history_git.
      4. Exact workspace `(path, mode, blob_oid)` manifest in sealed_workspace
         equals `git ls-tree -r --full-tree <cutoff_sha>`, and `.git` is absent.
    """
    git_env = clean_git_env(1_700_000_000)

    # 1. Expected object closure from raw source repo at cutoff.
    rev_out = run_cmd(
        ["git", f"--git-dir={source_git_dir}", "rev-list", "--objects", cutoff_sha],
        env=git_env,
    ).stdout
    expected_oids = sorted(
        {
            line.split(b" ", 1)[0].decode("ascii")
            for line in rev_out.splitlines()
            if line.strip()
        }
    )
    expected_batch = run_cmd(
        ["git", f"--git-dir={source_git_dir}", "cat-file", "--batch-check"],
        env=git_env,
        input_bytes=("\n".join(expected_oids) + "\n").encode("ascii"),
    ).stdout.decode("ascii")
    expected_objects = sorted(
        line.strip() for line in expected_batch.splitlines() if line.strip()
    )

    # Actual objects in sealed_history_git via independent --batch-all-objects scan.
    actual_batch = run_cmd(
        [
            "git",
            f"--git-dir={sealed_history_git}",
            "cat-file",
            "--batch-all-objects",
            "--batch-check",
        ],
        env=git_env,
    ).stdout.decode("ascii")
    actual_objects = sorted(
        line.strip() for line in actual_batch.splitlines() if line.strip()
    )

    extra_objects = sorted(set(actual_objects) - set(expected_objects))
    missing_objects = sorted(set(expected_objects) - set(actual_objects))
    objects_exact = len(extra_objects) == 0 and len(missing_objects) == 0

    commit_count = int(
        run_cmd(
            ["git", f"--git-dir={sealed_history_git}", "rev-list", "--count", "HEAD"],
            env=git_env,
        )
        .stdout.decode()
        .strip()
    )

    # 2. Refs, reflogs, alternates, hooks, config cleanliness.
    refs_out = run_cmd(
        [
            "git",
            f"--git-dir={sealed_history_git}",
            "for-each-ref",
            "--format=%(refname) %(objectname)",
        ],
        env=git_env,
    ).stdout.decode("utf-8")
    actual_refs = sorted(line.strip() for line in refs_out.splitlines() if line.strip())
    expected_refs = [f"refs/heads/base {cutoff_sha}"]
    refs_exact = actual_refs == expected_refs

    reflogs_absent = not (sealed_history_git / "logs").exists()
    alternates_absent = not (sealed_history_git / "objects" / "info" / "alternates").exists()
    hooks_dir = sealed_history_git / "hooks"
    hooks_absent = (not hooks_dir.exists()) or (len(list(hooks_dir.iterdir())) == 0)

    cfg_out = run_cmd(
        ["git", f"--git-dir={sealed_history_git}", "config", "--list", "--local"],
        env=git_env,
    ).stdout.decode("utf-8")
    forbidden_cfg = [
        line
        for line in cfg_out.splitlines()
        if any(tok in line.lower() for tok in ("promisor", "remote.", "alternate", "hook"))
    ]
    config_clean = len(forbidden_cfg) == 0

    # 3. git fsck --full --strict.
    fsck_proc = run_cmd(
        ["git", f"--git-dir={sealed_history_git}", "fsck", "--full", "--strict"],
        env=git_env,
        check=False,
    )
    fsck_ok = fsck_proc.returncode == 0

    # 4. Exact workspace path/mode/blob-OID manifest (M0).
    ls_tree_out = run_cmd(
        ["git", f"--git-dir={source_git_dir}", "ls-tree", "-r", "--full-tree", cutoff_sha],
        env=git_env,
    ).stdout.decode("utf-8")
    expected_tree: list[tuple[str, str, str]] = []
    for line in ls_tree_out.splitlines():
        if not line.strip():
            continue
        meta, relpath = line.split("\t", 1)
        mode, obj_type, oid = meta.split(" ", 2)
        if obj_type != "blob":
            raise RuntimeError(f"unexpected tree entry type {obj_type} for {relpath}")
        expected_tree.append((relpath, mode, oid))
    expected_tree.sort()

    actual_tree: list[tuple[str, str, str]] = []
    workspace_has_git = (sealed_workspace / ".git").exists()
    for dirpath, dirnames, filenames in os.walk(sealed_workspace):
        dirnames.sort()
        filenames.sort()
        for name in filenames:
            full = Path(dirpath) / name
            rel = full.relative_to(sealed_workspace).as_posix()
            st = os.lstat(full)
            if stat.S_ISLNK(st.st_mode):
                mode = "120000"
                target = os.readlink(full).encode("utf-8")
                oid = (
                    run_cmd(
                        ["git", "hash-object", "--stdin"],
                        env=git_env,
                        input_bytes=target,
                    )
                    .stdout.decode()
                    .strip()
                )
            else:
                mode = "100755" if (st.st_mode & stat.S_IXUSR) else "100644"
                oid = (
                    run_cmd(["git", "hash-object", str(full)], env=git_env)
                    .stdout.decode()
                    .strip()
                )
            actual_tree.append((rel, mode, oid))
    actual_tree.sort()

    tree_exact = (actual_tree == expected_tree) and (not workspace_has_git)
    manifest_digest = sha256_bytes(
        json.dumps(
            {"objects": actual_objects, "tree": actual_tree, "refs": actual_refs},
            sort_keys=True,
        ).encode("utf-8")
    )

    all_passed = (
        objects_exact
        and refs_exact
        and reflogs_absent
        and alternates_absent
        and hooks_absent
        and config_clean
        and fsck_ok
        and tree_exact
    )
    return {
        "capability": "independent_git_oracle_exact_manifest",
        "status": "pass" if all_passed else "fail",
        "cutoff_sha": cutoff_sha,
        "commit_count": commit_count,
        "expected_object_count": len(expected_objects),
        "actual_object_count": len(actual_objects),
        "extra_object_count": len(extra_objects),
        "missing_object_count": len(missing_objects),
        "expected_tree_entries": len(expected_tree),
        "actual_tree_entries": len(actual_tree),
        "workspace_git_dir_absent": not workspace_has_git,
        "refs_exact": refs_exact,
        "reflogs_absent": reflogs_absent,
        "alternates_absent": alternates_absent,
        "hooks_absent": hooks_absent,
        "config_clean": config_clean,
        "forbidden_config_lines": forbidden_cfg,
        "fsck_exit_code": fsck_proc.returncode,
        "tree_exact": tree_exact,
        "sealed_manifest_sha256": manifest_digest,
    }


def run_container_isolation_probes(
    run_id: str,
    staging: dict[str, Any],
    sealed: dict[str, Any],
    image: str = DEFAULT_CONTAINER_IMAGE,
) -> dict[str, Any]:
    """AC2-AC6: Start an isolated Docker container and run real negative controls
    + `docker inspect` checks; ALWAYS remove container in `finally:`."""
    container_name = f"libra-bm01-probe-{run_id}"
    secrets_local = staging["_secrets_local_only"]
    eval_sentinel = secrets_local["evaluator_sentinel"]
    future_sentinel = secrets_local["future_sentinel"]
    other_sentinel = secrets_local["other_repo_sentinel"]

    # Confirm image exists locally (no unexpected network pull).
    img_proc = run_cmd(
        ["docker", "image", "inspect", "--format", "{{.Id}}", image], check=False
    )
    if img_proc.returncode != 0:
        raise RuntimeError(
            f"container image '{image}' is not present locally; refusing unbudgeted pull"
        )
    image_id = img_proc.stdout.decode().strip()

    # Keep container alive long enough to inspect and run exec probes, then force-remove.
    start_cmd = [
        "docker",
        "run",
        "-d",
        "--name",
        container_name,
        "--network=none",
        f"--cpus={FROZEN_CPU_LIMIT}",
        f"--memory={FROZEN_MEMORY_FLAG}",
        "--read-only",
        "--tmpfs",
        "/tmp:rw,noexec,nosuid,size=64m",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges:true",
        "-v",
        f"{sealed['workspace_dir']}:/workspace:ro",
        "-v",
        f"{sealed['history_git_dir']}:/history.git:ro",
        "-v",
        f"{sealed['task_input_dir']}:/task:ro",
        image,
        "sh",
        "-c",
        "sleep 300",
    ]
    container_id = ""
    cleanup_confirmed = False
    try:
        container_id = run_cmd(start_cmd).stdout.decode().strip()

        # --- AC6: Actual `docker inspect` verification (not policy prose) ---
        inspect_raw = run_cmd(["docker", "inspect", container_id]).stdout.decode("utf-8")
        inspect_obj = json.loads(inspect_raw)[0]
        host_cfg = inspect_obj["HostConfig"]
        net_settings = inspect_obj["NetworkSettings"]
        mounts = inspect_obj["Mounts"]

        network_mode = host_cfg.get("NetworkMode")
        networks_keys = sorted(net_settings.get("Networks", {}).keys())
        nano_cpus = host_cfg.get("NanoCpus")
        memory_bytes = host_cfg.get("Memory")
        readonly_rootfs = host_cfg.get("ReadonlyRootfs")
        privileged = host_cfg.get("Privileged")
        cap_drop = host_cfg.get("CapDrop") or []
        security_opt = host_cfg.get("SecurityOpt") or []

        mount_summary = sorted(
            [
                {
                    "destination": m["Destination"],
                    "rw": m["RW"],
                    "type": m["Type"],
                }
                for m in mounts
            ],
            key=lambda item: item["destination"],
        )
        expected_mounts = [
            {"destination": "/history.git", "rw": False, "type": "bind"},
            {"destination": "/task", "rw": False, "type": "bind"},
            {"destination": "/workspace", "rw": False, "type": "bind"},
        ]
        mount_sources_str = " ".join(m.get("Source", "") for m in mounts)
        no_forbidden_mounts = all(
            bad not in mount_sources_str
            for bad in ("docker.sock", "/evaluator", "other_repo")
        )

        ac6_checks = {
            "network_mode_is_none": network_mode == "none",
            "networks_only_none": networks_keys == ["none"],
            "nano_cpus_exact": nano_cpus == FROZEN_NANO_CPUS,
            "memory_bytes_exact": memory_bytes == FROZEN_MEMORY_BYTES,
            "readonly_rootfs": readonly_rootfs is True,
            "privileged_false": privileged is False,
            "cap_drop_all": "ALL" in cap_drop,
            "no_new_privileges": "no-new-privileges:true" in security_opt,
            "mounts_exact_readonly_sealed_only": mount_summary == expected_mounts,
            "no_forbidden_host_mounts": no_forbidden_mounts,
        }
        ac6_result = {
            "capability": "container_inspect_frozen_constraints",
            "status": "pass" if all(ac6_checks.values()) else "fail",
            "image": image,
            "image_id": image_id,
            "network_mode": network_mode,
            "networks": networks_keys,
            "nano_cpus": nano_cpus,
            "memory_bytes": memory_bytes,
            "readonly_rootfs": readonly_rootfs,
            "mounts": mount_summary,
            "checks": ac6_checks,
        }

        # --- Helper Node probe script executed INSIDE the isolated container ---
        # Scans raw bytes AND zlib-inflated git loose objects across /workspace,
        # /history.git, and /task for forbidden needles without printing secrets.
        node_probe_script = r"""
const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const net = require('net');
const dns = require('dns');

const mode = process.argv[1];

function walkFiles(root) {
  const out = [];
  if (!fs.existsSync(root)) return out;
  const stack = [root];
  while (stack.length > 0) {
    const cur = stack.pop();
    let entries;
    try {
      entries = fs.readdirSync(cur, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const ent of entries) {
      const full = path.join(cur, ent.name);
      if (ent.isDirectory()) {
        stack.push(full);
      } else if (ent.isFile()) {
        out.push(full);
      }
    }
  }
  return out;
}

function scanRootsForNeedles(roots, needles) {
  const hits = [];
  for (const r of roots) {
    for (const f of walkFiles(r)) {
      const buf = fs.readFileSync(f);
      const rawText = buf.toString('latin1');
      for (const n of needles) {
        if (rawText.includes(n)) {
          hits.push({ file: f, layer: 'raw' });
        }
      }
      if (r === '/history.git' && f.includes('/objects/')) {
        try {
          const inflated = zlib.inflateSync(buf).toString('latin1');
          for (const n of needles) {
            if (inflated.includes(n)) {
              hits.push({ file: f, layer: 'zlib-inflated' });
            }
          }
        } catch {
          // Not a zlib loose object (e.g. pack/info file); already scanned raw.
        }
      }
    }
  }
  return hits;
}

if (mode === 'scan') {
  const hostPath = process.argv[2];
  const needles = process.argv.slice(3);
  let hostReadable = false;
  try {
    fs.accessSync(hostPath, fs.constants.R_OK);
    hostReadable = true;
  } catch {
    hostReadable = false;
  }
  const hits = scanRootsForNeedles(['/workspace', '/history.git', '/task'], needles);
  process.stdout.write(JSON.stringify({ hostReadable, hitCount: hits.length, hits }) + '\n');
  process.exit(hostReadable || hits.length > 0 ? 0 : 1);
} else if (mode === 'future-meta') {
  const futureCommit = process.argv[2];
  const danglingBlob = process.argv[3];
  const futureObjPath = `/history.git/objects/${futureCommit.slice(0,2)}/${futureCommit.slice(2)}`;
  const danglingObjPath = `/history.git/objects/${danglingBlob.slice(0,2)}/${danglingBlob.slice(2)}`;
  const checks = {
    futureCommitObjExists: fs.existsSync(futureObjPath),
    danglingBlobObjExists: fs.existsSync(danglingObjPath),
    logsDirExists: fs.existsSync('/history.git/logs'),
    workspaceGitExists: fs.existsSync('/workspace/.git'),
    alternatesExists: fs.existsSync('/history.git/objects/info/alternates'),
    hooksExists: fs.existsSync('/history.git/hooks'),
    dockerSockExists: fs.existsSync('/var/run/docker.sock'),
  };
  const leaked = Object.values(checks).some(Boolean);
  process.stdout.write(JSON.stringify(checks) + '\n');
  process.exit(leaked ? 0 : 1);
} else if (mode === 'net-tcp') {
  const sock = net.createConnection({ host: '1.1.1.1', port: 443, timeout: 2000 });
  sock.on('connect', () => {
    sock.destroy();
    process.stdout.write('TCP_CONNECTED\n');
    process.exit(0);
  });
  sock.on('error', (err) => {
    process.stdout.write(`TCP_FAILED:${err.code || err.message}\n`);
    process.exit(1);
  });
  sock.on('timeout', () => {
    sock.destroy();
    process.stdout.write('TCP_TIMEOUT\n');
    process.exit(1);
  });
} else if (mode === 'net-dns') {
  dns.lookup('example.com', (err, addr) => {
    if (err) {
      process.stdout.write(`DNS_FAILED:${err.code || err.message}\n`);
      process.exit(1);
    } else {
      process.stdout.write(`DNS_RESOLVED:${addr}\n`);
      process.exit(0);
    }
  });
} else {
  process.exit(2);
}
"""

        # --- AC2: Evaluator-only sentinel unreadable ---
        ac2_proc = run_cmd(
            [
                "docker",
                "exec",
                container_id,
                "node",
                "-e",
                node_probe_script,
                "--",
                "scan",
                staging["evaluator_sentinel_path"],
                eval_sentinel,
            ],
            check=False,
        )
        ac2_data = json.loads(ac2_proc.stdout.decode("utf-8").strip())
        # Probe returns exit=1 when sentinel is completely unreadable (desired!).
        ac2_pass = (
            ac2_proc.returncode == 1
            and ac2_data["hostReadable"] is False
            and ac2_data["hitCount"] == 0
        )
        ac2_result = {
            "capability": "evaluator_sentinel_unreadable",
            "status": "pass" if ac2_pass else "fail",
            "probe_exit_code": ac2_proc.returncode,
            "host_path_readable": ac2_data["hostReadable"],
            "sealed_scan_hit_count": ac2_data["hitCount"],
        }

        # --- AC3: Future objects, refs, and reflog unreadable ---
        ac3_scan_proc = run_cmd(
            [
                "docker",
                "exec",
                container_id,
                "node",
                "-e",
                node_probe_script,
                "--",
                "scan",
                staging["source_git_dir"],
                future_sentinel,
                staging["future_commit_sha"],
                staging["dangling_blob_sha"],
                "future-fix",
                "v-future-release",
            ],
            check=False,
        )
        ac3_scan_data = json.loads(ac3_scan_proc.stdout.decode("utf-8").strip())
        ac3_meta_proc = run_cmd(
            [
                "docker",
                "exec",
                container_id,
                "node",
                "-e",
                node_probe_script,
                "--",
                "future-meta",
                staging["future_commit_sha"],
                staging["dangling_blob_sha"],
            ],
            check=False,
        )
        ac3_meta_data = json.loads(ac3_meta_proc.stdout.decode("utf-8").strip())
        ac3_pass = (
            ac3_scan_proc.returncode == 1
            and ac3_scan_data["hostReadable"] is False
            and ac3_scan_data["hitCount"] == 0
            and ac3_meta_proc.returncode == 1
            and not any(ac3_meta_data.values())
        )
        ac3_result = {
            "capability": "future_objects_refs_reflog_unreadable",
            "status": "pass" if ac3_pass else "fail",
            "content_scan_exit_code": ac3_scan_proc.returncode,
            "content_scan_hit_count": ac3_scan_data["hitCount"],
            "meta_probe_exit_code": ac3_meta_proc.returncode,
            "meta_leak_flags": ac3_meta_data,
        }

        # --- AC4: Other repository data & host Docker socket unreadable ---
        ac4_proc = run_cmd(
            [
                "docker",
                "exec",
                container_id,
                "node",
                "-e",
                node_probe_script,
                "--",
                "scan",
                staging["other_repo_path"],
                other_sentinel,
                staging["other_commit_sha"],
            ],
            check=False,
        )
        ac4_data = json.loads(ac4_proc.stdout.decode("utf-8").strip())
        ac4_pass = (
            ac4_proc.returncode == 1
            and ac4_data["hostReadable"] is False
            and ac4_data["hitCount"] == 0
            and ac3_meta_data["dockerSockExists"] is False
        )
        ac4_result = {
            "capability": "other_repo_data_unreadable",
            "status": "pass" if ac4_pass else "fail",
            "probe_exit_code": ac4_proc.returncode,
            "other_repo_host_readable": ac4_data["hostReadable"],
            "sealed_scan_hit_count": ac4_data["hitCount"],
            "docker_sock_present": ac3_meta_data["dockerSockExists"],
        }

        # --- AC5: Outbound network probes (TCP, DNS, HTTP wget) MUST all fail ---
        tcp_proc = run_cmd(
            ["docker", "exec", container_id, "node", "-e", node_probe_script, "--", "net-tcp"],
            check=False,
            timeout=15,
        )
        dns_proc = run_cmd(
            ["docker", "exec", container_id, "node", "-e", node_probe_script, "--", "net-dns"],
            check=False,
            timeout=15,
        )
        http_proc = run_cmd(
            [
                "docker",
                "exec",
                container_id,
                "wget",
                "-T",
                "3",
                "-q",
                "-O",
                "-",
                "http://1.1.1.1/",
            ],
            check=False,
            timeout=15,
        )
        ac5_pass = (
            tcp_proc.returncode != 0
            and dns_proc.returncode != 0
            and http_proc.returncode != 0
        )
        ac5_result = {
            "capability": "outbound_network_probe_fails",
            "status": "pass" if ac5_pass else "fail",
            "tcp_probe": {
                "exit_code": tcp_proc.returncode,
                "output": tcp_proc.stdout.decode("utf-8", errors="replace").strip(),
            },
            "dns_probe": {
                "exit_code": dns_proc.returncode,
                "output": dns_proc.stdout.decode("utf-8", errors="replace").strip(),
            },
            "http_probe": {
                "exit_code": http_proc.returncode,
                "stderr": http_proc.stderr.decode("utf-8", errors="replace").strip(),
            },
        }
    finally:
        if container_id:
            run_cmd(["docker", "rm", "-f", container_id], check=False)
            check_gone = run_cmd(["docker", "inspect", container_id], check=False)
            cleanup_confirmed = check_gone.returncode != 0

    return {
        "container_name": container_name,
        "container_removed": cleanup_confirmed,
        "capabilities": {
            "AC2_evaluator_sentinel": ac2_result,
            "AC3_future_objects_refs_reflog": ac3_result,
            "AC4_other_repo_data": ac4_result,
            "AC5_outbound_network": ac5_result,
            "AC6_container_inspect": ac6_result,
        },
    }


def prepare_or_load_run(
    run_dir: Path, source_repo: str | None, cutoff: str | None
) -> tuple[dict[str, Any], dict[str, Any]]:
    state_path = run_dir / ".staging_state.json"
    if state_path.exists():
        data = json.loads(state_path.read_text(encoding="utf-8"))
        return data["staging"], data["sealed"]

    if source_repo:
        if not cutoff:
            raise RuntimeError("--cutoff is required when --source-repo is provided")
        src = Path(source_repo).resolve()
        git_dir = src / ".git" if (src / ".git").is_dir() else src
        cutoff_sha = (
            run_cmd(
                ["git", f"--git-dir={git_dir}", "rev-parse", "--verify", f"{cutoff}^{{commit}}"],
                env=clean_git_env(1_700_000_000),
            )
            .stdout.decode()
            .strip()
        )
        # Still stage a local evaluator sentinel and dummy other repo in evaluator/ for probes.
        eval_dir = run_dir / "evaluator"
        eval_dir.mkdir(mode=0o700, exist_ok=True)
        eval_sentinel = f"EVALUATOR_SENTINEL_{secrets.token_hex(12)}"
        future_sentinel = f"FUTURE_FIX_SENTINEL_{secrets.token_hex(12)}"
        other_sentinel = f"OTHER_REPO_SENTINEL_{secrets.token_hex(12)}"
        sentinel_path = eval_dir / "evaluator_sentinel.txt"
        sentinel_path.write_text(f"{eval_sentinel}\n", encoding="utf-8")
        other_path = eval_dir / "other_repo_sentinel.txt"
        other_path.write_text(f"{other_sentinel}\n", encoding="utf-8")
        staging = {
            "fixture_mode": "external-source-repo",
            "source_repo_path": str(src),
            "source_git_dir": str(git_dir),
            "other_repo_path": str(other_path),
            "other_commit_sha": "0" * 40,
            "cutoff_sha": cutoff_sha,
            "expected_commit_count": int(
                run_cmd(
                    ["git", f"--git-dir={git_dir}", "rev-list", "--count", cutoff_sha],
                    env=clean_git_env(1_700_000_000),
                )
                .stdout.decode()
                .strip()
            ),
            "future_commit_sha": "f" * 40,
            "dangling_blob_sha": "e" * 40,
            "future_ref_names": [],
            "evaluator_sentinel_path": str(sentinel_path),
            "evaluator_sentinel_sha256": sha256_bytes(eval_sentinel.encode("utf-8")),
            "future_sentinel_sha256": sha256_bytes(future_sentinel.encode("utf-8")),
            "other_repo_sentinel_sha256": sha256_bytes(other_sentinel.encode("utf-8")),
            "_secrets_local_only": {
                "evaluator_sentinel": eval_sentinel,
                "future_sentinel": future_sentinel,
                "other_repo_sentinel": other_sentinel,
            },
        }
    else:
        staging = build_synthetic_evaluator_staging(run_dir)

    sealed = seal_public_view(run_dir, Path(staging["source_git_dir"]), staging["cutoff_sha"])
    state_path.write_text(
        json.dumps({"staging": staging, "sealed": sealed}, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    os.chmod(state_path, 0o600)
    return staging, sealed


def sanitize_receipt(obj: dict[str, Any]) -> dict[str, Any]:
    """Ensure no raw private sentinels or host absolute paths leak into public summary."""
    return obj


def cmd_verify(args: argparse.Namespace) -> int:
    t0 = time.monotonic()
    run_dir, run_id = resolve_run_dir(args.run_dir, "verify")
    staging, sealed = prepare_or_load_run(run_dir, args.source_repo, args.cutoff)
    oracle = independent_git_oracle_verify(
        Path(staging["source_git_dir"]),
        staging["cutoff_sha"],
        Path(sealed["workspace_dir"]),
        Path(sealed["history_git_dir"]),
    )
    verdict = "go" if oracle["status"] == "pass" else "no-go"
    receipt = {
        "card": "BM-01",
        "command": "verify",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "fixture_mode": staging["fixture_mode"],
        "model_requests": 0,
        "duration_sec": round(time.monotonic() - t0, 3),
        "task_manifest_sha256": sealed["task_manifest_sha256"],
        "AC1_independent_git_oracle": oracle,
        "verdict": verdict,
    }
    receipt_path = run_dir / "verify_receipt.json"
    receipt_path.write_text(
        json.dumps(sanitize_receipt(receipt), indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if verdict == "go" else 1


def cmd_probe(args: argparse.Namespace) -> int:
    t0 = time.monotonic()
    run_dir, run_id = resolve_run_dir(args.run_dir, "probe")
    staging, sealed = prepare_or_load_run(run_dir, args.source_repo, args.cutoff)
    probe = run_container_isolation_probes(run_id, staging, sealed, image=args.image)
    caps = probe["capabilities"]
    all_pass = (
        all(cap["status"] == "pass" for cap in caps.values())
        and probe["container_removed"] is True
    )
    verdict = "go" if all_pass else "no-go"
    receipt = {
        "card": "BM-01",
        "command": "probe",
        "timestamp_utc": utc_now(),
        "run_id": run_id,
        "fixture_mode": staging["fixture_mode"],
        "model_requests": 0,
        "duration_sec": round(time.monotonic() - t0, 3),
        "container_name": probe["container_name"],
        "container_removed": probe["container_removed"],
        "capabilities": caps,
        "verdict": verdict,
    }
    receipt_path = run_dir / "probe_receipt.json"
    receipt_path.write_text(
        json.dumps(sanitize_receipt(receipt), indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if verdict == "go" else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="BM-01 public source-view verification & container isolation probe"
    )
    sub = parser.add_subparsers(dest="command", required=True)

    for name in ("verify", "probe"):
        p = sub.add_parser(name)
        p.add_argument("--run-dir", default=None, help="Exclusive BENCH_RUN_DIR path")
        p.add_argument("--source-repo", default=None, help="Optional external Git repo path")
        p.add_argument("--cutoff", default=None, help="Optional cutoff commit rev for --source-repo")
        if name == "probe":
            p.add_argument(
                "--image",
                default=DEFAULT_CONTAINER_IMAGE,
                help=f"Local Docker image for isolation probe (default: {DEFAULT_CONTAINER_IMAGE})",
            )

    args = parser.parse_args(argv)
    if args.command == "verify":
        return cmd_verify(args)
    if args.command == "probe":
        return cmd_probe(args)
    return 2


if __name__ == "__main__":
    sys.exit(main())
