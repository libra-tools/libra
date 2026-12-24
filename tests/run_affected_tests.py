#!/usr/bin/env python3
"""Run affected local tests via cargo nextest based on current VCS diff and tests/INDEX.md."""

import argparse
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys


INDEX_ROW_RE = re.compile(r"^\|\s*`([^`]+)`\s*\|\s*([^|]+?)\s*\|\s*[^|]*\|\s*(.*?)\s*\|$")
BACKTICK_RE = re.compile(r"`([^`]+)`")
BRACE_RE = re.compile(r"([^{]*)\{([^{}]+)\}(.*)")
SUITE_MODULE_RE = re.compile(r'^\s*#\[path\s*=\s*"([^"]+)"\]\s*\n\s*(?:pub\s+)?mod\s+\w+\s*;', re.MULTILINE)
CONSOLIDATED_SUITES = {"agent_ai_suite", "compat_suite", "misc_core_suite", "storage_core_suite"}

HIGH_RISK_SHARED_FILES = {
    "src/cli.rs",
    "crates/libra-core/src/utils/util.rs",
    "crates/libra-core/src/internal/db.rs",
    "crates/libra-core/src/internal/db/schema.rs",
    "crates/libra-core/src/internal/db/migration.rs",
}


def detect_vcs(repo_root: Path, requested: str = "auto") -> str:
    if requested in ("libra", "git"):
        return requested
    if (repo_root / ".libra").exists():
        return "libra"
    if (repo_root / ".git").exists():
        return "git"
    raise RuntimeError(f"cannot detect VCS (.libra or .git) under {repo_root}")


def vcs_cmd_prefix(vcs: str) -> list[str]:
    if vcs == "libra":
        return ["libra", "--offline", "--no-pager"]
    return ["git", "--no-pager"]


def resolve_base_ref(repo_root: Path, vcs: str, requested_base: str | None) -> str | None:
    candidates = [requested_base] if requested_base else ["upstream/main", "origin/main", "main"]
    prefix = vcs_cmd_prefix(vcs)
    for ref in candidates:
        if not ref:
            continue
        res = subprocess.run(
            prefix + ["rev-parse", "--verify", ref],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0:
            return ref
    return None


def collect_changed_files(repo_root: Path, vcs: str, base_ref: str | None) -> list[str]:
    prefix = vcs_cmd_prefix(vcs)
    files: set[str] = set()

    def run_lines(args: list[str]) -> list[str]:
        res = subprocess.run(
            prefix + args,
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            return []
        return [line.strip() for line in res.stdout.splitlines() if line.strip()]

    if base_ref:
        # Try three-dot merge-base diff first; fall back to two-dot if unsupported.
        diff_lines = run_lines(["diff", "--name-only", f"{base_ref}...HEAD"])
        if not diff_lines:
            diff_lines = run_lines(["diff", "--name-only", base_ref, "HEAD"])
        files.update(diff_lines)

    files.update(run_lines(["diff", "--name-only"]))
    files.update(run_lines(["diff", "--cached", "--name-only"]))

    status_res = subprocess.run(
        prefix + ["status", "-s"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if status_res.returncode == 0:
        for line in status_res.stdout.splitlines():
            if len(line) >= 4:
                path_part = line[3:].strip()
                if " -> " in path_part:
                    path_part = path_part.split(" -> ", 1)[1].strip()
                if path_part:
                    files.add(path_part)

    return sorted(p.removeprefix("./") for p in files)


def expand_braces(pattern: str) -> list[str]:
    match = BRACE_RE.match(pattern)
    if not match:
        return [pattern]
    head, body, tail = match.groups()
    out: list[str] = []
    for part in body.split(","):
        for expanded in expand_braces(f"{head}{part.strip()}{tail}"):
            out.append(expanded)
    return out


def parse_index_mappings(index_path: Path) -> list[tuple[str, str, list[str]]]:
    if not index_path.exists():
        return []
    mappings: list[tuple[str, str, list[str]]] = []
    for line in index_path.read_text(encoding="utf-8").splitlines():
        match = INDEX_ROW_RE.match(line.strip())
        if not match:
            continue
        target, wave, src_col = match.group(1), match.group(2).strip(), match.group(3)
        if target == "target" or wave not in ("1", "1F"):
            continue
        patterns: list[str] = []
        for raw in BACKTICK_RE.findall(src_col):
            patterns.extend(expand_braces(raw.strip()))
        if patterns:
            mappings.append((target, wave, patterns))
    return mappings


def path_matches_pattern(changed_file: str, pattern: str) -> bool:
    norm_file = changed_file.strip("/")
    norm_pat = pattern.strip("/")
    if not norm_pat:
        return False
    if pattern.endswith("/"):
        return norm_file == norm_pat or norm_file.startswith(norm_pat + "/")
    if norm_file == norm_pat:
        return True
    # Also match `src/internal/...` index entries against `crates/libra-core/src/internal/...`.
    if norm_pat.startswith("src/") and norm_file == f"crates/libra-core/{norm_pat}":
        return True
    return False


def has_cargo_nextest(repo_root: Path) -> bool:
    res = subprocess.run(
        ["cargo", "nextest", "--version"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    return res.returncode == 0


def cargo_test_sources(repo_root: Path) -> tuple[dict[str, set[str]], dict[str, list[str]]]:
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline", "--locked"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode:
        raise RuntimeError(f"cannot read Cargo test registrations: {result.stderr.strip()}")
    root = repo_root.resolve()
    package = next(
        (p for p in json.loads(result.stdout)["packages"] if Path(p["manifest_path"]) == root / "Cargo.toml"),
        None,
    )
    if package is None:
        raise RuntimeError(f"cannot find root Cargo package under {root}")
    sources: dict[str, set[str]] = {}
    required_features: dict[str, list[str]] = {}
    for target in package["targets"]:
        if "test" not in target["kind"] or target["name"] == "command_test":
            continue
        name = target["name"]
        required_features[name] = target.get("required-features", [])
        entry = Path(target["src_path"])
        files = [entry]
        if name in CONSOLIDATED_SUITES:
            files.extend(entry.parent / path for path in SUITE_MODULE_RE.findall(entry.read_text(encoding="utf-8")))
        for path in files:
            sources.setdefault(path.relative_to(root).as_posix(), set()).add(name)
    return sources, required_features


def build_test_commands(
    repo_root: Path,
    changed_files: list[str],
    *,
    use_nextest: bool,
    skip_lint: bool,
) -> tuple[list[tuple[str, list[str]]], list[str]]:
    runner = ["cargo", "nextest", "run", "--locked"] if use_nextest else ["cargo", "test", "--locked"]
    gate_prefix = [sys.executable, "-B", "tests/check_repository_schema.py", "--"]
    commands: list[tuple[str, list[str]]] = []
    warnings: list[str] = []

    if not use_nextest:
        warnings.append("cargo-nextest not detected via `cargo nextest --version`; falling back to `cargo test`.")

    touched_high_risk = [f for f in changed_files if f in HIGH_RISK_SHARED_FILES]
    if touched_high_risk:
        warnings.append(
            "High-risk shared files modified ("
            + ", ".join(touched_high_risk)
            + "); consider running full `cargo nextest run --workspace` before final merge."
        )

    if not skip_lint:
        commands.append(("rustfmt", ["cargo", "+nightly", "fmt", "--all", "--check"]))
        commands.append(
            (
                "clippy",
                gate_prefix
                + [
                    "cargo",
                    "clippy",
                    "--locked",
                    "--workspace",
                    "--features",
                    "storage-redb,storage-queue",
                    "--tests",
                    "--",
                    "-D",
                    "warnings",
                ],
            )
        )

    # Always run cross-repo static guards in root crate `--lib` and serial registry compat guard.
    commands.append(
        (
            "static-guard:maintenance",
            gate_prefix
            + runner
            + [
                "-p",
                "libra",
                "--lib",
                "command::maintenance::tests::every_storage_rooted_file_is_a_classified_gc_source",
            ],
        )
    )
    commands.append(
        (
            "static-guard:serial-registry",
            gate_prefix + runner + ["--test", "compat_suite", "compat_serial_registry::"],
        )
    )

    # Python gate self-tests if relevant.
    if any(f in ("tests/check_repository_schema.py", "tests/test_check_repository_schema.py") for f in changed_files):
        commands.append(
            (
                "python:check_repository_schema",
                [sys.executable, "-B", "-m", "unittest", "tests/test_check_repository_schema.py"],
            )
        )
    if any(f in ("tests/run_affected_tests.py", "tests/test_run_affected_tests.py") for f in changed_files):
        commands.append(
            (
                "python:run_affected_tests",
                [sys.executable, "-B", "-m", "unittest", "tests/test_run_affected_tests.py"],
            )
        )

    # Map command_test sub-suites from src/command/<name> and src/cli.rs.
    command_filters: set[str] = set()
    for path in changed_files:
        if path.startswith("src/command/"):
            rest = path[len("src/command/") :]
            stem = rest.split("/", 1)[0]
            if stem.endswith(".rs"):
                stem = stem[:-3]
            if (repo_root / "tests" / "command" / f"{stem}_test.rs").exists():
                command_filters.add(f"command::{stem}_test")
        elif path.startswith("tests/command/") and path.endswith("_test.rs"):
            stem = Path(path).stem
            command_filters.add(f"command::{stem}")
        elif path == "src/cli.rs":
            command_filters.add("command::init_test")
            command_filters.add("command::upload_pack_test")

    for flt in sorted(command_filters):
        commands.append(
            (
                f"command_test:{flt}",
                gate_prefix + runner + ["--test", "command_test", flt],
            )
        )

    # Map Cargo test sources and Wave 1 production paths without enabling live features.
    test_sources, required_features = cargo_test_sources(repo_root)
    index_targets: set[str] = set()
    for target, wave, patterns in parse_index_mappings(repo_root / "tests" / "INDEX.md"):
        if wave != "1" or target not in required_features or required_features[target]:
            continue
        if any(path_matches_pattern(f, pat) for f in changed_files for pat in patterns):
            index_targets.add(target)

    if "tests/INDEX.md" in changed_files and "compat_matrix_alignment" in required_features:
        index_targets.add("compat_matrix_alignment")
    gated_targets = set()
    for path in changed_files:
        for target in test_sources.get(path, ()):
            if required_features[target]:
                gated_targets.add(target)
            else:
                index_targets.add(target)
    for target in sorted(gated_targets):
        features = ",".join(required_features[target])
        warnings.append(f"Feature-gated test {target} requires an explicit run with --features {features}.")

    for target in sorted(index_targets):
        commands.append(
            (
                f"integration:{target}",
                gate_prefix + runner + ["--test", target],
            )
        )

    # Crate unit test suites.
    if any(f.startswith("crates/libra-core/src/storage/") for f in changed_files):
        commands.append(
            (
                "libra-core:storage-error",
                gate_prefix
                + runner
                + [
                    "-p",
                    "libra-core",
                    "--no-default-features",
                    "--features",
                    "storage-sqlite,storage-redb,storage-queue",
                    "--lib",
                    "storage::error::tests",
                ],
            )
        )
    if any(f.startswith("crates/libra-gui/") for f in changed_files):
        commands.append(
            (
                "libra-gui:lib",
                gate_prefix + runner + ["-p", "libra-gui", "--lib"],
            )
        )

    return commands, warnings


def build_env() -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("CARGO_BUILD_JOBS", "4")
    env.setdefault("CARGO_PROFILE_TEST_DEBUG", "0")
    if "BINDGEN_EXTRA_CLANG_ARGS" not in env:
        cc = subprocess.run(
            ["cc", "-print-file-name=include"],
            capture_output=True,
            text=True,
            check=False,
        )
        include_dir = cc.stdout.strip()
        if cc.returncode == 0 and include_dir and include_dir != "include":
            env["BINDGEN_EXTRA_CLANG_ARGS"] = f"-isystem {include_dir}"
    return env


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--vcs", choices=("auto", "libra", "git"), default="auto")
    parser.add_argument("--base", default=None, help="Base ref for diff (default: upstream/main, origin/main, or main)")
    parser.add_argument("--files", nargs="*", default=None, help="Explicit changed file list (skips VCS diff)")
    parser.add_argument("--skip-lint", action="store_true", help="Skip rustfmt and clippy steps")
    parser.add_argument("--dry-run", action="store_true", help="Print planned commands without executing them")
    args = parser.parse_args()

    repo_root = args.repo.resolve(strict=True)
    if args.files is not None:
        vcs = "explicit"
        base_ref = None
        changed_files = sorted(p.lstrip("./") for p in args.files)
    else:
        vcs = detect_vcs(repo_root, args.vcs)
        base_ref = resolve_base_ref(repo_root, vcs, args.base)
        changed_files = collect_changed_files(repo_root, vcs, base_ref)

    use_nextest = has_cargo_nextest(repo_root)
    try:
        commands, warnings = build_test_commands(
            repo_root,
            changed_files,
            use_nextest=use_nextest,
            skip_lint=args.skip_lint,
        )
    except RuntimeError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1

    print(f"VCS: {vcs} (base: {base_ref or 'working-tree'})")
    print(f"Changed files ({len(changed_files)}): {', '.join(changed_files) if changed_files else '(none)'}")
    for warn in warnings:
        print(f"WARNING: {warn}", file=sys.stderr)

    for label, cmd in commands:
        print(f"==> [{label}] {shlex.join(cmd)}")
        if args.dry_run:
            continue
        res = subprocess.run(cmd, cwd=repo_root, env=build_env(), check=False)
        if res.returncode != 0:
            print(f"FAILED [{label}] with exit code {res.returncode}", file=sys.stderr)
            return res.returncode

    print(f"All {len(commands)} planned checks passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
