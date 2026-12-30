#!/usr/bin/env python3
"""SQR-451 maintenance scheduled-task handoff tests.

Plan Verification spelling:

    python3 -B tests/test_sqr451_maintenance.py                    # unit suite (unittest, no pytest needed)
    python3 -B tests/test_sqr451_maintenance.py --workflow-cases   # strict negative controls through the real CLIs

``--workflow-cases`` drives ``tests/sqr451_maintenance.py`` (``--inventory``,
``--quiesce``, ``--readonly``, ``--settings``, ``--trigger``, ``--recover``)
and the cross-card receipt hub ``tests/check_sqr235_trust.py --receipts`` as
subprocesses against synthetic, in-memory trust plans piped on stdin
(``--plan -``).  Nothing is written to disk and no scheduler, configuration
file or repository is touched; every negative control must be rejected with
exit 3 (fail closed), no Python traceback, and the rule-specific finding
code(s) the control targets must be present in the output.
"""

from __future__ import annotations

import argparse
import copy
import json
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Any, Callable, Dict, List, NamedTuple, Optional, Tuple

ROOT = Path(__file__).resolve().parents[1]
TESTS = ROOT / "tests"
if str(TESTS) not in sys.path:
    sys.path.insert(0, str(TESTS))

import check_sqr235_trust as hub  # noqa: E402
import sqr451_maintenance as maintenance  # noqa: E402
from test_check_sqr235_trust import (  # noqa: E402
    OBSERVER,
    PHASE,
    bind_plan,
    digest_of,
    load_card_fixtures,
    scaffold,
)

SCRIPT = TESTS / "sqr451_maintenance.py"
HUB = TESTS / "check_sqr235_trust.py"
FIXTURE = TESTS / "fixtures" / "sqr451_maintenance.json"
CARD = "SQR-451"

QUIESCED_AT = "2026-12-29T18:30:00Z"
REBOUND_AT = "2026-12-29T19:00:00Z"
TRIGGERED_AT = "2026-12-29T20:00:00Z"
INTERRUPTED_AT = "2026-12-29T19:30:00Z"


def fixture() -> Dict[str, Any]:
    return json.loads(FIXTURE.read_text(encoding="utf-8"))


def card_section(data: Dict[str, Any]) -> Dict[str, Any]:
    return {
        "inventory": {
            "bindings": [
                {
                    "task": task["id"],
                    "account": task["account"],
                    "repo": task["repo"],
                    "directory": task["directory"],
                    "scheduler": task["scheduler"],
                    "program": task["expected_program"],
                    "file_loaded": bool(task["file_loaded"]),
                }
                for task in data["tasks"]
            ]
        },
        "quiesce": {
            "records": [
                {
                    "task": task["id"],
                    "still_triggerable": False,
                    "still_running": False,
                    "signoff_at": "2026-12-29T18:00:00Z",
                }
                for task in data["tasks"]
            ]
        },
        "readonly": {
            "inspected": list(data["readonly_targets"]),
            "period": {"start": "2026-12-29T00:00:00Z", "end": "2026-12-29T12:00:00Z"},
            "writes": [],
        },
        "settings": {
            "diffs": [
                {
                    "task": approval["task"],
                    "field": approval["field"],
                    "from": approval["from"],
                    "to": approval["to"],
                    "order": approval["order"],
                    "approved": True,
                    "approval_id": approval["approval_id"],
                }
                for approval in data["settings_approvals"]
            ]
        },
        "trigger": {
            "observation_start": data["trigger_observation"]["start"],
            "executions": [
                {
                    "task": task["id"],
                    "invocations": task["expected_invocations"],
                    "program": task["new_program"] if task["should_trigger"] else None,
                    "scheduler_started": bool(task["should_trigger"]),
                    "execution_id": f"exec-{task['id']}" if task["should_trigger"] else None,
                    "quiesced_at": QUIESCED_AT if task["should_trigger"] else None,
                    "rebound_at": REBOUND_AT if task["should_trigger"] else None,
                    "triggered_at": TRIGGERED_AT if task["should_trigger"] else None,
                }
                for task in data["tasks"]
            ],
        },
        "recover": {
            "records": [
                {
                    "task": task["id"],
                    "original_task_id": task["id"],
                    "registration_id": data["recovery_scenarios"][task["id"]]["registration_id"],
                    "final_state": data["recovery_table"][task["id"]],
                    "retries": 1,
                    "replayed_by_original_id": True,
                    "interrupt_kind": data["recovery_scenarios"][task["id"]]["interrupt_kind"],
                    "interrupted_attempt": data["recovery_scenarios"][task["id"]]["interrupted_attempt"],
                    "interrupt_evidence": data["recovery_scenarios"][task["id"]][
                        "expected_interrupt_evidence"
                    ],
                    "replay_evidence": data["recovery_scenarios"][task["id"]]["expected_replay_evidence"],
                    "interrupted_at": INTERRUPTED_AT,
                }
                for task in data["tasks"]
            ]
        },
    }


def build_plan() -> Dict[str, Any]:
    fixtures = load_card_fixtures()
    plan = scaffold([CARD], fixtures)
    plan["sqr451"] = card_section(fixtures[CARD])
    return bind_plan(plan)


def entry(plan: Dict[str, Any], section: str, key: str, task_id: str) -> Dict[str, Any]:
    for record in plan["sqr451"][section][key]:
        if record.get("task") == task_id:
            return record
    raise KeyError(task_id)


def program_approval(plan: Dict[str, Any], task_id: str) -> Dict[str, Any]:
    """The frozen `program` rebinding approval diff consumed by --trigger."""
    for diff in plan["sqr451"]["settings"]["diffs"]:
        if diff.get("task") == task_id and diff.get("field") == "program":
            return diff
    raise KeyError(task_id)


def receipt_entry(plan: Dict[str, Any], key: str) -> Dict[str, Any]:
    for record in plan["receipts"]:
        if record.get("key") == key:
            return record
    raise KeyError(key)


def run_cli(
    script: Path,
    argv: List[str],
    plan: Optional[Dict[str, Any]] = None,
    live: bool = False,
) -> subprocess.CompletedProcess:
    command = [sys.executable, "-B", str(script), *argv, "--live-acceptance" if live else "--offline-replay"]
    if plan is not None:
        command += ["--plan", "-"]
    return subprocess.run(
        command,
        input=json.dumps(plan) if plan is not None else "",
        capture_output=True,
        text=True,
    )


class Case(NamedTuple):
    group: str
    name: str
    script: Path
    argv: List[str]
    mutate: Optional[Callable[[Dict[str, Any]], None]]
    expect: int
    codes: Tuple[str, ...] = ()
    live: bool = False
    rebind: bool = False


def workflow_case_list() -> List[Case]:
    cases: List[Case] = []

    def add(
        group: str,
        name: str,
        script: Path,
        argv: List[str],
        mutate: Optional[Callable[[Dict[str, Any]], None]],
        codes: Tuple[str, ...] = (),
        expect: int = 3,
        live: bool = False,
        rebind: bool = False,
    ) -> None:
        cases.append(Case(group, name, script, argv, mutate, expect, codes, live, rebind))

    def drop_receipt(plan: Dict[str, Any], key: str) -> None:
        plan["receipts"] = [record for record in plan["receipts"] if record.get("key") != key]

    # ---- --inventory ------------------------------------------------------ #
    def i_directory(plan: Dict[str, Any]) -> None:
        entry(plan, "inventory", "bindings", "task-b")["directory"] = "/w/repo-main/sub-a"

    def i_file_loaded(plan: Dict[str, Any]) -> None:
        entry(plan, "inventory", "bindings", "task-c")["file_loaded"] = True

    def i_program(plan: Dict[str, Any]) -> None:
        entry(plan, "inventory", "bindings", "task-a")["program"] = "libra-new"

    def i_missing(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["inventory"]["bindings"] = [
            record for record in plan["sqr451"]["inventory"]["bindings"] if record["task"] != "task-d"
        ]

    def i_duplicate(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["inventory"]["bindings"].append(
            copy.deepcopy(entry(plan, "inventory", "bindings", "task-a"))
        )

    def i_unknown_task(plan: Dict[str, Any]) -> None:
        entry(plan, "inventory", "bindings", "task-a")["task"] = "task-z"

    add("inventory", "same-repo-different-directory-collapsed", SCRIPT, ["--inventory"], i_directory, ("R-INVENTORY-ROSTER",))
    add("inventory", "file-not-loaded-distinction-lost", SCRIPT, ["--inventory"], i_file_loaded, ("R-INVENTORY-ROSTER",))
    add("inventory", "binding-program-not-the-registered-one", SCRIPT, ["--inventory"], i_program, ("R-INVENTORY-ROSTER",))
    add("inventory", "binding-roster-incomplete", SCRIPT, ["--inventory"], i_missing, ("R-INVENTORY-ROSTER",))
    add("inventory", "duplicated-binding", SCRIPT, ["--inventory"], i_duplicate, ("R-INVENTORY-ROSTER",))
    add("inventory", "unknown-task-in-binding", SCRIPT, ["--inventory"], i_unknown_task, ("R-INVENTORY-ROSTER",))

    # ---- --quiesce ------------------------------------------------------- #
    def q_triggerable(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-a")["still_triggerable"] = True

    def q_running(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-b")["still_running"] = True

    def q_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["quiesce"]["records"] = [
            record for record in plan["sqr451"]["quiesce"]["records"] if record["task"] != "task-c"
        ]

    def q_signoff(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-a")["signoff_at"] = "2027-01-01T00:00:00Z"

    add("quiesce", "old-task-still-triggerable", SCRIPT, ["--quiesce"], q_triggerable, ("R-QUIESCE-TRIGGERABLE",))
    add("quiesce", "old-task-still-running", SCRIPT, ["--quiesce"], q_running, ("R-QUIESCE-RUNNING",))
    add("quiesce", "quiesce-coverage-incomplete", SCRIPT, ["--quiesce"], q_coverage, ("R-QUIESCE-COVERAGE",))
    add("quiesce", "signoff-after-as-of", SCRIPT, ["--quiesce"], q_signoff, ("R-QUIESCE-SIGNOFF",))

    # ---- --readonly ------------------------------------------------------ #
    def ro_write(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["readonly"]["writes"] = [{"target": "repo-main", "kind": "repo"}]

    def ro_targets(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["readonly"]["inspected"] = ["repo", "config"]

    def ro_period(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["readonly"]["period"]["end"] = "2027-01-01T00:00:00Z"

    def ro_period_order(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["readonly"]["period"]["start"] = "2026-12-29T18:00:00Z"

    add("readonly", "write-during-readonly-preflight", SCRIPT, ["--readonly"], ro_write, ("R-READONLY-WRITE",))
    add("readonly", "inspection-targets-incomplete", SCRIPT, ["--readonly"], ro_targets, ("R-READONLY-TARGETS",))
    add("readonly", "readonly-period-ends-after-as-of", SCRIPT, ["--readonly"], ro_period, ("R-READONLY-PERIOD",))
    add("readonly", "readonly-period-inverted", SCRIPT, ["--readonly"], ro_period_order, ("R-READONLY-PERIOD",))

    # ---- --settings ------------------------------------------------------ #
    def s_extra_diff(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"].append(
            {
                "task": "task-a",
                "field": "environment",
                "from": "A",
                "to": "B",
                "order": 5,
                "approved": True,
                "approval_id": "APR-SET-5",
            }
        )

    def s_unloaded_task(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"].append(
            {
                "task": "task-c",
                "field": "program",
                "from": "libra-old",
                "to": "libra-new",
                "order": 5,
                "approved": True,
                "approval_id": "APR-SET-5",
            }
        )

    def s_wrong_target(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"][0]["to"] = "libra-unknown"

    def s_wrong_order(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"][1]["order"] = 9

    def s_unapproved(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"][0]["approved"] = False

    def s_missing(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"] = plan["sqr451"]["settings"]["diffs"][1:]

    add("settings", "unapproved-extra-diff", SCRIPT, ["--settings"], s_extra_diff, ("R-SETTINGS-COVERAGE",))
    add("settings", "diff-for-a-file-that-was-never-loaded", SCRIPT, ["--settings"], s_unloaded_task, ("R-SETTINGS-UNLOADED",))
    add("settings", "diff-target-value-not-approved", SCRIPT, ["--settings"], s_wrong_target, ("R-SETTINGS-COVERAGE",))
    add("settings", "diff-order-not-the-approved-sequence", SCRIPT, ["--settings"], s_wrong_order, ("R-SETTINGS-ORDER",))
    add("settings", "diff-without-approval", SCRIPT, ["--settings"], s_unapproved, ("R-SETTINGS-UNAPPROVED",))
    add("settings", "approved-diff-missing", SCRIPT, ["--settings"], s_missing, ("R-SETTINGS-COVERAGE",))

    # ---- --trigger ------------------------------------------------------- #
    def t_retired_invoked(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-b")["invocations"] = 1

    def t_double(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-a")["invocations"] = 2

    def t_wrong_program(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-a")["program"] = "libra-old"

    def t_not_scheduler(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-d")["scheduler_started"] = False

    def t_duplicate_id(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-d")["execution_id"] = "exec-task-a"

    def t_retired_execution_id(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-b")["execution_id"] = "exec-task-b"

    def t_retired_trigger_timestamp(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-b")["triggered_at"] = "2026-12-29T20:00:00Z"

    def t_historical_execution(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-a")["triggered_at"] = "2020-01-01T00:00:00Z"

    def t_before_rebinding(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-a")["triggered_at"] = "2026-12-29T18:45:00Z"

    def t_before_observation_start(plan: Dict[str, Any]) -> None:
        entry(plan, "trigger", "executions", "task-a")["quiesced_at"] = "2026-12-29T17:00:00Z"

    def t_observation_start_drift(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["trigger"]["observation_start"] = "2026-12-29T17:00:00Z"

    def t_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["trigger"]["executions"] = [
            record for record in plan["sqr451"]["trigger"]["executions"] if record["task"] != "task-c"
        ]

    add("trigger", "retired-task-was-invoked", SCRIPT, ["--trigger"], t_retired_invoked, ("R-TRIGGER-INVOCATIONS",))
    add("trigger", "opening-task-executed-twice", SCRIPT, ["--trigger"], t_double, ("R-TRIGGER-INVOCATIONS",))
    add("trigger", "execution-on-a-non-approved-program", SCRIPT, ["--trigger"], t_wrong_program, ("R-TRIGGER-PROGRAM",))
    add("trigger", "execution-not-started-by-the-scheduler", SCRIPT, ["--trigger"], t_not_scheduler, ("R-TRIGGER-SCHEDULER",))
    add("trigger", "execution-id-not-unique", SCRIPT, ["--trigger"], t_duplicate_id, ("R-TRIGGER-EXECUTION-ID",))
    add("trigger", "retired-task-recorded-an-execution", SCRIPT, ["--trigger"], t_retired_execution_id, ("R-TRIGGER-STOPPED",))
    add("trigger", "retired-task-recorded-a-trigger-timestamp", SCRIPT, ["--trigger"], t_retired_trigger_timestamp, ("R-TRIGGER-STOPPED",))
    add("trigger", "historical-execution-timestamp", SCRIPT, ["--trigger"], t_historical_execution, ("R-TRIGGER-INTERVAL",))
    add("trigger", "execution-before-approved-rebinding", SCRIPT, ["--trigger"], t_before_rebinding, ("R-TRIGGER-INTERVAL",))
    add("trigger", "execution-before-the-observation-interval", SCRIPT, ["--trigger"], t_before_observation_start, ("R-TRIGGER-INTERVAL",))
    add("trigger", "observation-interval-drift", SCRIPT, ["--trigger"], t_observation_start_drift, ("R-TRIGGER-INTERVAL",))
    add("trigger", "trigger-coverage-incomplete", SCRIPT, ["--trigger"], t_coverage, ("R-TRIGGER-COVERAGE",))

    # ---- --recover ------------------------------------------------------- #
    def v_state(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-b")["final_state"] = "rebound"

    def v_original_id(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["original_task_id"] = "task-b"

    def v_not_replayed(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["replayed_by_original_id"] = False

    def v_no_interrupt_evidence(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a").pop("interrupt_evidence")

    def v_no_replay_evidence(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a").pop("replay_evidence")

    def v_wrong_interrupt_kind(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["interrupt_kind"] = "voluntary-stop"

    def v_zero_retries(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["retries"] = 0

    def v_too_many_retries(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["retries"] = 9

    def v_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["recover"]["records"] = [
            record for record in plan["sqr451"]["recover"]["records"] if record["task"] != "task-d"
        ]

    add("recover", "final-state-not-in-recovery-table", SCRIPT, ["--recover"], v_state, ("R-RECOVER-STATE",))
    add("recover", "retry-not-replayed-by-original-id", SCRIPT, ["--recover"], v_original_id, ("R-RECOVER-ORIGINAL-ID",))
    add("recover", "replay-flag-missing", SCRIPT, ["--recover"], v_not_replayed, ("R-RECOVER-ORIGINAL-ID",))
    add("recover", "retry-without-interrupt-evidence", SCRIPT, ["--recover"], v_no_interrupt_evidence, ("R-RECOVER-INTERRUPTION",))
    add("recover", "retry-without-replay-evidence", SCRIPT, ["--recover"], v_no_replay_evidence, ("R-RECOVER-INTERRUPTION",))
    add("recover", "interruption-kind-not-the-mandatory-scenario", SCRIPT, ["--recover"], v_wrong_interrupt_kind, ("R-RECOVER-INTERRUPTION",))
    add("recover", "recovery-without-a-retry", SCRIPT, ["--recover"], v_zero_retries, ("R-RECOVER-RETRY-BOUND",))
    add("recover", "recovery-outside-the-retry-budget", SCRIPT, ["--recover"], v_too_many_retries, ("R-RECOVER-RETRY-BOUND",))
    add("recover", "recover-coverage-incomplete", SCRIPT, ["--recover"], v_coverage, ("R-RECOVER-COVERAGE",))

    def v_borrowed_replay_evidence(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["replay_evidence"] = (
            "controlled://sqr451/replay/task-d"
        )

    def v_borrowed_interrupt_evidence(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["interrupt_evidence"] = (
            "controlled://sqr451/interrupt/task-d"
        )

    def v_wrong_registration(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["registration_id"] = "reg-task-b"

    def v_wrong_attempt(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["interrupted_attempt"] = 2

    def v_interruption_before_handoff(plan: Dict[str, Any]) -> None:
        entry(plan, "recover", "records", "task-a")["interrupted_at"] = "2026-12-27T01:00:00Z"

    add(
        "recover",
        "replay-evidence-borrowed-from-another-registration",
        SCRIPT,
        ["--recover"],
        v_borrowed_replay_evidence,
        ("R-RECOVER-EVIDENCE-BINDING",),
    )
    add(
        "recover",
        "interrupt-evidence-borrowed-from-another-registration",
        SCRIPT,
        ["--recover"],
        v_borrowed_interrupt_evidence,
        ("R-RECOVER-EVIDENCE-BINDING",),
    )
    add(
        "recover",
        "recovery-record-not-bound-to-the-frozen-registration",
        SCRIPT,
        ["--recover"],
        v_wrong_registration,
        ("R-RECOVER-REGISTRATION",),
    )
    add(
        "recover",
        "recovery-record-not-bound-to-the-frozen-attempt-sequence",
        SCRIPT,
        ["--recover"],
        v_wrong_attempt,
        ("R-RECOVER-ATTEMPT",),
    )
    add(
        "recover",
        "interruption-precedes-the-applicable-handoff-boundary",
        SCRIPT,
        ["--recover"],
        v_interruption_before_handoff,
        ("R-RECOVER-HANDOFF",),
    )

    def t_signoff_after_execution(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-a")["signoff_at"] = "2026-12-29T23:00:00Z"

    def t_missing_settings_approval(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"] = [
            diff for diff in plan["sqr451"]["settings"]["diffs"] if diff["task"] != "task-a"
        ]

    add(
        "trigger",
        "execution-precedes-the-independent-quiescence-signoff",
        SCRIPT,
        ["--trigger"],
        t_signoff_after_execution,
        ("R-TRIGGER-QUIESCENCE",),
    )
    add(
        "trigger",
        "rebinding-without-an-independent-settings-approval",
        SCRIPT,
        ["--trigger"],
        t_missing_settings_approval,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
    )

    # ---- Round 4: exact program-rebinding join and the shared quiescence index - #
    def t_program_approval_removed_unrelated_retained(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["settings"]["diffs"] = [
            diff
            for diff in plan["sqr451"]["settings"]["diffs"]
            if not (diff["task"] == "task-a" and diff["field"] == "program")
        ]

    def t_program_approval_id_not_frozen(plan: Dict[str, Any]) -> None:
        for diff in plan["sqr451"]["settings"]["diffs"]:
            if diff["task"] == "task-a" and diff["field"] == "program":
                diff["approval_id"] = "APR-SET-SHADOW"

    def t_program_approval_destination_not_frozen(plan: Dict[str, Any]) -> None:
        for diff in plan["sqr451"]["settings"]["diffs"]:
            if diff["task"] == "task-a" and diff["field"] == "program":
                diff["to"] = "libra-unknown"

    def v_recover_signoff_still_running(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-a")["still_running"] = True

    def v_recover_signoff_still_triggerable(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-a")["still_triggerable"] = True

    def v_recover_duplicate_signoff(plan: Dict[str, Any]) -> None:
        plan["sqr451"]["quiesce"]["records"].append(
            copy.deepcopy(entry(plan, "quiesce", "records", "task-a"))
        )

    add(
        "trigger",
        "program-rebinding-approval-missing-while-an-unrelated-approval-remains",
        SCRIPT,
        ["--trigger"],
        t_program_approval_removed_unrelated_retained,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )
    add(
        "trigger",
        "program-rebinding-approval-id-is-not-the-frozen-identity",
        SCRIPT,
        ["--trigger"],
        t_program_approval_id_not_frozen,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )
    add(
        "trigger",
        "program-rebinding-destination-is-not-the-frozen-destination",
        SCRIPT,
        ["--trigger"],
        t_program_approval_destination_not_frozen,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )
    add(
        "recover",
        "quiescence-signoff-reports-a-still-running-task",
        SCRIPT,
        ["--recover"],
        v_recover_signoff_still_running,
        ("R-RECOVER-HANDOFF",),
        rebind=True,
    )
    add(
        "recover",
        "quiescence-signoff-reports-a-still-triggerable-task",
        SCRIPT,
        ["--recover"],
        v_recover_signoff_still_triggerable,
        ("R-RECOVER-HANDOFF",),
        rebind=True,
    )
    add(
        "recover",
        "duplicated-quiescence-signoff-records",
        SCRIPT,
        ["--recover"],
        v_recover_duplicate_signoff,
        ("R-RECOVER-HANDOFF",),
        rebind=True,
    )

    # ---- Round 5: closed approval / signoff schemas and the frozen task roster - #
    def t_program_approval_undeclared_field(plan: Dict[str, Any]) -> None:
        program_approval(plan, "task-a")["revoked"] = True

    def t_program_approval_missing_order(plan: Dict[str, Any]) -> None:
        del program_approval(plan, "task-a")["order"]

    def t_quiescence_signoff_undeclared_field(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-a")["approved"] = False

    def t_quiescence_signoff_for_an_unknown_task(plan: Dict[str, Any]) -> None:
        extra = copy.deepcopy(entry(plan, "quiesce", "records", "task-a"))
        extra["task"] = "task-unknown"
        plan["sqr451"]["quiesce"]["records"].append(extra)

    def t_quiescence_signoff_substitutes_an_original_task(plan: Dict[str, Any]) -> None:
        entry(plan, "quiesce", "records", "task-b")["task"] = "task-unknown"

    add(
        "trigger",
        "program-approval-carries-an-undeclared-field",
        SCRIPT,
        ["--trigger"],
        t_program_approval_undeclared_field,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )
    add(
        "trigger",
        "program-approval-is-missing-the-frozen-order",
        SCRIPT,
        ["--trigger"],
        t_program_approval_missing_order,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )
    for mode, group in (("--trigger", "trigger"), ("--recover", "recover")):
        add(
            group,
            "quiescence-signoff-carries-an-undeclared-field",
            SCRIPT,
            [mode],
            t_quiescence_signoff_undeclared_field,
            ("R-TRIGGER-QUIESCENCE",) if mode == "--trigger" else ("R-RECOVER-HANDOFF",),
            rebind=True,
        )
        add(
            group,
            "quiescence-signoff-for-a-task-outside-the-frozen-roster",
            SCRIPT,
            [mode],
            t_quiescence_signoff_for_an_unknown_task,
            ("R-TRIGGER-QUIESCENCE",) if mode == "--trigger" else ("R-RECOVER-HANDOFF",),
            rebind=True,
        )
        add(
            group,
            "quiescence-signoff-substitutes-an-original-task-identity",
            SCRIPT,
            [mode],
            t_quiescence_signoff_substitutes_an_original_task,
            ("R-TRIGGER-QUIESCENCE",) if mode == "--trigger" else ("R-RECOVER-HANDOFF",),
            rebind=True,
        )

    # ---- Round 6: the frozen program-approval order identity ----------------- #
    def t_program_approval_order_not_frozen(plan: Dict[str, Any]) -> None:
        program_approval(plan, "task-a")["order"] = 99

    def t_program_approval_orders_swapped(plan: Dict[str, Any]) -> None:
        first = program_approval(plan, "task-a")
        second = program_approval(plan, "task-d")
        first["order"], second["order"] = second["order"], first["order"]
        # Keep the applied sequence itself the approved `[1, 2, 3, 4]` so the only
        # defect is the per-task frozen order identity.
        plan["sqr451"]["settings"]["diffs"].sort(key=lambda diff: diff["order"])

    add(
        "trigger",
        "program-rebinding-order-is-not-the-frozen-order",
        SCRIPT,
        ["--trigger"],
        t_program_approval_order_not_frozen,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )
    add(
        "trigger",
        "program-rebinding-orders-swapped-between-two-valid-approvals",
        SCRIPT,
        ["--trigger"],
        t_program_approval_orders_swapped,
        ("R-TRIGGER-SETTINGS-APPROVAL",),
        rebind=True,
    )

    # ---- missing / malformed evaluation instant and phase ------------------ #
    for mode in ("--inventory", "--quiesce", "--readonly", "--settings", "--trigger", "--recover"):
        add("plan", f"missing-as-of{mode}", SCRIPT, [mode], lambda plan: plan.pop("as_of"), ("R-PLAN-AS-OF",))
        add(
            "plan",
            f"malformed-as-of{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.__setitem__("as_of", "not-a-timestamp"),
            ("R-PLAN-AS-OF",),
        )
        add("plan", f"missing-phase{mode}", SCRIPT, [mode], lambda plan: plan.pop("phase"), ("R-PLAN-PHASE",))
        add(
            "plan",
            f"malformed-phase{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.__setitem__("phase", "round 9"),
            ("R-PLAN-PHASE",),
        )

    # ---- receipts / credentials ------------------------------------------ #
    def r_missing(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr451:settings:task-a:{PHASE}")

    def r_settings_for_unloaded(plan: Dict[str, Any]) -> None:
        plan["receipts"].append(
            dict(
                receipt_entry(plan, f"sqr451:settings:task-a:{PHASE}"),
                key=f"sqr451:settings:task-c:{PHASE}",
                subject="task-c",
            )
        )

    def r_stale(plan: Dict[str, Any]) -> None:
        record = receipt_entry(plan, f"sqr451:trigger:task-a:{PHASE}")
        record["phase"] = "phase-0"
        record["key"] = "sqr451:trigger:task-a:phase-0"

    def r_self_signed(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr451:recover:task-a:{PHASE}")["executor_id"] = OBSERVER

    def r_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"][1]["valid"] = False

    def r_public_write(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr451:quiesce:task-b:{PHASE}")
        plan["public_writes"] = [{"id": "schedule-publish", "kind": "release"}]

    add("receipts", "missing-required-receipt", HUB, ["--receipts"], r_missing, ("R-RECEIPT-KEYS",))
    add("receipts", "receipt-for-a-task-that-needs-none", HUB, ["--receipts"], r_settings_for_unloaded, ("R-RECEIPT-UNEXPECTED-KEY",))
    add("receipts", "stale-phase-receipt", HUB, ["--receipts"], r_stale, ("R-RECEIPT-KEYS",))
    add("receipts", "observer-equals-executor", HUB, ["--receipts"], r_self_signed, ("R-RECEIPT-INDEPENDENCE",))
    add("receipts", "invalid-required-credential", HUB, ["--receipts"], r_credential, ("R-CREDENTIAL-VALID",))
    add(
        "receipts",
        "public-write-without-receipt",
        HUB,
        ["--receipts"],
        r_public_write,
        (
            "R-RECEIPT-KEYS",
            "R-PUBLIC-WRITE-UNAUTHORIZED",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        ),
    )
    add("live", "synthetic-fixture-may-not-satisfy-live-acceptance", HUB, ["--receipts"], None, ("R-LIVE-SYNTHETIC-FIXTURE",), live=True)
    return cases


def _check(label: str, result: subprocess.CompletedProcess, expect: int, codes: Tuple[str, ...]) -> bool:
    output = result.stdout + result.stderr
    ok = result.returncode == expect and "Traceback" not in output
    missing = [code for code in codes if f"[{code}]" not in output]
    if missing:
        ok = False
        print(f"  missing rule code(s): {missing!r}")
    print(f"{'PASS' if ok else 'FAIL'} {label} exit={result.returncode} expected={expect}")
    if not ok:
        print(output)
    return ok


def _check_input_error(label: str, result: subprocess.CompletedProcess, expect: int, code: str) -> bool:
    output = result.stdout.decode("utf-8", "replace") + result.stderr.decode("utf-8", "replace")
    ok = result.returncode == expect and "Traceback" not in output and f"INPUT ERROR [{code}]" in output
    if not ok:
        print(f"  expected pinned input-error code {code!r}")
    print(f"{'PASS' if ok else 'FAIL'} {label} exit={result.returncode} expected={expect} code={code}")
    if not ok:
        print(output)
    return ok


def workflow_cases() -> int:
    failures = 0
    total = 0
    base = build_plan()
    for group, script, argv in (
        ("inventory", SCRIPT, ["--inventory"]),
        ("quiesce", SCRIPT, ["--quiesce"]),
        ("readonly", SCRIPT, ["--readonly"]),
        ("settings", SCRIPT, ["--settings"]),
        ("trigger", SCRIPT, ["--trigger"]),
        ("recover", SCRIPT, ["--recover"]),
        ("receipts", HUB, ["--receipts"]),
    ):
        result = run_cli(script, argv, base)
        total += 1
        if not _check(f"group={group} case=baseline-accepted argv={argv}", result, 0, ()):
            failures += 1

    for case in workflow_case_list():
        plan = copy.deepcopy(base)
        if case.mutate is not None:
            case.mutate(plan)
        if case.rebind:
            bind_plan(plan)
        result = run_cli(case.script, case.argv, plan, live=case.live)
        total += 1
        if not _check(f"group={case.group} case={case.name}", result, case.expect, case.codes):
            failures += 1

    for name, argv, plan, expect in (
        ("no-mode-selected", [], base, 2),
        ("missing-plan", ["--inventory"], None, 2),
        ("unreadable-plan", ["--inventory", "--plan", "/nonexistent/sqr451-plan.json"], None, 4),
        ("bad-plan-schema", ["--inventory"], {"schema": "wrong/1"}, 4),
        ("empty-stdin-plan", ["--inventory", "--plan", "-"], None, 4),
    ):
        result = run_cli(SCRIPT, argv, plan)
        total += 1
        if not _check(f"group=cli case={name}", result, expect, ()):
            failures += 1

    for name, payload, code in (
        (
            "raw-duplicate-object-key",
            b'{"schema": "libra-sqr-trust-plan/1", "schema": "libra-sqr-trust-plan/1"}',
            "INPUT-DUPLICATE-KEY",
        ),
        (
            "raw-nonstandard-numeric-constant",
            b'{"schema": "libra-sqr-trust-plan/1", "as_of": NaN}',
            "INPUT-NONSTANDARD-CONSTANT",
        ),
        (
            "raw-invalid-utf8",
            b'{"schema": "libra-sqr-trust-plan/1", "plan_id": "\xff\xfe"}',
            "INPUT-UTF8",
        ),
    ):
        result = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--inventory", "--offline-replay", "--plan", "-"],
            input=payload,
            capture_output=True,
        )
        total += 1
        if not _check_input_error(f"group=cli case={name}", result, 4, code):
            failures += 1

    print(f"workflow-cases: {total - failures}/{total} passed")
    return 0 if failures == 0 else 1


class BaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixtures = load_card_fixtures()
        self.fixture = self.fixtures[CARD]
        self.plan = build_plan()

    def test_every_mode_accepts_the_valid_plan(self) -> None:
        for mode in ("inventory", "quiesce", "readonly", "settings", "trigger", "recover"):
            report = maintenance.evaluate_mode(mode, self.plan, self.fixtures, self.fixtures["SQR-235"], False)
            self.assertEqual(report.findings, [], mode)

    def test_hub_receipts_accept_the_valid_plan(self) -> None:
        report = hub.evaluate_mode("receipts", self.plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertEqual(report.findings, [])

    def test_settings_receipts_exclude_the_unloaded_task(self) -> None:
        keys = hub.expected_receipt_keys(self.fixture, PHASE)
        self.assertNotIn(f"sqr451:settings:task-c:{PHASE}", keys)
        self.assertIn(f"sqr451:settings:task-a:{PHASE}", keys)


class RejectionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixtures = load_card_fixtures()
        self.fixture = self.fixtures[CARD]
        self.plan = build_plan()

    def test_every_workflow_case_is_rejected_with_its_rule_code(self) -> None:
        for case in workflow_case_list():
            plan = copy.deepcopy(self.plan)
            if case.mutate is not None:
                case.mutate(plan)
            if case.rebind:
                bind_plan(plan)
            if case.script is HUB:
                report = hub.evaluate_mode("receipts", plan, self.fixtures, self.fixtures["SQR-235"], case.live)
            else:
                report = maintenance.evaluate_mode(
                    case.argv[0].lstrip("-"), plan, self.fixtures, self.fixtures["SQR-235"], case.live
                )
            self.assertFalse(report.ok, f"{case.group}/{case.name} was accepted")
            for code in case.codes:
                self.assertIn(code, report.codes, f"{case.group}/{case.name} missed {code}")

    def test_fixture_recovery_table_must_cover_every_task(self) -> None:
        broken = copy.deepcopy(self.fixture)
        del broken["recovery_table"]["task-c"]
        report = maintenance.evaluate_mode(
            "recover", self.plan, {CARD: broken}, self.fixtures["SQR-235"], False
        )
        self.assertFalse(report.ok)

    def test_undeclared_card_fails_closed(self) -> None:
        plan = copy.deepcopy(self.plan)
        plan["cards"] = []
        self.assertFalse(
            maintenance.evaluate_mode("inventory", plan, self.fixtures, self.fixtures["SQR-235"], False).ok
        )

    def test_duplicate_source_roster_entries_are_rejected(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["tasks"] = broken["tasks"] + [copy.deepcopy(broken["tasks"][0])]
        for mode in ("inventory", "quiesce", "readonly", "settings", "trigger", "recover"):
            report = maintenance.evaluate_mode(
                mode, self.plan, {CARD: broken}, self.fixtures["SQR-235"], False
            )
            self.assertFalse(report.ok, mode)
            self.assertIn("R-FIXTURE-CARD", report.codes, mode)


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(prog="test_sqr451_maintenance.py", description="SQR-451 verifier tests")
    parser.add_argument("--workflow-cases", action="store_true", help="run the strict negative-control matrix through the real CLIs")
    args = parser.parse_args(argv)
    if args.workflow_cases:
        return workflow_cases()
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
