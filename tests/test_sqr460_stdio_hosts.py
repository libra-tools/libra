#!/usr/bin/env python3
"""SQR-460 stdio original-host handoff tests.

Plan Verification spelling:

    python3 -B tests/test_sqr460_stdio_hosts.py                    # unit suite (unittest, no pytest needed)
    python3 -B tests/test_sqr460_stdio_hosts.py --workflow-cases   # strict negative controls through the real CLIs

``--workflow-cases`` drives ``tests/sqr460_stdio_hosts.py`` (``--launch``,
``--drain``, ``--negotiate``, ``--read``, ``--write``, ``--restart``) and the
cross-card receipt hub ``tests/check_sqr235_trust.py --receipts`` as
subprocesses against synthetic, in-memory trust plans piped on stdin
(``--plan -``).  Nothing is written to disk, no host is started and no
repository is opened; every negative control must be rejected with exit 3
(fail closed), no Python traceback, and the rule-specific finding code(s) the
control targets must be present in the output.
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
import sqr460_stdio_hosts as hosts  # noqa: E402
from test_check_sqr235_trust import (  # noqa: E402
    OBSERVER,
    PHASE,
    bind_plan,
    digest_of,
    load_card_fixtures,
    scaffold,
)

SCRIPT = TESTS / "sqr460_stdio_hosts.py"
HUB = TESTS / "check_sqr235_trust.py"
FIXTURE = TESTS / "fixtures" / "sqr460_stdio_hosts.json"
CARD = "SQR-460"

RESTARTED_AT = "2026-12-29T21:00:00Z"


def fixture() -> Dict[str, Any]:
    return json.loads(FIXTURE.read_text(encoding="utf-8"))


def card_section(data: Dict[str, Any]) -> Dict[str, Any]:
    bindings = []
    for entry in data["entries"]:
        for swap_phase in data["swap_phases"]:
            bindings.append(
                {
                    "entry": entry["id"],
                    "phase": swap_phase,
                    "program": entry["program_before"] if swap_phase == "pre-swap" else entry["program_after"],
                    "cwd": entry["directory"],
                    "tree": entry["tree"],
                    "host_class": entry["class"],
                    "reopened_from_original_dir": True,
                }
            )

    write_records = []
    for entry_id, deltas in data["write_groups"]["authorized"].items():
        for group in data["write_groups"]["required_groups"]:
            write_records.append(
                {
                    "entry": entry_id,
                    "group": group,
                    "target_repo_kind": "synthetic",
                    "reopened_independently": True,
                    "real_repo_writes": 0,
                    "retries": 2 if group == "retry" else 0,
                    "deltas": [] if group == "rejected" else copy.deepcopy(deltas),
                }
            )

    should_recover = set(data["restart_recovery"]["should_recover"])
    restart_records = []
    for entry in data["entries"]:
        opened = entry["id"] in should_recover
        restart_records.append(
            {
                "entry": entry["id"],
                "opened": opened,
                "handoff_completed": opened,
                "interrupt_recovered": opened,
                "restart_attempts": 1 if opened else 0,
                "original_host": entry["host"],
                "host_class": entry["class"],
                "restart_evidence": f"controlled://sqr460/restart/{entry['id']}" if opened else None,
                "restarted_at": RESTARTED_AT if opened else None,
            }
        )

    return {
        "launch": {"bindings": bindings},
        "drain": {
            "records": [
                {"entry": entry["id"], "unsettled_chains": 0, "signoff_at": "2026-12-29T18:00:00Z"}
                for entry in data["entries"]
            ]
        },
        "negotiate": {
            "records": [
                {
                    "entry": entry["id"],
                    "renegotiated": True,
                    "capabilities": copy.deepcopy(data["negotiation"][entry["id"]]),
                }
                for entry in data["entries"]
            ]
        },
        "read": {
            "records": [
                {
                    "entry": entry["id"],
                    "repo": entry["repo"],
                    "tree": entry["tree"],
                    "working_directory": entry["directory"],
                    "projection": data["read_projections"][entry["id"]],
                }
                for entry in data["entries"]
            ]
        },
        "write": {"records": write_records},
        "restart": {"records": restart_records},
    }


def build_plan() -> Dict[str, Any]:
    fixtures = load_card_fixtures()
    plan = scaffold([CARD], fixtures)
    plan["sqr460"] = card_section(fixtures[CARD])
    return bind_plan(plan)


def binding(plan: Dict[str, Any], entry_id: str, swap_phase: str) -> Dict[str, Any]:
    for record in plan["sqr460"]["launch"]["bindings"]:
        if record.get("entry") == entry_id and record.get("phase") == swap_phase:
            return record
    raise KeyError((entry_id, swap_phase))


def record_of(plan: Dict[str, Any], section: str, entry_id: str, group: Optional[str] = None) -> Dict[str, Any]:
    for record in plan["sqr460"][section]["records"]:
        if record.get("entry") == entry_id and (group is None or record.get("group") == group):
            return record
    raise KeyError((section, entry_id, group))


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

    # ---- --launch --------------------------------------------------------- #
    def l_old_program(plan: Dict[str, Any]) -> None:
        binding(plan, "host-ide-main", "post-swap")["program"] = "libra-old"

    def l_not_reopened(plan: Dict[str, Any]) -> None:
        binding(plan, "host-ide-main", "post-swap")["reopened_from_original_dir"] = False

    def l_wrong_directory(plan: Dict[str, Any]) -> None:
        binding(plan, "host-ide-linked", "post-swap")["cwd"] = "/w/repo-main"

    def l_wrong_tree(plan: Dict[str, Any]) -> None:
        binding(plan, "host-harness", "pre-swap")["tree"] = "main"

    def l_missing_post_swap(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["launch"]["bindings"] = [
            record
            for record in plan["sqr460"]["launch"]["bindings"]
            if not (record["entry"] == "host-ext-agent" and record["phase"] == "post-swap")
        ]

    def l_duplicate(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["launch"]["bindings"].append(
            copy.deepcopy(binding(plan, "host-ide-main", "pre-swap"))
        )

    def l_host_class(plan: Dict[str, Any]) -> None:
        binding(plan, "host-harness", "pre-swap")["host_class"] = "mcp-stdio"

    def l_missing_class(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["launch"]["bindings"] = [
            record for record in plan["sqr460"]["launch"]["bindings"] if record["host_class"] != "agent-bridge-stdio"
        ]

    add("launch", "post-swap-still-runs-the-old-program", SCRIPT, ["--launch"], l_old_program, ("R-LAUNCH-ROSTER",))
    add("launch", "entry-not-reopened-from-the-original-directory", SCRIPT, ["--launch"], l_not_reopened, ("R-LAUNCH-REOPENED",))
    add("launch", "linked-tree-launched-from-the-main-directory", SCRIPT, ["--launch"], l_wrong_directory, ("R-LAUNCH-ROSTER",))
    add("launch", "binding-tree-mismatch", SCRIPT, ["--launch"], l_wrong_tree, ("R-LAUNCH-ROSTER",))
    add("launch", "post-swap-binding-missing", SCRIPT, ["--launch"], l_missing_post_swap, ("R-LAUNCH-ROSTER",))
    add("launch", "duplicated-binding", SCRIPT, ["--launch"], l_duplicate, ("R-LAUNCH-ROSTER",))
    add("launch", "host-class-mismatch", SCRIPT, ["--launch"], l_host_class, ("R-LAUNCH-HOST-CLASS",))
    add("launch", "a-host-class-was-never-launched", SCRIPT, ["--launch"], l_missing_class, ("R-LAUNCH-HOST-CLASS",))

    # ---- --drain ---------------------------------------------------------- #
    def d_unsettled(plan: Dict[str, Any]) -> None:
        record_of(plan, "drain", "host-ext-agent")["unsettled_chains"] = 2

    def d_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["drain"]["records"] = [
            record for record in plan["sqr460"]["drain"]["records"] if record["entry"] != "host-harness"
        ]

    def d_signoff(plan: Dict[str, Any]) -> None:
        record_of(plan, "drain", "host-ide-main")["signoff_at"] = "2027-01-01T00:00:00Z"

    add("drain", "unsettled-call-chains-at-signoff", SCRIPT, ["--drain"], d_unsettled, ("R-DRAIN-UNSETTLED",))
    add("drain", "drain-coverage-incomplete", SCRIPT, ["--drain"], d_coverage, ("R-DRAIN-COVERAGE",))
    add("drain", "signoff-after-as-of", SCRIPT, ["--drain"], d_signoff, ("R-DRAIN-SIGNOFF",))

    # ---- --negotiate ------------------------------------------------------ #
    def n_extra_capability(plan: Dict[str, Any]) -> None:
        record_of(plan, "negotiate", "host-ide-main")["capabilities"]["prompts"] = True

    def n_dropped_capability(plan: Dict[str, Any]) -> None:
        record_of(plan, "negotiate", "host-ide-linked")["capabilities"].pop("resources")

    def n_write_session(plan: Dict[str, Any]) -> None:
        record_of(plan, "negotiate", "host-ide-main")["capabilities"]["write_session"] = True

    def n_not_renegotiated(plan: Dict[str, Any]) -> None:
        record_of(plan, "negotiate", "host-harness")["renegotiated"] = False

    def n_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["negotiate"]["records"] = [
            record for record in plan["sqr460"]["negotiate"]["records"] if record["entry"] != "host-ide-linked"
        ]

    add("negotiate", "capability-outside-the-permission-table", SCRIPT, ["--negotiate"], n_extra_capability, ("R-NEGOTIATE-CAPABILITY",))
    add("negotiate", "capability-not-renegotiated", SCRIPT, ["--negotiate"], n_dropped_capability, ("R-NEGOTIATE-CAPABILITY",))
    add("negotiate", "write-session-granted-without-approval", SCRIPT, ["--negotiate"], n_write_session, ("R-NEGOTIATE-CAPABILITY",))
    add("negotiate", "entry-not-renegotiated", SCRIPT, ["--negotiate"], n_not_renegotiated, ("R-NEGOTIATE-RENEGOTIATED",))
    add("negotiate", "negotiation-coverage-incomplete", SCRIPT, ["--negotiate"], n_coverage, ("R-NEGOTIATE-COVERAGE",))

    # ---- --read ----------------------------------------------------------- #
    def r_projection(plan: Dict[str, Any]) -> None:
        record_of(plan, "read", "host-ide-main")["projection"] = "projection-linked-tree"

    def r_directory(plan: Dict[str, Any]) -> None:
        record_of(plan, "read", "host-ext-agent")["working_directory"] = "/w/repo-linked"

    def r_tree(plan: Dict[str, Any]) -> None:
        record_of(plan, "read", "host-harness")["tree"] = "main"

    def r_repo(plan: Dict[str, Any]) -> None:
        record_of(plan, "read", "host-ide-linked")["repo"] = "repo-main"

    def r_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["read"]["records"] = [
            record for record in plan["sqr460"]["read"]["records"] if record["entry"] != "host-ide-main"
        ]

    add("read", "projection-differs-from-the-independent-expectation", SCRIPT, ["--read"], r_projection, ("R-READ-PROJECTION",))
    add("read", "response-not-from-the-target-working-directory", SCRIPT, ["--read"], r_directory, ("R-READ-DIRECTORY",))
    add("read", "response-from-another-tree", SCRIPT, ["--read"], r_tree, ("R-READ-TREE",))
    add("read", "response-from-another-repository", SCRIPT, ["--read"], r_repo, ("R-READ-REPO",))
    add("read", "read-coverage-incomplete", SCRIPT, ["--read"], r_coverage, ("R-READ-COVERAGE",))

    # ---- --write ---------------------------------------------------------- #
    def w_authorized(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ide-main", "authorized")["deltas"] = [{"key": "delta-1", "op": "insert"}]

    def w_retry(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ext-agent", "retry")["deltas"] = []

    def w_rejected(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ide-main", "rejected")["deltas"] = [{"key": "delta-9", "op": "insert"}]

    def w_real_repo(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ide-main", "authorized")["real_repo_writes"] = 1

    def w_not_synthetic(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ext-agent", "authorized")["target_repo_kind"] = "real"

    def w_not_reopened(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ide-main", "authorized")["reopened_independently"] = False

    def w_retry_without_retries(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ide-main", "retry")["retries"] = 0

    def w_authorized_with_retries(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ext-agent", "authorized")["retries"] = 3

    def w_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["write"]["records"] = [
            record
            for record in plan["sqr460"]["write"]["records"]
            if not (record["entry"] == "host-ide-main" and record["group"] == "rejected")
        ]

    def w_unknown_group(plan: Dict[str, Any]) -> None:
        record_of(plan, "write", "host-ide-main", "authorized")["group"] = "shadow"

    add("write", "authorized-delta-multiset-differs", SCRIPT, ["--write"], w_authorized, ("R-WRITE-DELTA",))
    add("write", "retry-group-did-not-converge", SCRIPT, ["--write"], w_retry, ("R-WRITE-DELTA",))
    add("write", "rejected-group-produced-deltas", SCRIPT, ["--write"], w_rejected, ("R-WRITE-REJECTED-GROUP",))
    add("write", "write-reached-a-real-repository", SCRIPT, ["--write"], w_real_repo, ("R-WRITE-REAL-REPO",))
    add("write", "write-target-is-not-the-synthetic-repo", SCRIPT, ["--write"], w_not_synthetic, ("R-WRITE-TARGET",))
    add("write", "write-group-not-reopened-independently", SCRIPT, ["--write"], w_not_reopened, ("R-WRITE-REOPENED",))
    add("write", "retry-group-without-a-retry", SCRIPT, ["--write"], w_retry_without_retries, ("R-WRITE-RETRY",))
    add("write", "authorized-group-recorded-retries", SCRIPT, ["--write"], w_authorized_with_retries, ("R-WRITE-RETRY",))
    add("write", "write-group-coverage-incomplete", SCRIPT, ["--write"], w_coverage, ("R-WRITE-COVERAGE",))
    add("write", "unknown-write-group", SCRIPT, ["--write"], w_unknown_group, ("R-WRITE-GROUP",))

    # ---- --restart ------------------------------------------------------- #
    def s_extra_open(plan: Dict[str, Any]) -> None:
        record = record_of(plan, "restart", "host-harness")
        record["opened"] = True
        record["handoff_completed"] = True
        record["interrupt_recovered"] = True
        record["restart_attempts"] = 1
        record["restart_evidence"] = "controlled://sqr460/restart/host-harness"
        record["restarted_at"] = RESTARTED_AT

    def s_missing_open(plan: Dict[str, Any]) -> None:
        record = record_of(plan, "restart", "host-ext-agent")
        record["opened"] = False
        record["handoff_completed"] = False
        record["interrupt_recovered"] = False
        record["restart_attempts"] = 0
        record["restart_evidence"] = None
        record["restarted_at"] = None

    def s_zero_attempts(plan: Dict[str, Any]) -> None:
        for record in plan["sqr460"]["restart"]["records"]:
            if record["opened"]:
                record["restart_attempts"] = 0

    def s_unbounded(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["restart_attempts"] = 9

    def s_not_completed(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["handoff_completed"] = False

    def s_not_recovered(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["interrupt_recovered"] = False

    def s_wrong_host(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["original_host"] = "harness"

    def s_wrong_host_class(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["host_class"] = "agent-bridge-stdio"

    def s_missing_evidence(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["restart_evidence"] = None

    def s_restart_after_as_of(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["restarted_at"] = "2027-01-01T00:00:00Z"

    def s_closed_claims_handoff(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-harness")["handoff_completed"] = True

    def s_closed_restarts(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-linked")["restart_attempts"] = 2

    def s_closed_evidence(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-linked")["restart_evidence"] = (
            "controlled://sqr460/restart/host-ide-linked"
        )

    def s_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["restart"]["records"] = [
            record for record in plan["sqr460"]["restart"]["records"] if record["entry"] != "host-ide-linked"
        ]

    add("restart", "entry-opened-without-a-completed-handoff", SCRIPT, ["--restart"], s_extra_open, ("R-RESTART-RECOVERED-SET",))
    add("restart", "completed-handoff-was-not-recovered", SCRIPT, ["--restart"], s_missing_open, ("R-RESTART-RECOVERED-SET",))
    add("restart", "no-observed-restart-attempt", SCRIPT, ["--restart"], s_zero_attempts, ("R-RESTART-ATTEMPTS",))
    add("restart", "unbounded-restart-attempts", SCRIPT, ["--restart"], s_unbounded, ("R-RESTART-ATTEMPTS",))
    add("restart", "opened-entry-without-a-completed-handoff", SCRIPT, ["--restart"], s_not_completed, ("R-RESTART-HANDOFF",))
    add("restart", "opened-entry-without-interrupt-recovery", SCRIPT, ["--restart"], s_not_recovered, ("R-RESTART-INTERRUPT",))
    add("restart", "restart-not-bound-to-the-original-host", SCRIPT, ["--restart"], s_wrong_host, ("R-RESTART-ORIGINAL-HOST",))
    add("restart", "restart-host-class-mismatch", SCRIPT, ["--restart"], s_wrong_host_class, ("R-RESTART-ORIGINAL-HOST",))
    add("restart", "restart-without-independent-evidence", SCRIPT, ["--restart"], s_missing_evidence, ("R-RESTART-EVIDENCE",))
    add("restart", "restart-after-the-evaluation-instant", SCRIPT, ["--restart"], s_restart_after_as_of, ("R-RESTART-EVIDENCE",))
    add("restart", "closed-entry-claims-a-completed-handoff", SCRIPT, ["--restart"], s_closed_claims_handoff, ("R-RESTART-HANDOFF",))
    add("restart", "closed-entry-recorded-restarts", SCRIPT, ["--restart"], s_closed_restarts, ("R-RESTART-ATTEMPTS",))
    add("restart", "closed-entry-recorded-restart-evidence", SCRIPT, ["--restart"], s_closed_evidence, ("R-RESTART-EVIDENCE",))
    add("restart", "restart-coverage-incomplete", SCRIPT, ["--restart"], s_coverage, ("R-RESTART-COVERAGE",))

    def s_restart_before_drain(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")["restarted_at"] = "2026-12-27T01:00:00Z"

    def s_restart_evidence_other_entry(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")[
            "restart_evidence"
        ] = "controlled://sqr460/restart/host-harness"

    def s_missing_drain_record(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["drain"]["records"] = [
            record for record in plan["sqr460"]["drain"]["records"] if record["entry"] != "host-ide-main"
        ]

    add(
        "restart",
        "restart-precedes-the-original-host-drain",
        SCRIPT,
        ["--restart"],
        s_restart_before_drain,
        ("R-RESTART-DRAIN",),
    )
    add(
        "restart",
        "restart-evidence-not-associated-with-the-entry",
        SCRIPT,
        ["--restart"],
        s_restart_evidence_other_entry,
        ("R-RESTART-EVIDENCE-BINDING",),
    )
    add(
        "restart",
        "restart-without-an-original-host-drain-record",
        SCRIPT,
        ["--restart"],
        s_missing_drain_record,
        ("R-RESTART-DRAIN",),
    )

    def s_evidence_names_the_drain_operation(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")[
            "restart_evidence"
        ] = "controlled://sqr460/drain/host-ide-main"

    def s_evidence_names_another_host_with_the_expected_host_appended(plan: Dict[str, Any]) -> None:
        record_of(plan, "restart", "host-ide-main")[
            "restart_evidence"
        ] = "controlled://sqr460/restart/host-ext-agent/host-ide-main"

    add(
        "restart",
        "restart-evidence-names-the-drain-operation",
        SCRIPT,
        ["--restart"],
        s_evidence_names_the_drain_operation,
        ("R-RESTART-EVIDENCE-BINDING",),
        rebind=True,
    )
    add(
        "restart",
        "restart-evidence-names-another-host-with-the-expected-host-appended",
        SCRIPT,
        ["--restart"],
        s_evidence_names_another_host_with_the_expected_host_appended,
        ("R-RESTART-EVIDENCE-BINDING",),
        rebind=True,
    )

    # ---- Round 5: --restart consumes the SAME shared validated drain index ----- #
    def s_drain_signoff_before_the_trusted_phase(plan: Dict[str, Any]) -> None:
        record_of(plan, "drain", "host-ide-main")["signoff_at"] = "2019-01-01T00:00:00Z"

    def s_drain_signoff_after_the_evaluation_instant(plan: Dict[str, Any]) -> None:
        record_of(plan, "drain", "host-ide-main")["signoff_at"] = "2027-01-01T00:00:00Z"

    def s_drain_signoff_for_an_unfrozen_entry(plan: Dict[str, Any]) -> None:
        record_of(plan, "drain", "host-ide-main")["entry"] = "host-shadow"

    def s_drain_record_carries_an_undeclared_field(plan: Dict[str, Any]) -> None:
        record_of(plan, "drain", "host-ide-main")["shadow"] = True

    def s_duplicated_drain_signoff(plan: Dict[str, Any]) -> None:
        plan["sqr460"]["drain"]["records"].append(
            copy.deepcopy(record_of(plan, "drain", "host-ide-main"))
        )

    add(
        "restart",
        "restart-consumes-a-drain-signoff-from-before-the-trusted-phase",
        SCRIPT,
        ["--restart"],
        s_drain_signoff_before_the_trusted_phase,
        ("R-RESTART-DRAIN",),
        rebind=True,
    )
    add(
        "restart",
        "restart-consumes-a-drain-signoff-from-after-the-evaluation-instant",
        SCRIPT,
        ["--restart"],
        s_drain_signoff_after_the_evaluation_instant,
        ("R-RESTART-DRAIN",),
        rebind=True,
    )
    add(
        "restart",
        "restart-consumes-a-drain-signoff-for-an-unfrozen-entry",
        SCRIPT,
        ["--restart"],
        s_drain_signoff_for_an_unfrozen_entry,
        ("R-RESTART-DRAIN",),
        rebind=True,
    )
    add(
        "restart",
        "restart-consumes-a-drain-record-with-an-undeclared-field",
        SCRIPT,
        ["--restart"],
        s_drain_record_carries_an_undeclared_field,
        ("R-RESTART-DRAIN",),
        rebind=True,
    )
    add(
        "restart",
        "restart-consumes-duplicated-drain-signoff-records",
        SCRIPT,
        ["--restart"],
        s_duplicated_drain_signoff,
        ("R-RESTART-DRAIN",),
        rebind=True,
    )

    # ---- missing / malformed evaluation instant and phase ------------------ #
    for mode in ("--launch", "--drain", "--negotiate", "--read", "--write", "--restart"):
        add("plan", f"missing-as-of{mode}", SCRIPT, [mode], lambda plan: plan.pop("as_of"), ("R-PLAN-AS-OF",))
        add(
            "plan",
            f"malformed-as-of{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.__setitem__("as_of", "2026-13-45T99:99:99Z"),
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
    def h_missing(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr460:write:host-ext-agent:{PHASE}")

    def h_not_applicable(plan: Dict[str, Any]) -> None:
        plan["receipts"].append(
            dict(
                receipt_entry(plan, f"sqr460:write:host-ext-agent:{PHASE}"),
                key=f"sqr460:write:host-ide-linked:{PHASE}",
                subject="host-ide-linked",
            )
        )

    def h_stale(plan: Dict[str, Any]) -> None:
        record = receipt_entry(plan, f"sqr460:launch:host-ide-main:{PHASE}")
        record["phase"] = "phase-0"
        record["key"] = "sqr460:launch:host-ide-main:phase-0"

    def h_self_signed(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr460:restart:host-ide-main:{PHASE}")["executor_id"] = OBSERVER

    def h_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"][1]["valid"] = False

    def h_public_write(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr460:negotiate:host-harness:{PHASE}")
        plan["public_writes"] = [{"id": "host-release", "kind": "release"}]

    add("receipts", "missing-required-receipt", HUB, ["--receipts"], h_missing, ("R-RECEIPT-KEYS",))
    add("receipts", "receipt-for-a-non-applicable-entry", HUB, ["--receipts"], h_not_applicable, ("R-RECEIPT-UNEXPECTED-KEY",))
    add("receipts", "stale-phase-receipt", HUB, ["--receipts"], h_stale, ("R-RECEIPT-KEYS",))
    add("receipts", "observer-equals-executor", HUB, ["--receipts"], h_self_signed, ("R-RECEIPT-INDEPENDENCE",))
    add("receipts", "invalid-required-credential", HUB, ["--receipts"], h_credential, ("R-CREDENTIAL-VALID",))
    add(
        "receipts",
        "public-write-without-receipt",
        HUB,
        ["--receipts"],
        h_public_write,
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
        ("launch", SCRIPT, ["--launch"]),
        ("drain", SCRIPT, ["--drain"]),
        ("negotiate", SCRIPT, ["--negotiate"]),
        ("read", SCRIPT, ["--read"]),
        ("write", SCRIPT, ["--write"]),
        ("restart", SCRIPT, ["--restart"]),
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
        ("missing-plan", ["--launch"], None, 2),
        ("unreadable-plan", ["--launch", "--plan", "/nonexistent/sqr460-plan.json"], None, 4),
        ("bad-plan-schema", ["--launch"], {"schema": "wrong/1"}, 4),
        ("empty-stdin-plan", ["--launch", "--plan", "-"], None, 4),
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
            [sys.executable, "-B", str(SCRIPT), "--launch", "--offline-replay", "--plan", "-"],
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
        for mode in ("launch", "drain", "negotiate", "read", "write", "restart"):
            report = hosts.evaluate_mode(mode, self.plan, self.fixtures, self.fixtures["SQR-235"], False)
            self.assertEqual(report.findings, [], mode)

    def test_hub_receipts_accept_the_valid_plan(self) -> None:
        report = hub.evaluate_mode("receipts", self.plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertEqual(report.findings, [])

    def test_write_receipts_only_cover_write_applicable_entries(self) -> None:
        keys = hub.expected_receipt_keys(self.fixture, PHASE)
        self.assertIn(f"sqr460:write:host-ide-main:{PHASE}", keys)
        self.assertNotIn(f"sqr460:write:host-ide-linked:{PHASE}", keys)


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
                report = hosts.evaluate_mode(
                    case.argv[0].lstrip("-"), plan, self.fixtures, self.fixtures["SQR-235"], case.live
                )
            self.assertFalse(report.ok, f"{case.group}/{case.name} was accepted")
            for code in case.codes:
                self.assertIn(code, report.codes, f"{case.group}/{case.name} missed {code}")

    def test_fixture_receipt_subjects_must_match_applies(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["receipt_subjects"]["write"] = [
            {"id": "host-ide-main", "phases": ["round-1", "round-2"]},
            {"id": "host-ide-linked", "phases": ["round-1", "round-2"]},
            {"id": "host-ext-agent", "phases": ["round-1", "round-2"]},
        ]
        report = hosts.evaluate_mode("write", self.plan, {CARD: broken}, self.fixtures["SQR-235"], False)
        self.assertFalse(report.ok)

    def test_fixture_negotiation_must_cover_every_entry(self) -> None:
        broken = copy.deepcopy(self.fixture)
        del broken["negotiation"]["host-harness"]
        report = hosts.evaluate_mode("negotiate", self.plan, {CARD: broken}, self.fixtures["SQR-235"], False)
        self.assertFalse(report.ok)

    def test_undeclared_card_fails_closed(self) -> None:
        plan = copy.deepcopy(self.plan)
        plan["cards"] = []
        self.assertFalse(
            hosts.evaluate_mode("launch", plan, self.fixtures, self.fixtures["SQR-235"], False).ok
        )

    def test_duplicate_source_roster_entries_are_rejected(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["entries"] = broken["entries"] + [copy.deepcopy(broken["entries"][0])]
        for mode in ("launch", "drain", "negotiate", "read", "write", "restart"):
            report = hosts.evaluate_mode(
                mode, self.plan, {CARD: broken}, self.fixtures["SQR-235"], False
            )
            self.assertFalse(report.ok, mode)
            self.assertIn("R-FIXTURE-CARD", report.codes, mode)


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(prog="test_sqr460_stdio_hosts.py", description="SQR-460 verifier tests")
    parser.add_argument("--workflow-cases", action="store_true", help="run the strict negative-control matrix through the real CLIs")
    args = parser.parse_args(argv)
    if args.workflow_cases:
        return workflow_cases()
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
