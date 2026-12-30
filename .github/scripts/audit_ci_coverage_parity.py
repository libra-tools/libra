#!/usr/bin/env python3
"""Audit base.yml test recipes, optionally enumerating test IDs on both trees."""
from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
from textwrap import dedent

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ".github/workflows/base.yml"
sys.path.insert(0, str(ROOT / "tests"))
import release_recipe_contract as workflow  # Shared stdlib workflow parser.

SQLITE = "storage-sqlite"
REDB = "storage-redb,storage-queue"
DUAL = f"{SQLITE},{REDB}"
RETRY = "--no-fail-fast --retries 2"
SQLITE_JOBS = [*(f"test-p{i}" for i in range(1, 6)), "test"]
REDB_JOBS = [*(f"compat-redb-queue-p{i}" for i in range(1, 6)), "compat-redb-queue"]
TEST_JOBS = {*SQLITE_JOBS, *REDB_JOBS, "compat-sqlite-gates", "compat-redb-gates"}
RUNNERS = {job: "[self-hosted, Linux, X64]" for job in TEST_JOBS | {"format", "clippy"}}
RUNNERS["windows-clippy"] = "[self-hosted, Windows, X64]"
GATE_RUN = '''jq -e 'length == 17 and all(.[]; .result == "success")' <<< "$CI_JOB_RESULTS"'''
LIVE_SECRET_NAMES = (
    "LIBRA_TEST_GITHUB_TOKEN",
    "LIBRA_TEST_GITHUB_NAMESPACE",
    "LIBRA_D1_ACCOUNT_ID",
    "LIBRA_D1_API_TOKEN",
    "LIBRA_D1_DATABASE_ID",
    "LIBRA_STORAGE_ENDPOINT",
    "LIBRA_STORAGE_BUCKET",
    "LIBRA_STORAGE_ACCESS_KEY",
    "LIBRA_STORAGE_SECRET_KEY",
)


@dataclass
class Recipe:
    job: str
    argv: tuple[str, ...]
    env: dict[str, str]
    umask: bool


def isolated_home(name: str) -> dict[str, str]:
    path = "${{ runner.temp }}/" + name
    return {"HOME": path, "USERPROFILE": path, "XDG_CONFIG_HOME": f"{path}/.config"}


def required_recipes() -> dict[tuple[str, ...], Recipe]:
    # CI's default invocation has no baseline ref. Pin each recipe's step
    # environment and umask here independently of the workflow under audit.
    recipes = {}
    sqlite_home = isolated_home("libra-ci-home")
    redb_home = isolated_home("libra-redb-ci-home")
    sqlite_live = {
        **sqlite_home,
        **{name: "${{ secrets." + name + " }}" for name in LIVE_SECRET_NAMES},
    }

    def add(job: str, command: str, env: dict[str, str], *, umask: bool):
        argv = tuple(shlex.split(command))
        recipes[argv] = Recipe(job, argv, env, umask)

    def gate_env(env: dict[str, str], target: str) -> dict[str, str]:
        return {**env, "CARGO_TARGET_DIR": "${{ env.LIBRA_CI_GATE_TARGETS }}/" + target}

    for jobs, features, env in ((SQLITE_JOBS, SQLITE, sqlite_live), (REDB_JOBS, REDB, redb_home)):
        flags = f"--no-default-features --features {features}"
        for part, job in enumerate(jobs, start=1):
            add(job, f"cargo nextest run {flags} --all --partition count:{part}/6 {RETRY}", env, umask=True)
        add(jobs[-1], f"cargo test {flags} --doc", env, umask=True)

    sqlite_gates = "compat-sqlite-gates"
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE} --test compat_matrix_alignment "
        "compatibility_matrix_matches_cli_commands -- --exact", {}, umask=False)
    add(sqlite_gates, "cargo nextest run --no-tests=fail --lib -E 'test(/^storage::backend::tests::/)'",
        gate_env(sqlite_live, "default"), umask=True)
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE},otlp --test otlp_telemetry -- --test-threads=1",
        gate_env(sqlite_home, "otlp"), umask=False)
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE},keyring --test auth_keyring_backend -- --test-threads=1",
        gate_env(sqlite_home, "keyring"), umask=False)
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE},test-upgrade --test upgrade_auto_test "
        "--test upgrade_publish_contract_test -- --test-threads=1",
        gate_env({**sqlite_home, "LIBRA_TEST": "1"}, "upgrade"), umask=False)
    add(REDB_JOBS[-1], f"cargo nextest run --no-tests=fail --no-default-features --features {REDB} "
        f"--test storage_concurrency_stress_test {RETRY}", redb_home, umask=True)

    redb_gates = "compat-redb-gates"
    dual_nextest = f"cargo nextest run --no-tests=fail --no-default-features --features {DUAL}"
    for command in (
        f"{dual_nextest} -p libra --lib -E 'test(/^storage::/)' {RETRY}",
        f"{dual_nextest} -p libra-migrate --lib {RETRY}",
        f"{dual_nextest} --bin libra-migrate {RETRY}",
        f"{dual_nextest} --test storage_concurrency_stress_test "
        "-E 'test(=dual_feature_migration_and_stress_roundtrip) | "
        "test(=post_unlock_libra_migrate_binary_bidirectional_roundtrip) | "
        f"test(=syn_ast_per_callsite_storage_wiring_completeness_guard)' {RETRY}",
    ):
        add(redb_gates, command, gate_env(redb_home, "dual"), umask=True)
    add(redb_gates, f"cargo nextest run --no-tests=fail --no-default-features --features {REDB},keyring --test auth_keyring_backend",
        gate_env(redb_home, "redb-keyring"), umask=True)
    add(redb_gates, f"{dual_nextest},keyring --test auth_keyring_backend", gate_env(redb_home, "dual-keyring"), umask=True)
    return recipes


def list_recipes(jobs: dict[str, list[str]]) -> list[Recipe]:
    recipes = []
    for job, body in jobs.items():
        for step in workflow.steps(body):
            commands = [sub for sub, args in workflow.cargo_commands(step.run)
                        if sub == "test" or (sub == "nextest" and args[:1] == ["run"])]
            if not commands:
                if "LIBRA_TEST" in step.env:
                    raise ValueError(f"{job}: LIBRA_TEST=1 must be scoped to the upgrade step, found in {step.name!r}")
                continue
            if not (workflow.active(step.keys) and workflow.valid_fields(step.env)
                    and step.keys.get("shell", "bash") == "bash"
                    and "working-directory" not in step.keys):
                raise ValueError(f"{job}: inactive or unsupported test step {step.name!r}")
            umask = False
            seen = 0
            for line in workflow.join_continuations(dedent(step.run)).splitlines():
                if not line.strip() or line.lstrip().startswith("#") or line == "set -euo pipefail":
                    continue
                if line == "umask 0022":
                    umask = True
                    continue
                argv = tuple(shlex.split(line, comments=True))
                if not line.startswith(("cargo test ", "cargo nextest run ")):
                    raise ValueError(f"{job}: expected a standalone test command, found {line!r}")
                recipes.append(Recipe(job, argv, step.env, umask))
                seen += 1
            if seen != len(commands):
                raise ValueError(f"{job}: expected one Cargo test command per shell statement")
    return recipes


def needs(body: list[str]) -> list[str]:
    fields = workflow.fields(body, 4)
    value = fields.get("needs", "")
    if value.startswith("[") and value.endswith("]"):
        return [item.strip() for item in value[1:-1].split(",") if item.strip()]
    if value:
        return [value]
    for index, line in enumerate(body):
        if line.strip() == "needs:":
            result = []
            for item in body[index + 1:]:
                if not re.fullmatch(r"      - [\w-]+", item):
                    break
                result.append(item[8:])
            return result
    return []


def check_gate(jobs: dict[str, list[str]]) -> list[str]:
    errors = []
    if set(jobs) != RUNNERS.keys() | {"ci-gate"}:
        errors.append("expected exactly 17 self-hosted jobs and ci-gate")
    for job, runner in RUNNERS.items():
        body = jobs.get(job, [])
        fields = workflow.fields(body, 4)
        if (fields.get("runs-on") != runner or not workflow.active(fields) or "defaults" in fields
                or any(line.startswith("      matrix:") for line in body)):
            errors.append(f"{job}: expected an unconditional job on {runner}")
        expected_needs = ["format"] if job in TEST_JOBS else []
        if needs(body) != expected_needs:
            errors.append(f"{job}: expected needs {expected_needs}")

    gate = jobs.get("ci-gate", [])
    fields = workflow.fields(gate, 4)
    if (fields.get("runs-on") != "ubuntu-latest" or not workflow.active(fields, "always()")
            or Counter(needs(gate)) != Counter(RUNNERS.keys())):
        errors.append("ci-gate must always run on ubuntu-latest and need all 17 self-hosted jobs")
    steps = workflow.steps(gate)
    step = workflow.required_step(steps, "Require all 17 self-hosted jobs to succeed")
    if (len(steps) != 1 or not step or "defaults" in fields
            or any(line.startswith("      matrix:") for line in gate)
            or step.keys.get("shell", "bash") != "bash"
            or step.env != {"CI_JOB_RESULTS": "${{ toJSON(needs) }}"} or step.run.strip() != GATE_RUN):
        errors.append("ci-gate must fail unless all 17 job results are success")
    return errors


def check_recipes(active: list[Recipe], baseline: list[Recipe] | None) -> list[str]:
    expected = required_recipes()
    errors = []
    for argv, contract in sorted(expected.items()):
        matches = [recipe for recipe in active if recipe.argv == argv]
        command = shlex.join(argv)
        if len(matches) != 1 or matches[0].job != contract.job:
            errors.append(f"{contract.job}: expected exactly one {command}")
            continue
        recipe = matches[0]
        if recipe.env.get("LIBRA_TEST") != contract.env.get("LIBRA_TEST"):
            errors.append(f"{recipe.job}: LIBRA_TEST=1 must be scoped to the upgrade step ({command})")
        changed_env = sorted(name for name in recipe.env.keys() | contract.env.keys()
                             if name != "LIBRA_TEST" and recipe.env.get(name) != contract.env.get(name))
        if changed_env:
            errors.append(f"{recipe.job}: step environment differs for {', '.join(changed_env)} ({command})")
        if recipe.umask != contract.umask:
            expectation = "expected" if contract.umask else "unexpected"
            errors.append(f"{recipe.job}: {expectation} umask 0022 before {command}")

    actual = Counter(recipe.argv for recipe in active)
    for argv in actual.keys() - expected.keys():
        errors.append(f"unexpected test recipe: {shlex.join(argv)}")
    if baseline is not None:
        original = Counter(recipe.argv for recipe in baseline)
        for label, difference in (("removed", original - actual), ("added", actual - original)):
            errors.extend(f"{label} since baseline: {shlex.join(argv)}" for argv in difference)
        original_by_command = {recipe.argv: recipe for recipe in baseline}
        for recipe in active:
            old = original_by_command.get(recipe.argv)
            if old:
                env = {name: value for name, value in recipe.env.items() if name != "CARGO_TARGET_DIR"}
                if old.env != env or old.umask != recipe.umask:
                    errors.append(f"{recipe.job}: test environment or umask changed for {shlex.join(recipe.argv)}")
    return errors


def audit(text: str, baseline: str | None = None) -> list[str]:
    errors = []
    forbidden = (
        (r"^\s*['\"]?paths-ignore['\"]?\s*:", "path exclusions"),
        (r"\bid-token['\"]?\s*:\s*['\"]?write\b", "OIDC token write permission"),
        (r"\bsubmodules['\"]?\s*:\s*['\"]?recursive\b", "recursive submodule checkout"),
    )
    yaml_lines = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
    for pattern, description in forbidden:
        if re.search(pattern, yaml_lines, re.M):
            errors.append(f"base.yml must run without {description}")
    if not re.search(r"^defaults:\n  run:\n(?:    #[^\n]*\n)*    shell: bash$", text, re.M):
        errors.append("base.yml must use bash as the workflow default shell")
    if re.search(r"^ {2,6}['\"]?LIBRA_TEST['\"]?\s*:", text, re.M):
        errors.append("LIBRA_TEST=1 must be scoped to the upgrade step")
    jobs = workflow.jobs(text)
    try:
        recipes = list_recipes(jobs)
        original = list_recipes(workflow.jobs(baseline)) if baseline is not None else None
    except ValueError as error:
        return [*errors, str(error)]
    return errors + check_gate(jobs) + check_recipes(recipes, original)


def run_list(argv: list[str], tree: Path, env: dict[str, str]) -> str:
    return subprocess.check_output(argv, cwd=tree, env=env, text=True)


def test_ids(recipe: Recipe, tree: Path, target: Path) -> set[tuple[str, str]]:
    argv = recipe.argv
    env = dict(os.environ, PAGER="cat", CARGO_TARGET_DIR=str(target), RUSTUP_TOOLCHAIN="stable",
               CARGO_PROFILE_TEST_DEBUG="0", CARGO_INCREMENTAL="0")
    env.pop("LIBRA_TEST", None)
    if "LIBRA_TEST" in recipe.env:
        env["LIBRA_TEST"] = recipe.env["LIBRA_TEST"]

    if argv[1] == "nextest":
        args = list(argv[3:])
        # These options affect execution only. Keep the Cargo scope, nextest
        # filterset and partition exactly as specified in the workflow.
        if "--retries" in args:
            index = args.index("--retries")
            del args[index:index + 2]
        args = [arg for arg in args if arg not in ("--no-fail-fast", "--no-tests=fail")]
        listing = json.loads(run_list(["cargo", "nextest", "list", "--no-pager", "--message-format", "json", *args], tree, env))
        ids = {(binary, name) for binary, suite in listing["rust-suites"].items()
               for name, case in suite.get("testcases", {}).items() if case["filter-match"]["status"] == "matches"}
    else:
        args = list(argv)
        targets = workflow.option_values(args, "--test")
        # List each integration harness separately so identical function names
        # in two targets cannot hide a missing ID. The Cargo features stay put.
        for _ in targets:
            index = args.index("--test")
            del args[index:index + 2]
        ids = set()
        for binary in targets or ["doctest"]:
            command = args.copy()
            if targets:
                command[2:2] = ["--test", binary]
            if "--" not in command:
                command.append("--")
            output = run_list([*command, "--list"], tree, env)
            ignored = run_list([*command, "--list", "--ignored"], tree, env)
            pattern = r"^(.+): test$"
            names = set(re.findall(pattern, output, re.M)) - set(re.findall(pattern, ignored, re.M))
            if targets and not names:
                raise ValueError(f"{tree.name}: empty test selection for {binary}: {shlex.join(argv)}")
            ids.update((binary, name) for name in names)
    if not ids and "--doc" not in argv:
        raise ValueError(f"{tree.name}: empty test selection: {shlex.join(argv)}")
    return ids


def verify_test_ids(ref: str, active: list[Recipe], baseline: list[Recipe]) -> None:
    by_command = {recipe.argv: recipe for recipe in baseline}
    unions = {features: (set(), set()) for features in (SQLITE, REDB)}
    # Keep build artifacts on the workspace filesystem (runner /tmp may be a tmpfs).
    with tempfile.TemporaryDirectory(prefix="target-ci-parity-", dir=ROOT) as temp:
        scratch = Path(temp)
        baseline_tree = scratch / "baseline"
        baseline_tree.mkdir()
        archive = scratch / "baseline.tar"
        subprocess.run(["git", "archive", "--output", str(archive), ref], cwd=ROOT, check=True)
        subprocess.run(["tar", "-xf", str(archive), "-C", str(baseline_tree)], cwd=ROOT, check=True)
        archive.unlink()
        for recipe in active:
            print(f"Comparing test IDs for {shlex.join(recipe.argv)}", flush=True)
            original = test_ids(by_command[recipe.argv], baseline_tree, scratch / "baseline-target")
            current = test_ids(recipe, ROOT, scratch / "current-target")
            if original != current:
                raise ValueError(f"{recipe.job}: IDs differ for {shlex.join(recipe.argv)}\n"
                                 f"  missing: {sorted(original - current)}\n  added: {sorted(current - original)}")
            if "--partition" in recipe.argv:
                features, = workflow.option_values(recipe.argv, "--features")
                before, after = unions[features]
                before.update(original)
                after.update(current)
            print(f"  {len(current)} matching IDs", flush=True)
    for features, (before, after) in unions.items():
        if not before or before != after:
            raise ValueError(f"partition union differs or is empty for {features}")
        print(f"  {len(after)} matching IDs across all six {features} partitions")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-ref", help="also compare test recipes with this local Git ref")
    parser.add_argument("--verify-test-ids", action="store_true", help="build and list tests on both trees (baseline defaults to upstream/main)")
    args = parser.parse_args()
    ref = args.baseline_ref or ("upstream/main" if args.verify_test_ids else None)
    try:
        text = (ROOT / WORKFLOW).read_text(encoding="utf-8")
        baseline = None
        if ref:
            ref = subprocess.check_output(["git", "rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}"],
                                          cwd=ROOT, text=True).strip()
            baseline = subprocess.check_output(["git", "show", f"{ref}:{WORKFLOW}"], cwd=ROOT, text=True)
        errors = audit(text, baseline)
        if errors:
            print("\n".join(errors), file=sys.stderr)
            return 1
        print(f"CI coverage parity: {len(required_recipes())} test recipes and strict 17-job gate verified", flush=True)
        if args.verify_test_ids:
            verify_test_ids(ref, list_recipes(workflow.jobs(text)), list_recipes(workflow.jobs(baseline)))
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"CI coverage parity failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
