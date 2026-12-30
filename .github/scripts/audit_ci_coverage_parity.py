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
import signal
import subprocess
import sys
import tempfile
from textwrap import dedent

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ".github/workflows/base.yml"
DEFAULT_BASELINE = "4b1e17c8af820abae5a43136361ea33cfdf11fd1"
sys.path.insert(0, str(ROOT / "tests"))
import release_recipe_contract as workflow  # Shared stdlib workflow parser.

SQLITE = "storage-sqlite"
REDB = "storage-redb,storage-queue"
DUAL = f"{SQLITE},{REDB}"
RETRY = "--no-fail-fast --retries 2"
MATRICES = {"compat-offline-core": SQLITE, "compat-redb-queue": REDB}
SHARDS = tuple(range(1, 13))
SHARD_EXPRESSION = "${{ matrix.shard }}"
FIRST_SHARD = "matrix.shard == 1"
SMOKE_JOB = "compat-redb-smoke"
TEST_JOBS = {*MATRICES, "compat-sqlite-gates", "compat-redb-gates", SMOKE_JOB}
RUNNERS = {job: "[self-hosted, Linux, X64]" for job in TEST_JOBS | {"format", "clippy"}}
RUNNERS["windows-clippy"] = "[self-hosted, Windows, X64]"
MODES = {SMOKE_JOB: "pr-fast", "compat-redb-queue": "full", "compat-redb-gates": "full"}
LANES = {
    "clippy": "clippy", "windows-clippy": "wc", "compat-offline-core": "sqlite", "compat-sqlite-gates": "sg",
    SMOKE_JOB: "redb", "compat-redb-queue": "redb", "compat-redb-gates": "rg",
}
SAMPLER_SHELL = 'bash .github/scripts/setup-cargo-target-dir.sh sample "{0}"'
TRIGGERS = """  pull_request:
    types: [opened, synchronize, reopened, labeled, unlabeled]
  push:
    branches: [main, 'release/**']
  schedule:
    - cron: '0 19 * * *'
  workflow_dispatch:
    inputs:
      matrix_mode:
        type: choice
        options: [full, pr-fast]
        default: full""".splitlines()
CONCURRENCY = """  group: >-
    ${{ (github.event_name == 'pull_request' && format('ci-pr-{0}', github.event.pull_request.number))
      || (github.event_name == 'push' && format('ci-push-{0}', github.ref))
      || (github.event_name == 'schedule' && format('ci-nightly-{0}', github.ref))
      || format('ci-dispatch-{0}-{1}', inputs.matrix_mode || 'full', github.ref) }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}""".splitlines()
REDUNDANCY_RUN = r'''if [ ! -d third-party/rust/crates ]; then
  echo "✅ No third-party/rust/crates directory to check"
  exit 0
fi
x=$(find third-party/rust/crates -mindepth 2 -maxdepth 2 -type d -exec bash -c '
  n=$(find "$1" -maxdepth 1 -type f | wc -l)
  [ "$n" -gt 1 ]
' _ {} \; -print -quit | wc -l)
if [ "$x" -gt 0 ]; then
  echo "❌ Redundant directories found"
  exit 1
else
  echo "✅ All good"
  exit 0
fi'''
PR_CHECKOUT_WITH = {"fetch-depth": "${{ github.event_name == 'pull_request' && '0' || '1' }}"}
PR_FETCH_CONDITION = "github.event_name == 'pull_request'"
PR_FETCH_ENV = {
    "PR_BASE_SHA": "${{ github.event.pull_request.base.sha }}",
    "PR_HEAD_SHA": "${{ github.event.pull_request.head.sha }}",
}
PR_FETCH_RUN = r'''if [[ $PR_BASE_SHA =~ ^[0-9a-f]{40}$ && $PR_HEAD_SHA =~ ^[0-9a-f]{40}$ ]] &&
   ! git merge-base "$PR_BASE_SHA" "$PR_HEAD_SHA" >/dev/null; then
  git fetch --no-tags origin "$PR_BASE_SHA" "$PR_HEAD_SHA" ||
    echo '::warning::PR history unavailable; the matrix planner will select full'
fi'''
CLIPPY_QUALITY = {
    "Run cargo clippy": "cargo clippy --all-targets --all-features -- -D warnings",
    "Check Rustdoc intra-doc links": 'RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features',
}
QUALITY_STEPS = {
    "format": {
        "Plan test matrix": "python3 .github/scripts/plan_ci_matrix.py",
        "Run rustfmt": "rustup run nightly cargo fmt --all --check",
        "Run redundancy check": REDUNDANCY_RUN,
        "Test CI helpers": "PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s .github/scripts -p 'test_*.py'",
        "Audit CI coverage parity": "PYTHONDONTWRITEBYTECODE=1 python3 .github/scripts/audit_ci_coverage_parity.py",
        "Check backend test accountability": "PYTHONDONTWRITEBYTECODE=1 python3 tests/check_backend_test_accountability.py --strict --summary",
    },
    "clippy": {
        **CLIPPY_QUALITY,
        "Check the SQLite and Redb build configurations": "cargo check --lib --bins\n"
        f"cargo check --no-default-features --features {REDB} --lib --bins",
    },
    "windows-clippy": CLIPPY_QUALITY,
}
GATE_NAME = "${{ needs.format.outputs.gate_name || 'ci-gate' }}"
GATE_STEP = "Require the planned CI jobs to succeed"
GATE_ENV = {
    "FORMAT_RESULT": "${{ needs.format.result }}",
    "MATRIX_MODE": "${{ needs.format.outputs.matrix_mode }}",
    "GATE_NAME": "${{ needs.format.outputs.gate_name }}",
    "DISPATCH_MODE": "${{ inputs.matrix_mode || 'full' }}",
    "CI_JOB_RESULTS": "${{ toJSON(needs) }}",
}
FORMAT_OUTPUTS = ["    outputs:"] + [f"      {key}: ${{{{ steps.plan.outputs.{key} }}}}"
                                     for key in ("matrix_mode", "matrix_reason", "gate_name")]
GATE_RUN = r'''fail() { echo "::error::$*"; exit 1; }
[[ $FORMAT_RESULT == success ]] || fail 'Matrix planner job failed'
[[ $MATRIX_MODE == full || $MATRIX_MODE == pr-fast ]] || fail 'Invalid matrix mode'
expected_diag=false
if [[ $GITHUB_EVENT_NAME == workflow_dispatch && $DISPATCH_MODE == pr-fast &&
      $GITHUB_REF == refs/heads/ci/backend-agnostic-optimization ]]; then
  expected_diag=true
fi
if [[ $expected_diag == true ]]; then
  [[ $GATE_NAME == ci-diag-gate && $MATRIX_MODE == pr-fast ]] || fail 'Invalid diagnostic gate or mode'
else
  [[ $GATE_NAME == ci-gate ]] || fail 'Invalid merge gate name'
fi
if [[ $GITHUB_REF == refs/heads/main || $GITHUB_REF == refs/heads/release/* ]]; then
  [[ $MATRIX_MODE == full ]] || fail 'Protected refs require the full matrix'
fi
case $GITHUB_EVENT_NAME in
  push|schedule) [[ $MATRIX_MODE == full ]] || fail 'Event requires the full matrix' ;;
  workflow_dispatch) [[ $expected_diag == true || $MATRIX_MODE == full ]] || fail 'Dispatch requires the full matrix' ;;
  pull_request) ;;
  *) fail 'Unsupported event' ;;
esac
jq -e --arg mode "$MATRIX_MODE" '
  . as $jobs | length == 8 and
  all(["format", "clippy", "windows-clippy", "compat-offline-core", "compat-sqlite-gates"][];
      $jobs[.].result == "success") and
  (if $mode == "full" then
    .["compat-redb-queue"].result == "success" and
    .["compat-redb-gates"].result == "success" and
    .["compat-redb-smoke"].result == "skipped"
  else
    .["compat-redb-queue"].result == "skipped" and
    .["compat-redb-gates"].result == "skipped" and
    .["compat-redb-smoke"].result == "success"
  end)' <<< "$CI_JOB_RESULTS"'''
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
    shard: int | None = None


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

    def add(job: str, command: str, env: dict[str, str], *, umask: bool, shard=None):
        argv = tuple(shlex.split(command))
        recipes[argv] = Recipe(job, argv, env, umask, shard)

    def gate_env(env: dict[str, str], target: str) -> dict[str, str]:
        return {**env, "CARGO_TARGET_DIR": "${{ env.CARGO_TARGET_DIR }}/" + target}

    for job, features in MATRICES.items():
        env = sqlite_live if features == SQLITE else redb_home
        flags = f"--no-default-features --features {features}"
        for shard in SHARDS:
            add(job, f"cargo nextest run {flags} --all --partition count:{shard}/12 {RETRY}", env, umask=True, shard=shard)
        add(job, f"cargo test {flags} --doc", env, umask=True, shard=1)

    sqlite_gates = "compat-sqlite-gates"
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE} --test compat_matrix_alignment "
        "compatibility_matrix_matches_cli_commands -- --exact", gate_env({}, "base"), umask=False)
    add(sqlite_gates, "cargo nextest run --no-tests=fail --lib -E 'test(/^storage::backend::tests::/)'",
        gate_env(sqlite_live, "base"), umask=True)
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE},otlp --test otlp_telemetry -- --test-threads=1",
        gate_env(sqlite_home, "otlp"), umask=False)
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE},keyring --test auth_keyring_backend -- --test-threads=1",
        gate_env(sqlite_home, "keyring"), umask=False)
    add(sqlite_gates, f"cargo test --no-default-features --features {SQLITE},test-upgrade --test upgrade_auto_test "
        "--test upgrade_publish_contract_test -- --test-threads=1",
        gate_env({**sqlite_home, "LIBRA_TEST": "1"}, "upgrade"), umask=False)
    add("compat-redb-queue", f"cargo nextest run --no-tests=fail --no-default-features --features {REDB} "
        f"--test storage_concurrency_stress_test {RETRY}", redb_home, umask=True, shard=1)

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

    redb_flags = f"--no-default-features --features {REDB}"
    smoke_run = f"cargo nextest run --no-tests=fail {redb_flags}"
    add(SMOKE_JOB, f"cargo check {redb_flags} --lib --bins", redb_home, umask=True)
    add(SMOKE_JOB, f"{smoke_run} -p libra-core --lib -E 'test(/^storage::/)' {RETRY}", redb_home, umask=True)
    add(SMOKE_JOB, f"{smoke_run} --test storage_core_suite {RETRY}", redb_home, umask=True)
    return recipes


def matrix_shards(job: str, body: list[str]) -> tuple[int, ...]:
    strategy = [line for line in body if line == "    strategy:" or re.match(r"^      (fail-fast|matrix):", line)
                or line.startswith("        shard:")]
    if job not in MATRICES:
        if any("matrix:" in line for line in strategy):
            raise ValueError(f"{job}: unexpected matrix")
        return ()
    expected = ["    strategy:", "      fail-fast: false", "      matrix:",
                "        shard: [" + ", ".join(map(str, SHARDS)) + "]"]
    try:
        start = body.index("    strategy:")
    except ValueError:
        start = len(body)
    end = next((i for i in range(start + 1, len(body)) if re.match(r"^    \S", body[i])), len(body))
    # Check the entire strategy block to reject include/exclude or extra axes.
    if strategy != expected or body[start:end] != expected:
        raise ValueError(f"{job}: expected all 12 matrix legs and fail-fast: false")
    return SHARDS


def list_recipes(jobs: dict[str, list[str]]) -> list[Recipe]:
    recipes = []
    for job, body in jobs.items():
        shards = matrix_shards(job, body) if job in MATRICES and "    strategy:" in body else ()
        for step in workflow.steps(body):
            commands = [sub for sub, args in workflow.cargo_commands(step.run.replace(SHARD_EXPRESSION, "1"))
                        if sub == "test" or (sub == "nextest" and args[:1] == ["run"])
                        or (job == SMOKE_JOB and sub == "check")]
            if not commands:
                if "LIBRA_TEST" in step.env:
                    raise ValueError(f"{job}: LIBRA_TEST=1 must be scoped to the upgrade step, found in {step.name!r}")
                continue
            pinned = bool(shards and step.keys.get("if") == FIRST_SHARD)
            if not (workflow.active(step.keys, FIRST_SHARD if pinned else "") and workflow.valid_fields(step.env)
                    and step.keys.get("shell", "bash") in ("bash", SAMPLER_SHELL)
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
                prefixes = ("cargo test ", "cargo nextest run ") + (("cargo check ",) if job == SMOKE_JOB else ())
                if not line.startswith(prefixes):
                    raise ValueError(f"{job}: expected a standalone test command, found {line!r}")
                for shard in ((1,) if pinned else shards or (None,)):
                    command = line.replace(SHARD_EXPRESSION, str(shard)) if shard is not None else line
                    argv = tuple(shlex.split(command, comments=True))
                    recipes.append(Recipe(job, argv, step.env, umask, shard))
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
        errors.append("expected exactly eight self-hosted job definitions and ci-gate")
    for job, runner in RUNNERS.items():
        body = jobs.get(job, [])
        fields = workflow.fields([line for line in body if line not in FORMAT_OUTPUTS] if job == "format" else body, 4)
        mode = MODES.get(job)
        condition = f"needs.format.outputs.matrix_mode == '{mode}'" if mode else ""
        if fields.get("runs-on") != runner or not workflow.active(fields, condition) or "defaults" in fields:
            errors.append(f"{job}: expected {condition or 'an unconditional job'} on {runner}")
        expected_needs = ["format"] if job in TEST_JOBS else []
        if needs(body) != expected_needs:
            errors.append(f"{job}: expected needs {expected_needs}")
        try:
            matrix_shards(job, body)
        except ValueError as error:
            errors.append(str(error))
        steps = workflow.steps(body)
        if job == "format":
            checkout = [(i, step) for i, step in enumerate(steps) if step.name == "Checkout repository"]
            if (len(checkout) != 1 or not workflow.active(checkout[0][1].keys)
                    or checkout[0][1].keys.get("uses") != "actions/checkout@v5"
                    or checkout[0][1].inputs != PR_CHECKOUT_WITH):
                errors.append("format: Checkout repository must fetch full PR history via actions/checkout@v5")
            fetch_pr = [(i, step) for i, step in enumerate(steps)
                        if step.name == "Ensure exact pull request commits are available"]
            if (len(fetch_pr) != 1 or not workflow.active(fetch_pr[0][1].keys, PR_FETCH_CONDITION)
                    or fetch_pr[0][1].keys.get("shell", "bash") != "bash"
                    or fetch_pr[0][1].env != PR_FETCH_ENV or dedent(fetch_pr[0][1].run).strip() != PR_FETCH_RUN):
                errors.append("format: Ensure exact pull request commits are available must guard PR merge-base history")
            planner = workflow.required_step(steps, "Plan test matrix")
            planner_indices = [i for i, step in enumerate(steps) if step.name == "Plan test matrix"]
            if (not all(line in body for line in FORMAT_OUTPUTS) or not planner or planner.keys.get("id") != "plan"
                    or planner.env != {"DISPATCH_MODE": GATE_ENV["DISPATCH_MODE"]}):
                errors.append("format must publish the matrix planner outputs")
            if (len(checkout) == 1 and len(fetch_pr) == 1 and len(planner_indices) == 1
                    and not (checkout[0][0] < fetch_pr[0][0] < planner_indices[0])):
                errors.append("format: Checkout repository must precede PR commit fetch and Plan test matrix")
        for name, command in QUALITY_STEPS.get(job, {}).items():
            step = workflow.required_step(steps, name)
            if not step or step.keys.get("shell", "bash") != "bash" or dedent(step.run).strip() != command:
                errors.append(f"{job}: {name} must run the required Bash command unconditionally")
        if job in LANES:
            cache = [step for step in steps if "setup-cargo-target-dir.sh" in step.run]
            lane = LANES[job]
            expected_cache = [(None, f"bash .github/scripts/setup-cargo-target-dir.sh prepare {lane}"),
                              ("always()", f"bash .github/scripts/setup-cargo-target-dir.sh post {lane}")]
            if [(step.keys.get("if"), step.run) for step in cache] != expected_cache or any(
                    not workflow.active(step.keys, expected[0] or "") for step, expected in zip(cache, expected_cache)):
                errors.append(f"{job}: expected prepare and always-running post for persistent lane {lane}")
        if job in ("compat-sqlite-gates", "compat-redb-gates"):
            for step in steps:
                if step.run.lstrip().startswith("cargo test ") or any(
                        sub == "nextest" and args[:1] == ["run"] or sub == "test"
                        for sub, args in workflow.cargo_commands(step.run)):
                    if step.keys.get("shell") != SAMPLER_SHELL:
                        errors.append(f"{job}: {step.name} must sample free disk space")

    gate = jobs.get("ci-gate", [])
    fields = workflow.fields(gate, 4)
    if (fields.get("name") != GATE_NAME or fields.get("runs-on") != "ubuntu-latest"
            or not workflow.active(fields, "always()")
            or Counter(needs(gate)) != Counter(RUNNERS.keys())):
        errors.append("ci-gate must always run on ubuntu-latest with the planner name and all eight job dependencies")
    steps = workflow.steps(gate)
    step = workflow.required_step(steps, GATE_STEP)
    if (len(steps) != 1 or not step or "defaults" in fields
            or any(line.startswith("      matrix:") for line in gate)
            or step.keys.get("shell", "bash") != "bash"
            or step.env != GATE_ENV or dedent(step.run).strip() != GATE_RUN):
        errors.append("ci-gate must enforce the case-sensitive event, ref, planner output and job-result contract")
    return errors


def partition_selection(argv: tuple[str, ...]) -> tuple[str, ...]:
    index = argv.index("--partition")
    return argv[:index] + argv[index + 2:]


def baseline_signatures(recipes: list[Recipe], include_smoke: bool) -> Counter:
    signatures = Counter()
    for recipe in recipes:
        if recipe.job == SMOKE_JOB and not include_smoke:
            continue
        env = tuple(sorted((name, value) for name, value in recipe.env.items() if name != "CARGO_TARGET_DIR"))
        if "--partition" in recipe.argv:
            signatures[(partition_selection(recipe.argv), env, recipe.umask)] = 1
        else:
            signatures[(recipe.argv, env, recipe.umask)] += 1
    return signatures


def check_recipes(active: list[Recipe], baseline: list[Recipe] | None) -> list[str]:
    expected = required_recipes()
    errors = []
    for argv, contract in sorted(expected.items()):
        matches = [recipe for recipe in active if recipe.argv == argv]
        command = shlex.join(argv)
        if len(matches) != 1 or matches[0].job != contract.job or matches[0].shard != contract.shard:
            placement = f" on shard {contract.shard}" if contract.shard is not None else ""
            errors.append(f"{contract.job}: expected exactly one {command}{placement}")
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
        include_smoke = any(recipe.job == SMOKE_JOB for recipe in baseline)
        original = baseline_signatures(baseline, include_smoke)
        current = baseline_signatures(active, include_smoke)
        for label, difference in (("removed or changed", original - current), ("added or changed", current - original)):
            errors.extend(f"{label} since baseline (recipe, environment or umask): {shlex.join(argv)}"
                          for argv, _, _ in difference)
    return errors


def top_level_block(lines: list[str], key: str) -> list[str]:
    starts = [index for index, line in enumerate(lines) if re.match(rf"^(?:{key}|'{key}'|\"{key}\")[ \t]*:", line)]
    if len(starts) != 1 or lines[starts[0]] != f"{key}:":
        return []
    start = starts[0] + 1
    end = next((index for index in range(start, len(lines)) if not lines[index].startswith(" ")), len(lines))
    return lines[start:end]


def audit(text: str, baseline: str | None = None) -> list[str]:
    errors = []
    forbidden = (
        (r"^\s*['\"]?paths-ignore['\"]?\s*:", "path exclusions"),
        (r"\bid-token['\"]?\s*:\s*['\"]?write\b", "OIDC token write permission"),
        (r"\bsubmodules['\"]?\s*:\s*['\"]?recursive\b", "recursive submodule checkout"),
    )
    lines = [line.rstrip() for line in text.splitlines() if line.strip() and not line.lstrip().startswith("#")]
    yaml_lines = "\n".join(lines)
    for pattern, description in forbidden:
        if re.search(pattern, yaml_lines, re.M):
            errors.append(f"base.yml must run without {description}")
    if not re.search(r"^defaults:\n  run:\n(?:    #[^\n]*\n)*    shell: bash$", text, re.M):
        errors.append("base.yml must use bash as the workflow default shell")
    triggers = [line for line in top_level_block(lines, "on") if not line.startswith("        description: ")]
    if triggers != TRIGGERS:
        errors.append("base.yml triggers must match the PR, protected push, nightly and dispatch contract without merge_group")
    if top_level_block(lines, "concurrency") != CONCURRENCY:
        errors.append("base.yml concurrency must isolate PR, push, nightly and dispatch and cancel only PR runs")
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


def compare_ids(label: str, baseline: set, candidate: set, *, allow_additions: bool = False) -> None:
    missing, added = baseline - candidate, candidate - baseline
    if missing or (added and not allow_additions):
        raise ValueError(f"{label}: test IDs differ\n"
                         f"  missing: {sorted(missing)}\n  added: {sorted(added)}")
    if added:
        print(f"  {label}: added IDs {sorted(added)}", flush=True)


def partition_ids(recipes: list[Recipe], features: str, tree: Path, target: Path, *, candidate: bool) -> set:
    partitions = [recipe for recipe in recipes if "--partition" in recipe.argv
                  and workflow.option_values(recipe.argv, "--features") == [features]]
    legs = len(partitions)
    actual = Counter(part for recipe in partitions for part in workflow.option_values(recipe.argv, "--partition"))
    expected = Counter(f"count:{index}/{legs}" for index in range(1, legs + 1))
    if legs not in ((12,) if candidate else (6, 12)) or actual != expected:
        raise ValueError(f"{tree.name}: incomplete, duplicate or invalid {features} partitions")
    union = set()
    for recipe in partitions:
        part, = workflow.option_values(recipe.argv, "--partition")
        ids = test_ids(recipe, tree, target)
        if not ids or union & ids:
            raise ValueError(f"{tree.name}: empty or overlapping {features} partition {part}")
        union.update(ids)
        print(f"  {tree.name} {features} {part}: {len(ids)} IDs", flush=True)
    unpartitioned = Recipe(partitions[0].job, partition_selection(partitions[0].argv), partitions[0].env,
                           partitions[0].umask)
    compare_ids(f"{tree.name}: {features} unpartitioned selection vs shard union",
                test_ids(unpartitioned, tree, target), union)
    return union


def verify_test_ids(ref: str, active: list[Recipe], baseline: list[Recipe]) -> None:
    by_command = {recipe.argv: recipe for recipe in baseline if "--partition" not in recipe.argv}
    # Keep build artifacts on the workspace filesystem (runner /tmp may be a tmpfs).
    with tempfile.TemporaryDirectory(prefix="target-ci-parity-", dir=ROOT) as temp:
        scratch = Path(temp)
        baseline_tree = scratch / "baseline"
        baseline_tree.mkdir()
        archive = scratch / "baseline.tar"
        subprocess.run(["git", "archive", "--output", str(archive), ref], cwd=ROOT, check=True)
        subprocess.run(["tar", "-xf", str(archive), "-C", str(baseline_tree)], cwd=ROOT, check=True)
        archive.unlink()
        baseline_target = scratch / "baseline-target"
        candidate_target = scratch / "current-target"
        baseline_unions = {}
        for features in MATRICES.values():
            original = partition_ids(baseline, features, baseline_tree, baseline_target, candidate=False)
            current = partition_ids(active, features, ROOT, candidate_target, candidate=True)
            compare_ids(f"{features} baseline vs candidate shard union", original, current, allow_additions=True)
            print(f"  {len(original)} baseline IDs retained in the {features} shard union of {len(current)} IDs", flush=True)
            baseline_unions[features] = original

        for recipe in active:
            if "--partition" in recipe.argv or recipe.argv[1] == "check":
                continue
            print(f"Comparing test IDs for {shlex.join(recipe.argv)}", flush=True)
            current = test_ids(recipe, ROOT, candidate_target)
            if recipe.job == SMOKE_JOB:
                extra = current - baseline_unions[REDB]
                if extra:
                    raise ValueError(f"{recipe.job}: IDs absent from the baseline Redb suite: {sorted(extra)}")
                if recipe.argv not in by_command:
                    print(f"  {len(current)} smoke IDs covered by the baseline Redb suite", flush=True)
                    continue
            original = test_ids(by_command[recipe.argv], baseline_tree, baseline_target)
            compare_ids(f"{recipe.job}: {shlex.join(recipe.argv)}", original, current)
            print(f"  {len(current)} matching IDs", flush=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-ref", help="also compare test recipes with this local Git ref")
    parser.add_argument("--verify-test-ids", action="store_true", help="build and list tests on both trees (defaults to the pinned v3 baseline)")
    args = parser.parse_args()
    ref = args.baseline_ref or (DEFAULT_BASELINE if args.verify_test_ids else None)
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
        print(f"CI coverage parity: {len(required_recipes())} expanded recipes and strict two-mode gate verified", flush=True)
        if args.verify_test_ids:
            verify_test_ids(ref, list_recipes(workflow.jobs(text)), list_recipes(workflow.jobs(baseline)))
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"CI coverage parity failed: {error}", file=sys.stderr)
        return 1
    return 0


def exit_on_termination(signum, _frame):
    # Unwind the temporary archive and build directories if the run is stopped.
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, exit_on_termination)
    sys.exit(main())
