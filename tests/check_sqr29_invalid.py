#!/usr/bin/env python3
"""SQR-29 gate: verify `redb-default` without `storage-redb` fails compilation.

Usage (CI / A029.08):
    python3 tests/check_sqr29_invalid.py --missing-redb

The check invokes Cargo in a fresh, isolated build target directory with:
    cargo check --no-default-features --features storage-sqlite,redb-default
and asserts:
  - non-zero exit status
  - stderr contains the expected compile_error diagnostic `redb-default requires storage-redb`
    (accepted from either plain stderr or Cargo's JSON compiler-message stream when present)
  - the failure is the expected missing-engine compile error, not a Cargo feature-resolution error,
    a missing dependency, or a toolchain/environment failure.

`--self-test` runs fast offline tests using a temporary mocked `cargo` executable on PATH
so pytest (or CI self-checks) can verify both the positive case and negative failure modes
without compiling the workspace.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile

REPO_ROOT = Path(__file__).resolve().parents[1]
EXPECTED_DIAGNOSTIC = "redb-default requires storage-redb"
REQUIRED_CARGO_ARGS = (
    "check",
    "--no-default-features",
    "--features",
    "storage-sqlite,redb-default",
)

# Indicators that Cargo failed before rustc ever emitted our compile_error! diagnostic.
_CARGO_PRECHECK_FAILURE_PATTERNS = [
    re.compile(r"none of the selected packages contains this feature", re.IGNORECASE),
    re.compile(r"feature `[^`]+` .* does not exist", re.IGNORECASE),
    re.compile(r"failed to select a version for", re.IGNORECASE),
    re.compile(r"could not find `Cargo\.toml`", re.IGNORECASE),
    re.compile(r"couldn't read .*Cargo\.toml", re.IGNORECASE),
    re.compile(r"error: no matching package named", re.IGNORECASE),
    re.compile(r"rustup could not choose a version", re.IGNORECASE),
    re.compile(r"toolchain .* is not installed", re.IGNORECASE),
    re.compile(r"error: cannot find macro `compile_error`", re.IGNORECASE),
]


def _diagnostic_messages_from_json(stderr: str) -> list[dict]:
    """Extract compiler `message` objects from Cargo JSON lines (if emitted)."""
    messages: list[dict] = []
    for line in stderr.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict) and obj.get("reason") == "compiler-message":
            msg = obj.get("message")
            if isinstance(msg, dict):
                messages.append(msg)
    return messages


def evaluate_cargo_result(
    returncode: int,
    stdout: str,
    stderr: str,
    expected_diagnostic: str = EXPECTED_DIAGNOSTIC,
) -> tuple[bool, list[str]]:
    """Evaluate a cargo check run. Returns (passed, failure_reasons)."""
    reasons: list[str] = []
    combined = f"{stderr}\n{stdout}"

    if returncode == 0:
        reasons.append(
            "cargo check succeeded (exit 0) with `--features storage-sqlite,redb-default`; "
            "expected a build-time rejection of redb-default without storage-redb"
        )

    precheck_hits = [p.pattern for p in _CARGO_PRECHECK_FAILURE_PATTERNS if p.search(combined)]
    if precheck_hits:
        reasons.append(f"cargo failed before emitting the expected compile_error diagnostic: {precheck_hits[0]}")

    # Search plain stderr first, then structured rustc messages from JSON output.
    json_messages = _diagnostic_messages_from_json(stderr) + _diagnostic_messages_from_json(stdout)
    has_expected = expected_diagnostic in stderr
    if not has_expected:
        for msg in json_messages:
            rendered = msg.get("rendered") or ""
            if expected_diagnostic in rendered or expected_diagnostic in (msg.get("message") or ""):
                has_expected = True
                break
    if not has_expected:
        reasons.append(f"expected diagnostic {expected_diagnostic!r} not found in cargo output")

    # Per SQR-29 A029.08: "不得出现其他编译错误" (no other unrelated compile errors).
    # Collect error-level compiler diagnostics that do NOT mention the expected diagnostic.
    unrelated_errors: list[str] = []
    if json_messages:
        for msg in json_messages:
            if msg.get("level") != "error":
                continue
            text = f"{msg.get('message', '')} {msg.get('rendered', '')}"
            # Skip cargo's final summary "aborting due to N previous errors" or expected diagnostic.
            if expected_diagnostic in text or msg.get("code", {}) and msg.get("code", {}).get("code") == "E0601":
                if expected_diagnostic in text:
                    continue
            if "aborting due to" in text:
                continue
            unrelated_errors.append(msg.get("message") or text[:160])
    else:
        # Plain text fallback: look for `error[...]: ...` / `error: ...` blocks.
        error_blocks = re.split(r"(?=^error(?:\[E\d+\])?:\s)", stderr, flags=re.MULTILINE)[1:]
        for block in error_blocks:
            header = block.splitlines()[0] if block.splitlines() else ""
            if "aborting due to" in header:
                continue
            if expected_diagnostic in block:
                continue
            # Ignore cargo's generic failure summary line.
            if header.startswith("error: could not compile") and len(error_blocks) > 1:
                continue
            unrelated_errors.append(header)

    # Note: when compiling downstream crates in a workspace, other crates can emit follow-on errors.
    # However SQR-29 requires the missing-engine rejection to be the unique core-package diagnostic.
    # Only report unrelated rustc diagnostics (skip the root package summary / "cannot find feature"
    # only when there is no expected diagnostic, which is already reported above).
    filtered_unrelated = [
        e for e in unrelated_errors
        if "could not compile" not in e and EXPECTED_DIAGNOSTIC not in e
    ]
    if filtered_unrelated and has_expected:
        # Keep strict on extra *rustc* compile errors in libra-core (the SQR-29 card forbids other errors).
        reasons.append(f"unexpected additional compiler errors alongside the expected diagnostic: {filtered_unrelated[:3]}")

    return (not reasons), reasons


def run_missing_redb_check(
    repo_root: Path | None = None,
    cargo_bin: str | None = None,
    target_dir: Path | None = None,
    extra_args: list[str] | None = None,
) -> int:
    root = Path(repo_root) if repo_root is not None else REPO_ROOT
    env = os.environ.copy()
    # Keep rustup/cargo homes functional when callers isolate HOME, while ensuring
    # an isolated CARGO_TARGET_DIR so concurrent jobs never share build state.
    owned_target = target_dir is None and not env.get("CARGO_TARGET_DIR")
    if target_dir is not None:
        target = Path(target_dir)
        cleanup_target = False
    elif env.get("CARGO_TARGET_DIR"):
        target = Path(env["CARGO_TARGET_DIR"])
        cleanup_target = False
    else:
        tmp_root = Path(env.get("TMPDIR") or tempfile.gettempdir())
        tmp_root.mkdir(parents=True, exist_ok=True)
        target = Path(tempfile.mkdtemp(prefix="sqr29-cargo-target-", dir=str(tmp_root)))
        cleanup_target = True

    cargo_exe = cargo_bin or env.get("CARGO") or shutil.which("cargo") or "cargo"
    cmd = [cargo_exe, *REQUIRED_CARGO_ARGS]
    if extra_args:
        cmd.extend(extra_args)

    target.mkdir(parents=True, exist_ok=True)
    env["CARGO_TARGET_DIR"] = str(target)
    env.setdefault("CARGO_TERM_COLOR", "never")

    print(f"[sqr29] running in {root}: {' '.join(cmd)}", flush=True)
    print(f"[sqr29] CARGO_TARGET_DIR={target}", flush=True)
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(root),
            env=env,
            capture_output=True,
            text=True,
            timeout=int(env.get("SQR29_CARGO_TIMEOUT_SECS", "900")),
        )
    except FileNotFoundError:
        print(f"error: cargo executable not found: {cargo_exe}", file=sys.stderr)
        return 2
    except subprocess.TimeoutExpired as exc:
        print(f"error: cargo check timed out: {exc}", file=sys.stderr)
        return 2
    finally:
        if owned_target and cleanup_target:
            shutil.rmtree(target, ignore_errors=True)

    passed, reasons = evaluate_cargo_result(proc.returncode, proc.stdout, proc.stderr)
    if passed:
        print(f"PASS: {EXPECTED_DIAGNOSTIC} compile rejection verified (cargo exit {proc.returncode})")
        return 0

    print("FAIL: SQR-29 missing-redb gate failed:", file=sys.stderr)
    for reason in reasons:
        print(f"  - {reason}", file=sys.stderr)
    print("--- cargo stderr (tail) ---", file=sys.stderr)
    stderr_tail = (proc.stderr or proc.stdout or "")[-4000:]
    print(stderr_tail, file=sys.stderr)
    return 1


# ---------------------------------------------------------------------------
# Self-test using a temporary mocked `cargo` executable on PATH
# ---------------------------------------------------------------------------

_CARGO_STUB_TEMPLATE = r"""#!/usr/bin/env python3
import json, os, sys

mode = os.environ.get("SQR29_MOCK_CARGO_MODE", "valid")
args = sys.argv[1:]
if args != ["check", "--no-default-features", "--features", "storage-sqlite,redb-default"]:
    sys.stderr.write("unexpected cargo args: " + repr(args) + "\n")
    sys.exit(97)
if not os.environ.get("CARGO_TARGET_DIR"):
    sys.stderr.write("CARGO_TARGET_DIR not set\n")
    sys.exit(96)

if mode == "valid":
    sys.stderr.write(
        "   Compiling libra-core v0.30.812 (/synthetic/crates/libra-core)\n"
        "error: redb-default requires storage-redb\n"
        "  --> crates/libra-core/src/storage/backend.rs:20:1\n"
        "   |\n"
        "20 | compile_error!(\"redb-default requires storage-redb\");\n"
        "   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n"
        "error: could not compile `libra-core` (lib) due to 1 previous error\n"
    )
    sys.exit(101)
elif mode == "json_valid":
    payload = {
        "reason": "compiler-message",
        "package_id": "libra-core 0.30.812 (path+file:///synthetic/crates/libra-core)",
        "target": {"name": "libra_core", "kind": ["lib"]},
        "message": {
            "message": "redb-default requires storage-redb",
            "code": {"code": "custom", "explanation": None},
            "level": "error",
            "rendered": "error: redb-default requires storage-redb\n",
        },
    }
    sys.stdout.write(json.dumps(payload) + "\n")
    sys.stderr.write("error: could not compile `libra-core` (lib) due to 1 previous error\n")
    sys.exit(101)
elif mode == "success":
    sys.stdout.write("Finished dev profile\n")
    sys.exit(0)
elif mode == "feature_missing":
    sys.stderr.write("error: none of the selected packages contains this feature: redb-default\n")
    sys.exit(101)
elif mode == "toolchain_failure":
    sys.stderr.write("error: rustup could not choose a version of cargo to run\n")
    sys.exit(1)
elif mode == "unrelated_error":
    sys.stderr.write(
        "error: redb-default requires storage-redb\n"
        "error[E0308]: mismatched types\n --> src/lib.rs:10:5\n"
    )
    sys.exit(101)
elif mode == "wrong_message":
    sys.stderr.write("error[E0433]: failed to resolve: use of undeclared crate or module `redb`\n")
    sys.exit(101)
else:
    sys.stderr.write("unknown mock mode\n")
    sys.exit(99)
"""


def run_self_test() -> int:
    """Exercise evaluate_cargo_result and the end-to-end mocked PATH invocation."""
    failures: list[str] = []

    def expect(cond: bool, label: str) -> None:
        if not cond:
            failures.append(label)

    # 1. Direct evaluator unit checks.
    ok, _ = evaluate_cargo_result(101, "", "error: redb-default requires storage-redb\n")
    expect(ok, "valid plain compile_error must pass")
    ok, _ = evaluate_cargo_result(0, "", "error: redb-default requires storage-redb\n")
    expect(not ok, "exit 0 must fail")
    ok, _ = evaluate_cargo_result(101, "", "error: none of the selected packages contains this feature: redb-default\n")
    expect(not ok, "cargo feature-resolution error must fail")
    ok, _ = evaluate_cargo_result(101, "", "error[E0308]: mismatched types\n")
    expect(not ok, "unrelated compile error must fail")

    # 2. End-to-end invocation via a mocked `cargo` on PATH in a temp directory.
    tmp_parent = Path(os.environ.get("TMPDIR") or tempfile.gettempdir())
    tmp_parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="sqr29-self-test-", dir=str(tmp_parent)) as tmp:
        tmp_path = Path(tmp)
        bin_dir = tmp_path / "bin"
        bin_dir.mkdir()
        cargo_stub = bin_dir / "cargo"
        cargo_stub.write_text(_CARGO_STUB_TEMPLATE, encoding="utf-8")
        cargo_stub.chmod(cargo_stub.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        # Ensure no ambient CARGO_TARGET_DIR leaks in and TMPDIR is the isolated temp root.
        base_env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("CARGO_TARGET_DIR", "CARGO", "SQR29_MOCK_CARGO_MODE")
        }
        base_env["PATH"] = str(bin_dir) + os.pathsep + base_env.get("PATH", "")
        base_env["TMPDIR"] = str(tmp_path)

        script_path = Path(__file__).resolve()

        cases = [
            ("valid", 0),
            ("json_valid", 0),
            ("success", 1),
            ("feature_missing", 1),
            ("toolchain_failure", 1),
            ("wrong_message", 1),
            ("unrelated_error", 1),
        ]
        for mode, expected_rc in cases:
            proc = subprocess.run(
                [sys.executable, str(script_path), "--missing-redb"],
                env={**base_env, "SQR29_MOCK_CARGO_MODE": mode},
                capture_output=True,
                text=True,
            )
            expect(
                proc.returncode == expected_rc,
                f"end-to-end mock mode {mode!r}: expected rc {expected_rc}, got {proc.returncode} "
                f"(stderr tail: {proc.stderr[-300:]!r})",
            )

        # 3. Verify explicit CARGO_TARGET_DIR is respected and not deleted by owned cleanup.
        custom_target = tmp_path / "custom-target"
        proc = subprocess.run(
            [sys.executable, str(script_path), "--missing-redb"],
            env={
                **base_env,
                "SQR29_MOCK_CARGO_MODE": "valid",
                "CARGO_TARGET_DIR": str(custom_target),
            },
            capture_output=True,
            text=True,
        )
        expect(proc.returncode == 0, f"CARGO_TARGET_DIR env mode failed: {proc.stderr[-200:]}")
        expect(custom_target.is_dir(), "explicit CARGO_TARGET_DIR should be preserved/usable")

    if failures:
        for item in failures:
            print(f"SELF-TEST FAIL: {item}", file=sys.stderr)
        return 1
    print("PASS: check_sqr29_invalid self-test (all mock modes and evaluator cases passed)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--missing-redb", action="store_true", help="Verify redb-default without storage-redb fails cargo check")
    group.add_argument("--self-test", action="store_true", help="Run offline self-test with a mocked cargo stub")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()
    return run_missing_redb_check()


if __name__ == "__main__":
    raise SystemExit(main())
