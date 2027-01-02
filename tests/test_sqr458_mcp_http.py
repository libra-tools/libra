#!/usr/bin/env python3
"""SQR-458 Unix MCP HTTP original-client handover tests.

Plan Verification spelling:

    python3 -B tests/test_sqr458_mcp_http.py
    python3 -B tests/test_sqr458_mcp_http.py --workflow-cases

``--workflow-cases`` drives ``tests/sqr458_mcp_http.py`` and the cross-card
receipt hub ``tests/check_sqr235_trust.py --receipts`` against synthetic plans
on stdin.  No file is written, no client is started and no token is read.
Every negative control must exit 3, emit no traceback, and include its rule code.
Controlled input failures exit 4 with ``INPUT ERROR`` and no traceback.
"""

from __future__ import annotations

import argparse
import copy
import hashlib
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
import sqr458_mcp_http as http  # noqa: E402
from test_check_sqr235_trust import (  # noqa: E402
    PHASE,
    bind_plan,
    load_card_fixtures,
    scaffold,
)

SCRIPT = TESTS / "sqr458_mcp_http.py"
HUB = TESTS / "check_sqr235_trust.py"
CARD = "SQR-458"
SIGNOFF_AT = "2026-12-29T18:00:00Z"
MODES = ("inventory", "quiesce", "endpoint", "rotation", "scope", "call")
# Independently frozen synthetic business records.  The baseline plan is built
# from these constants, never copied from the fixture, so a fixture that names an
# unregistered tool or a different digest cannot pass by construction.
REGISTERED_BUSINESS_TOOL = "libra_status"
UNREGISTERED_TOOL = "checkpoint.status"
BUSINESS_INPUT = {}
CALL_PAYLOADS: Dict[str, str] = {
    "http-client-1": '{"clean":true,"repo":"synthetic-repo-linux","tool":"libra_status"}',
    "http-client-2": '{"clean":true,"repo":"synthetic-repo-macos","tool":"libra_status"}',
}
REPOS: Dict[str, str] = {"http-client-1": "synthetic-repo-linux", "http-client-2": "synthetic-repo-macos"}
READ_TOOLS = (
    "libra_checkpoint_list",
    "libra_checkpoint_show",
    "libra_diff",
    "libra_status",
    "libra_trace_checkpoint_list",
    "libra_trace_checkpoint_show",
    "libra_trace_session_list",
    "libra_trace_session_show",
    "libra_workspace_list",
    "libra_workspace_show",
)


def digest_of(text: str) -> str:
    return "sha256:" + hashlib.sha256(text.encode("utf-8")).hexdigest()


def frozen_call(client_id: str) -> Dict[str, Any]:
    return {
        "tool": REGISTERED_BUSINESS_TOOL,
        "input": copy.deepcopy(BUSINESS_INPUT),
        "repo": REPOS[client_id],
        "result_digest": digest_of(CALL_PAYLOADS[client_id]),
    }


def fixture() -> Dict[str, Any]:
    return json.loads((TESTS / "fixtures" / "sqr458_mcp_http.json").read_text(encoding="utf-8"))


def card_section(data: Dict[str, Any]) -> Dict[str, Any]:
    clients = data["clients"]
    bindings = [
        {
            "client": client["id"],
            "install": client["install"],
            "service": data["service"],
            "platform": client["platform"],
            "transport": client["transport"],
            "port_mode": client["port_mode"],
            "service_manager": client["service_manager"],
            "confirmed_before_swap": True,
        }
        for client in clients
    ]
    quiesce = [
        {
            "client": client["id"],
            "running_old_services": 0,
            "auto_restartable_old_services": 0,
            "unsettled_call_chains": 0,
            "signoff_at": SIGNOFF_AT,
            "service_manager": client["service_manager"],
            "stop_seconds": 5,
            "drain_seconds": 5,
            "retries": 0,
        }
        for client in clients
    ]
    endpoints = []
    for group in data["endpoint_groups"]:
        endpoints.append(
            {
                "client": group["client"],
                "group": group["id"],
                "via": group["via"],
                "proxy_id": group["proxy_id"],
                "upstreams": list(group["approved_upstreams"]),
                "frontends": list(group["approved_frontends"]) if group["approved_frontends"] else None,
                "announced_after_rotation": True,
                "exclusive_protection": True,
                "original_file_state_verified": True,
                "loopback": True,
                "reopen_seconds": 10,
                "proxy_reload_seconds": 0 if group["via"] == "client" else 5,
                "retries": 0,
            }
        )
    rotation = [
        {
            "client": client["id"],
            "control": data["rotation_control"],
            "previous_generation_acceptances": 0,
            "token_rotated_before_announce": True,
            "evidence_ref": "controlled://sqr458/rotation/{0}".format(client["id"]),
        }
        for client in clients
    ]
    scope = [
        {
            "client": client["id"],
            "actor": data["actor_authorization"][client["id"]]["actor"],
            "allow_write": data["actor_authorization"][client["id"]]["allow_write"],
            "read_tools": list(data["actor_authorization"][client["id"]]["read_tools"]),
            "write_tools": list(data["actor_authorization"][client["id"]]["write_tools"]),
        }
        for client in clients
    ]
    calls = []
    for client in clients:
        record = frozen_call(client["id"])
        for phase in data["swap_phases"]:
            calls.append(
                {
                    "client": client["id"],
                    "phase": phase,
                    "tool": record["tool"],
                    "input": record["input"],
                    "repo_kind": "synthetic",
                    "repo": record["repo"],
                    "result_digest": record["result_digest"],
                    "response_seconds": 5,
                    "retries": 0,
                }
            )
    return {
        "inventory": {"bindings": bindings},
        "quiesce": {"records": quiesce},
        "endpoint": {"records": endpoints},
        "rotation": {"records": rotation},
        "scope": {"records": scope},
        "call": {"records": calls},
    }


def build_plan() -> Dict[str, Any]:
    fixtures = load_card_fixtures()
    plan = scaffold([CARD], fixtures)
    plan["sqr458"] = card_section(fixtures[CARD])
    return bind_plan(plan)


def combined_plan() -> Dict[str, Any]:
    """SQR-458 plus the four Wave 2 cards, accepted only by the updated hub and this verifier."""
    import test_check_sqr235_trust as trust
    import test_sqr245_upgrade as card245
    import test_sqr451_maintenance as card451
    import test_sqr460_stdio_hosts as card460

    fixtures = load_card_fixtures()
    cards = ["SQR-235", "SQR-245", "SQR-451", "SQR-460", "SQR-458"]
    plan = scaffold(cards, fixtures)
    plan["sqr235"] = trust.card_section(fixtures["SQR-235"])
    plan["sqr245"] = card245.card_section(fixtures["SQR-245"])
    plan["sqr451"] = card451.card_section(fixtures["SQR-451"])
    plan["sqr460"] = card460.card_section(fixtures["SQR-460"])
    plan["sqr458"] = card_section(fixtures["SQR-458"])
    return bind_plan(plan)


def binding(plan: Dict[str, Any], client_id: str) -> Dict[str, Any]:
    for record in plan["sqr458"]["inventory"]["bindings"]:
        if record.get("client") == client_id:
            return record
    raise KeyError(client_id)


def record_of(plan: Dict[str, Any], section: str, client_id: str, phase: Optional[str] = None) -> Dict[str, Any]:
    for record in plan["sqr458"][section]["records"]:
        if record.get("client") == client_id and (phase is None or record.get("phase") == phase):
            return record
    raise KeyError((section, client_id, phase))


def accept_mutated_fixture(plan: Dict[str, Any], mutated: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    """Recompute plan bindings, then bind receipts to a mutated SQR-458 fixture."""
    bind_plan(plan)
    digest = http.fixture_digest(mutated)
    for receipt in plan["receipts"]:
        if receipt.get("card") == CARD:
            receipt["bindings"]["policy_digest"] = digest
    fixtures = load_card_fixtures()
    fixtures[CARD] = mutated
    return fixtures


def signoff_nested_payload(plan: Dict[str, Any], depth: int = 986) -> bytes:
    """Replace the first ``signoff_at`` string with a ``depth``-deep JSON array.

    The payload is spliced as text.  ``json.dumps`` of that array would itself
    recurse and would never reach the verifier.
    """
    encoded = json.dumps(plan)
    marker = '"signoff_at": "'
    start = encoded.find(marker)
    if start < 0:
        raise AssertionError("baseline plan has no signoff_at string")
    value_start = start + len('"signoff_at": ')
    value_end = encoded.find('"', value_start + 1)
    if encoded[value_start] != '"' or value_end < 0:
        raise AssertionError("signoff_at value is not a JSON string")
    nested = ("[" * depth) + ("]" * depth)
    return (encoded[:value_start] + nested + encoded[value_end + 1 :]).encode("utf-8")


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

    def inv_unconfirmed(plan: Dict[str, Any]) -> None:
        binding(plan, "http-client-1")["confirmed_before_swap"] = False

    def inv_windows(plan: Dict[str, Any]) -> None:
        binding(plan, "http-client-1")["platform"] = "windows-x86_64"

    def inv_manager(plan: Dict[str, Any]) -> None:
        binding(plan, "http-client-1")["service_manager"] = "replacement-systemd-user"

    def inv_inapplicable(plan: Dict[str, Any]) -> None:
        binding(plan, "http-client-2")["install"] = "ext-official-windows"

    def inv_service(plan: Dict[str, Any]) -> None:
        binding(plan, "http-client-1")["service"] = "mcp-stdio"

    def inv_missing(plan: Dict[str, Any]) -> None:
        plan["sqr458"]["inventory"]["bindings"] = [
            record for record in plan["sqr458"]["inventory"]["bindings"] if record["client"] != "http-client-2"
        ]

    def inv_duplicate(plan: Dict[str, Any]) -> None:
        plan["sqr458"]["inventory"]["bindings"].append(copy.deepcopy(binding(plan, "http-client-1")))

    def inv_extra_field(plan: Dict[str, Any]) -> None:
        binding(plan, "http-client-1")["token"] = "synthetic-token-value"

    def q_running(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-1")["running_old_services"] = 1

    def q_restartable(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-2")["auto_restartable_old_services"] = 1

    def q_chains(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-1")["unsettled_call_chains"] = 2

    def q_signoff_late(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-1")["signoff_at"] = "2027-01-02T00:00:00Z"

    def q_signoff_early(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-1")["signoff_at"] = "2026-12-01T00:00:00Z"

    def q_stop_overdue(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-1")["stop_seconds"] = 31

    def q_drain_skipped(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-2")["drain_seconds"] = 0

    def q_retries(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-1")["retries"] = 9

    def q_manager(plan: Dict[str, Any]) -> None:
        record_of(plan, "quiesce", "http-client-2")["service_manager"] = "replacement-launchd-user"

    def e_previous_port(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["upstreams"] = ["http://127.0.0.1:49151"]

    def e_fixed_port(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["frontends"] = ["https://127.0.0.1:9443"]

    def e_public_host(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["upstreams"] = ["http://10.1.2.3:49152"]

    def e_scheme(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["upstreams"] = ["https://127.0.0.1:8765"]

    def e_frontend_http(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["frontends"] = ["http://127.0.0.1:8443"]

    def e_non_loopback_both(plan: Dict[str, Any]) -> None:
        record = record_of(plan, "endpoint", "http-client-2")
        record["frontends"] = ["https://10.1.2.3:8443"]
        record["upstreams"] = ["http://10.1.2.4:8765"]

    def e_direct_frontend(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["frontends"] = ["https://127.0.0.1:8443"]

    def e_announce(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["announced_after_rotation"] = False

    def e_exclusive(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["exclusive_protection"] = False

    def e_file_state(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["original_file_state_verified"] = False

    def e_via(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["via"] = "original-proxy"

    def e_proxy(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["proxy_id"] = "proxy-same-host-1"

    def e_proxy_reload(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-1")["proxy_reload_seconds"] = 5

    def e_proxy_skipped(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["proxy_reload_seconds"] = 0

    def e_reopen_overdue(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["reopen_seconds"] = 61

    def e_retries(plan: Dict[str, Any]) -> None:
        record_of(plan, "endpoint", "http-client-2")["retries"] = 3

    def r_accepted(plan: Dict[str, Any]) -> None:
        record_of(plan, "rotation", "http-client-1")["previous_generation_acceptances"] = 1

    def r_control(plan: Dict[str, Any]) -> None:
        record_of(plan, "rotation", "http-client-2")["control"] = "some-other-control"

    def r_order(plan: Dict[str, Any]) -> None:
        record_of(plan, "rotation", "http-client-1")["token_rotated_before_announce"] = False

    def r_evidence(plan: Dict[str, Any]) -> None:
        record_of(plan, "rotation", "http-client-1")["evidence_ref"] = "controlled://sqr458/rotation/http-client-2"

    def r_evidence_secret(plan: Dict[str, Any]) -> None:
        record_of(plan, "rotation", "http-client-2")["evidence_ref"] = "Bearer abcdefghijklmnop"

    def s_flipped(plan: Dict[str, Any]) -> None:
        record_of(plan, "scope", "http-client-2")["allow_write"] = True

    def s_extra(plan: Dict[str, Any]) -> None:
        record_of(plan, "scope", "http-client-1")["write_tools"].append("libra_commit")

    def s_dropped(plan: Dict[str, Any]) -> None:
        record_of(plan, "scope", "http-client-1")["read_tools"].remove("libra_status")

    def s_actor(plan: Dict[str, Any]) -> None:
        record_of(plan, "scope", "http-client-1")["actor"] = "http-client-2"

    def c_digest(plan: Dict[str, Any]) -> None:
        record_of(plan, "call", "http-client-1", "post-swap")["result_digest"] = (
            "sha256:" + ("ab" * 32)
        )

    def c_tool(plan: Dict[str, Any]) -> None:
        record_of(plan, "call", "http-client-2", "pre-swap")["tool"] = UNREGISTERED_TOOL

    def c_input(plan: Dict[str, Any]) -> None:
        record_of(plan, "call", "http-client-1", "post-swap")["input"] = {"limit": 5}

    def c_real_repo(plan: Dict[str, Any]) -> None:
        record_of(plan, "call", "http-client-1", "post-swap")["repo_kind"] = "real"

    def c_missing_phase(plan: Dict[str, Any]) -> None:
        plan["sqr458"]["call"]["records"] = [
            record
            for record in plan["sqr458"]["call"]["records"]
            if not (record["client"] == "http-client-2" and record["phase"] == "post-swap")
        ]

    def c_overdue(plan: Dict[str, Any]) -> None:
        record_of(plan, "call", "http-client-1", "pre-swap")["response_seconds"] = 16

    def c_retries(plan: Dict[str, Any]) -> None:
        record_of(plan, "call", "http-client-2", "post-swap")["retries"] = 4

    def c_null_record(plan: Dict[str, Any]) -> None:
        plan["sqr458"]["call"]["records"][0] = None

    def missing_receipt(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, "sqr458:inventory:http-client-1:{0}".format(PHASE))

    def bad_credential(plan: Dict[str, Any]) -> None:
        for entry in plan["credentials"]:
            if entry["id"] == "mcp-http-client-roster":
                entry["valid"] = False
        plan["public_writes"] = [
            {"id": "release-upload", "step": "manual-swap", "exit": "signed-package", "kind": "release"}
        ]

    def receipt_secret(plan: Dict[str, Any]) -> None:
        for entry in plan["receipts"]:
            if entry["key"] == "sqr458:call:http-client-1:{0}".format(PHASE):
                entry["token"] = "not-a-real-token"

    def rotation_token(plan: Dict[str, Any]) -> None:
        record_of(plan, "rotation", "http-client-2")["token"] = "synthetic-placeholder"

    def receipt_before_signoff(plan: Dict[str, Any]) -> None:
        for entry in plan["receipts"]:
            if entry["key"] == "sqr458:quiesce:http-client-1:{0}".format(PHASE):
                entry["signed_at"] = "2026-12-28T12:00:00Z"

    def receipt_before_signoff_with_public_write(plan: Dict[str, Any]) -> None:
        receipt_before_signoff(plan)
        plan["public_writes"] = [
            {"id": "release-upload", "step": "manual-swap", "exit": "signed-package", "kind": "release"}
        ]

    add("inventory", "client-not-confirmed-before-swap", SCRIPT, ["--inventory"], inv_unconfirmed, ("R-INVENTORY-CONFIRMED",))
    add("inventory", "windows-http-platform", SCRIPT, ["--inventory"], inv_windows, ("R-INVENTORY-PLATFORM",))
    add("inventory", "replacement-service-manager", SCRIPT, ["--inventory"], inv_manager, ("R-INVENTORY-MANAGER",))
    add("inventory", "inapplicable-windows-install", SCRIPT, ["--inventory"], inv_inapplicable, ("R-INVENTORY-INAPPLICABLE",))
    add("inventory", "service-is-not-mcp-http", SCRIPT, ["--inventory"], inv_service, ("R-INVENTORY-SERVICE",))
    add("inventory", "client-missing-from-roster", SCRIPT, ["--inventory"], inv_missing, ("R-INVENTORY-ROSTER",))
    add("inventory", "duplicated-client-binding", SCRIPT, ["--inventory"], inv_duplicate, ("R-INVENTORY-ROSTER",))
    add("inventory", "binding-carries-a-token-field", SCRIPT, ["--inventory"], inv_extra_field, ("R-INVENTORY-SCHEMA",))
    add("quiesce", "old-service-still-running", SCRIPT, ["--quiesce"], q_running, ("R-QUIESCE-RUNNING",))
    add("quiesce", "old-service-auto-restartable", SCRIPT, ["--quiesce"], q_restartable, ("R-QUIESCE-RESTARTABLE",))
    add("quiesce", "unsettled-call-chain", SCRIPT, ["--quiesce"], q_chains, ("R-QUIESCE-CHAINS",))
    add("quiesce", "signoff-after-evaluation", SCRIPT, ["--quiesce"], q_signoff_late, ("R-QUIESCE-SIGNOFF",))
    add("quiesce", "signoff-before-phase-start", SCRIPT, ["--quiesce"], q_signoff_early, ("R-QUIESCE-SIGNOFF",))
    add("quiesce", "stop-overdue", SCRIPT, ["--quiesce"], q_stop_overdue, ("R-QUIESCE-BUDGET",))
    add("quiesce", "drain-timing-skipped", SCRIPT, ["--quiesce"], q_drain_skipped, ("R-QUIESCE-BUDGET",))
    add("quiesce", "unbounded-retries", SCRIPT, ["--quiesce"], q_retries, ("R-QUIESCE-RETRY",))
    add("quiesce", "quiesced-under-a-replacement-manager", SCRIPT, ["--quiesce"], q_manager, ("R-QUIESCE-MANAGER",))
    add("endpoint", "dynamic-reopen-reused-previous-upstream", SCRIPT, ["--endpoint"], e_previous_port, ("R-ENDPOINT-DYNAMIC-PORT",))
    add("endpoint", "fixed-port-is-not-the-approved-port", SCRIPT, ["--endpoint"], e_fixed_port, ("R-ENDPOINT-FIXED-PORT",))
    add("endpoint", "upstream-is-not-loopback", SCRIPT, ["--endpoint"], e_public_host, ("R-ENDPOINT-LOOPBACK",))
    add("endpoint", "proxy-backend-upstream-is-https", SCRIPT, ["--endpoint"], e_scheme, ("R-ENDPOINT-LOOPBACK",))
    add("endpoint", "proxy-frontend-is-not-https", SCRIPT, ["--endpoint"], e_frontend_http, ("R-ENDPOINT-LOOPBACK",))
    add("endpoint", "proxy-frontend-and-backend-are-not-loopback", SCRIPT, ["--endpoint"], e_non_loopback_both, ("R-ENDPOINT-LOOPBACK",))
    add("endpoint", "direct-client-declares-a-proxy-frontend", SCRIPT, ["--endpoint"], e_direct_frontend, ("R-ENDPOINT-LOOPBACK",))
    add("endpoint", "address-announced-before-rotation", SCRIPT, ["--endpoint"], e_announce, ("R-ENDPOINT-ANNOUNCE",))
    add("endpoint", "exclusive-protection-missing", SCRIPT, ["--endpoint"], e_exclusive, ("R-ENDPOINT-EXCLUSIVE",))
    add("endpoint", "original-file-state-not-verified", SCRIPT, ["--endpoint"], e_file_state, ("R-ENDPOINT-FILE-STATE",))
    add("endpoint", "direct-client-enabled-through-a-proxy", SCRIPT, ["--endpoint"], e_via, ("R-ENDPOINT-VIA",))
    add("endpoint", "direct-client-names-a-proxy", SCRIPT, ["--endpoint"], e_proxy, ("R-ENDPOINT-PROXY",))
    add("endpoint", "direct-client-recorded-a-proxy-reload", SCRIPT, ["--endpoint"], e_proxy_reload, ("R-ENDPOINT-BUDGET",))
    add("endpoint", "proxy-reload-skipped", SCRIPT, ["--endpoint"], e_proxy_skipped, ("R-ENDPOINT-BUDGET",))
    add("endpoint", "reopen-overdue", SCRIPT, ["--endpoint"], e_reopen_overdue, ("R-ENDPOINT-BUDGET",))
    add("endpoint", "endpoint-retries-over-budget", SCRIPT, ["--endpoint"], e_retries, ("R-ENDPOINT-RETRY",))
    add("rotation", "previous-generation-token-accepted", SCRIPT, ["--rotation"], r_accepted, ("R-ROTATION-ACCEPTANCE",))
    add("rotation", "rotation-control-is-not-the-isolation-regression", SCRIPT, ["--rotation"], r_control, ("R-ROTATION-CONTROL",))
    add("rotation", "token-not-rotated-before-announce", SCRIPT, ["--rotation"], r_order, ("R-ROTATION-ORDER",))
    add("rotation", "rotation-evidence-bound-to-another-client", SCRIPT, ["--rotation"], r_evidence, ("R-ROTATION-EVIDENCE",))
    add("rotation", "rotation-evidence-carries-a-bearer-token", SCRIPT, ["--rotation"], r_evidence_secret, ("R-ROTATION-EVIDENCE",))
    add("scope", "write-enabled-on-a-read-only-client", SCRIPT, ["--scope"], s_flipped, ("R-SCOPE-WRITE",))
    add("scope", "write-tool-in-a-read-only-tool-set", SCRIPT, ["--scope"], s_extra, ("R-SCOPE-PERMISSION",))
    add("scope", "read-tool-dropped", SCRIPT, ["--scope"], s_dropped, ("R-SCOPE-PERMISSION",))
    add("scope", "actor-is-not-the-original-client", SCRIPT, ["--scope"], s_actor, ("R-SCOPE-ACTOR",))
    add("call", "post-swap-result-does-not-match-the-frozen-record", SCRIPT, ["--call"], c_digest, ("R-CALL-RESULT",))
    add("call", "tool-does-not-match-the-frozen-record", SCRIPT, ["--call"], c_tool, ("R-CALL-TOOL",))
    add("call", "call-input-is-not-the-frozen-synthetic-input", SCRIPT, ["--call"], c_input, ("R-CALL-INPUT",))
    add("call", "tool-call-targeted-a-real-repository", SCRIPT, ["--call"], c_real_repo, ("R-CALL-REPO",))
    add("call", "post-swap-call-missing", SCRIPT, ["--call"], c_missing_phase, ("R-CALL-COVERAGE",))
    add("call", "client-response-overdue", SCRIPT, ["--call"], c_overdue, ("R-CALL-BUDGET",))
    add("call", "call-retries-over-budget", SCRIPT, ["--call"], c_retries, ("R-CALL-RETRY",))
    add("call", "call-record-is-null", SCRIPT, ["--call"], c_null_record, ("R-PLAN-SECTION",))
    add("receipts", "missing-handover-receipt", HUB, ["--receipts"], missing_receipt, ("R-RECEIPT-KEYS",))
    add("receipts", "missing-handover-receipt-blocks-the-mode", SCRIPT, ["--inventory"], missing_receipt, ("R-RECEIPT-KEYS",))
    add(
        "receipts",
        "public-write-with-an-invalid-handover-credential",
        SCRIPT,
        ["--call"],
        bad_credential,
        ("R-CREDENTIAL-VALID", "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE"),
    )
    add("receipts", "receipt-carries-a-token-field", HUB, ["--receipts"], receipt_secret, ("R-RECEIPT-SECRET",))
    add("private-fields", "rotation-record-token-under-inventory", SCRIPT, ["--inventory"], rotation_token, ("R-OBSERVATION-SECRET",), rebind=True)
    add("private-fields", "rotation-record-token-under-hub-receipts", HUB, ["--receipts"], rotation_token, ("R-OBSERVATION-SECRET",), rebind=True)
    add("private-fields", "rotation-record-token-under-rotation", SCRIPT, ["--rotation"], rotation_token, ("R-OBSERVATION-SECRET",), rebind=True)
    add("receipt-order", "quiescence-receipt-predates-the-stop-write-signoff", SCRIPT, ["--quiesce"], receipt_before_signoff, ("R-RECEIPT-FRESHNESS",))
    add("receipt-order", "hub-receipt-predates-the-stop-write-signoff", HUB, ["--receipts"], receipt_before_signoff, ("R-RECEIPT-FRESHNESS",))
    add(
        "receipt-order",
        "public-write-with-a-receipt-predating-the-signoff",
        SCRIPT,
        ["--quiesce"],
        receipt_before_signoff_with_public_write,
        ("R-RECEIPT-FRESHNESS", "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE"),
    )
    add("live", "metadata-alone-cannot-authorize-live-acceptance", SCRIPT, ["--inventory"], None, ("R-LIVE-VERIFIER-NOT-WIRED",), live=True)
    return cases


def _check(label: str, result: subprocess.CompletedProcess, expect: int, codes: Tuple[str, ...]) -> bool:
    output = result.stdout + result.stderr
    ok = result.returncode == expect and "Traceback" not in output
    missing = [code for code in codes if "[{0}]".format(code) not in output]
    if missing:
        ok = False
        print("  missing rule code(s): {0!r}".format(missing))
    print("{0} {1} exit={2} expected={3}".format("PASS" if ok else "FAIL", label, result.returncode, expect))
    if not ok:
        print(output)
    return ok


def _check_input_error(label: str, result: subprocess.CompletedProcess, expect: int, code: str) -> bool:
    output = result.stdout.decode("utf-8", "replace") + result.stderr.decode("utf-8", "replace")
    ok = result.returncode == expect and "Traceback" not in output and "INPUT ERROR [{0}]".format(code) in output
    print("{0} {1} exit={2} expected={3} code={4}".format("PASS" if ok else "FAIL", label, result.returncode, expect, code))
    if not ok:
        print(output)
    return ok


def workflow_cases() -> int:
    failures = 0
    total = 0
    base = build_plan()
    for mode in MODES:
        result = run_cli(SCRIPT, ["--{0}".format(mode)], base)
        total += 1
        if not _check("group={0} case=baseline-accepted".format(mode), result, 0, ()):
            failures += 1
    result = run_cli(HUB, ["--receipts"], base)
    total += 1
    if not _check("group=receipts case=baseline-accepted", result, 0, ()):
        failures += 1

    for case in workflow_case_list():
        plan = copy.deepcopy(base)
        if case.mutate is not None:
            case.mutate(plan)
        if case.rebind:
            bind_plan(plan)
        result = run_cli(case.script, case.argv, plan, live=case.live)
        total += 1
        if not _check("group={0} case={1}".format(case.group, case.name), result, case.expect, case.codes):
            failures += 1

    combined = combined_plan()
    for script, argv in (
        (HUB, ["--receipts"]),
        (HUB, ["--window"]),
        (HUB, ["--protocol-matrix"]),
        (SCRIPT, ["--inventory"]),
        (SCRIPT, ["--quiesce"]),
        (SCRIPT, ["--endpoint"]),
        (SCRIPT, ["--rotation"]),
        (SCRIPT, ["--scope"]),
        (SCRIPT, ["--call"]),
    ):
        result = run_cli(script, argv, combined)
        total += 1
        if not _check("group=combined case=baseline-accepted argv={0}".format(argv), result, 0, ()):
            failures += 1

    foreign = copy.deepcopy(combined)
    foreign["receipts"] = [
        record for record in foreign["receipts"] if record.get("key") != "sqr235:window:window-A:{0}".format(PHASE)
    ]
    result = run_cli(SCRIPT, ["--inventory"], foreign)
    total += 1
    if not _check("group=combined case=missing-foreign-receipt", result, 3, ("R-RECEIPT-KEYS",)):
        failures += 1

    for name, argv, plan, expect in (
        ("no-mode-selected", [], base, 2),
        ("missing-plan", ["--inventory"], None, 2),
        ("unreadable-plan", ["--inventory", "--plan", "/nonexistent/sqr458-plan.json"], None, 4),
        ("bad-plan-schema", ["--inventory"], {"schema": "wrong/1"}, 4),
    ):
        result = run_cli(SCRIPT, argv, plan)
        total += 1
        if not _check("group=cli case={0}".format(name), result, expect, ()):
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
        (
            "raw-deeply-nested-json",
            b'{"schema": "libra-sqr-trust-plan/1", "cards": ' + b"[" * 2000 + b"]" * 2000 + b"}",
            "INPUT-JSON",
        ),
    ):
        result = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--inventory", "--offline-replay", "--plan", "-"],
            input=payload,
            capture_output=True,
        )
        total += 1
        if not _check_input_error("group=cli case={0}".format(name), result, 4, code):
            failures += 1

    deep_signoff = signoff_nested_payload(base)
    for name, script, argv in (
        ("signoff-nested-array", SCRIPT, ["--inventory"]),
        ("signoff-nested-array", HUB, ["--receipts"]),
    ):
        result = subprocess.run(
            [sys.executable, "-B", str(script), *argv, "--offline-replay", "--plan", "-"],
            input=deep_signoff,
            capture_output=True,
        )
        total += 1
        if not _check_input_error(
            "group=input case={0} argv={1}".format(name, argv),
            result,
            4,
            "INPUT-JSON",
        ):
            failures += 1

    print("workflow-cases: {0}/{1} passed".format(total - failures, total))
    return 0 if failures == 0 else 1


class BaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixtures = load_card_fixtures()
        self.fixture = self.fixtures[CARD]
        self.plan = build_plan()

    def test_every_mode_accepts_the_valid_plan(self) -> None:
        for mode in MODES:
            report = http.evaluate_mode(mode, self.plan, self.fixtures, self.fixtures["SQR-235"], False)
            self.assertEqual(report.findings, [], mode)

    def test_hub_receipts_accept_the_valid_plan(self) -> None:
        report = hub.evaluate_mode("receipts", self.plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertEqual(report.findings, [])

    def test_zero_counts_are_metrics_not_assumptions(self) -> None:
        quiesce = http.evaluate_mode("quiesce", self.plan, self.fixtures, self.fixtures["SQR-235"], False)
        rotation = http.evaluate_mode("rotation", self.plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertEqual(quiesce.metrics["old_service_chains"], 0)
        self.assertEqual(rotation.metrics["previous_generation_acceptances"], 0)

    def test_embedded_contracts_agree(self) -> None:
        self.assertEqual(hub.sqr458_receipt_contract(), http.sqr458_receipt_contract())
        contract = http.sqr458_receipt_contract()
        self.assertEqual(sorted(contract["modes"]), sorted(self.fixture["receipt_subjects"]))
        self.assertEqual(sorted(contract["required_credentials"]), sorted(self.fixture["required_credentials"]))

    def test_roster_matches_sqr245_assignments(self) -> None:
        applicable, inapplicable, _platforms, problems = http.sqr245_roster()
        self.assertEqual(problems, [])
        observed = [(client["install"], client["id"]) for client in self.fixture["clients"]]
        self.assertEqual(sorted(observed), sorted(applicable))
        self.assertIn("ext-official-windows", inapplicable)
        self.assertNotIn(("ext-official-windows", "http-client-1"), applicable)

    def test_live_acceptance_is_refused(self) -> None:
        report = http.evaluate_mode("inventory", self.plan, self.fixtures, self.fixtures["SQR-235"], True)
        self.assertIn("R-LIVE-VERIFIER-NOT-WIRED", report.codes)

    def test_duplicate_clients_are_rejected(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["clients"] = broken["clients"] + [copy.deepcopy(broken["clients"][0])]
        fixtures = {CARD: broken, "SQR-235": self.fixtures["SQR-235"]}
        report = http.evaluate_mode("inventory", self.plan, fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-FIXTURE-CARD", report.codes)

    def test_windows_exclusion_is_mandatory(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["inapplicable_installs"] = [
            item for item in broken["inapplicable_installs"] if item["reason"] != "windows-http-unsupported"
        ]
        fixtures = {CARD: broken, "SQR-235": self.fixtures["SQR-235"]}
        report = http.evaluate_mode("inventory", self.plan, fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-FIXTURE-CARD", report.codes)

    def test_combined_plan_satisfies_the_hub_and_every_mode(self) -> None:
        plan = combined_plan()
        fixtures = load_card_fixtures()
        receipts = hub.evaluate_mode("receipts", plan, fixtures, fixtures["SQR-235"], False)
        self.assertEqual(receipts.findings, [])
        for mode in MODES:
            report = http.evaluate_mode(mode, plan, fixtures, fixtures["SQR-235"], False)
            self.assertEqual(report.findings, [], mode)

    def test_business_tool_is_a_registered_tool_with_independent_inputs(self) -> None:
        self.assertEqual(self.fixture["business_records"]["http-client-1"]["tool"], REGISTERED_BUSINESS_TOOL)
        self.assertEqual(self.fixture["business_records"]["http-client-2"]["tool"], REGISTERED_BUSINESS_TOOL)
        self.assertIn(REGISTERED_BUSINESS_TOOL, http.READ_ONLY_TOOLS)
        self.assertNotIn(UNREGISTERED_TOOL, http.READ_ONLY_TOOLS + http.WRITE_TOOLS)
        for client_id in ("http-client-1", "http-client-2"):
            self.assertEqual(self.fixture["business_records"][client_id], frozen_call(client_id))
            self.assertEqual(
                self.fixture["business_records"][client_id]["result_digest"],
                digest_of(CALL_PAYLOADS[client_id]),
            )

    def test_fixture_naming_an_unregistered_tool_fails_closed(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["business_records"]["http-client-1"]["tool"] = UNREGISTERED_TOOL
        fixtures = {CARD: broken, "SQR-235": self.fixtures["SQR-235"]}
        report = http.evaluate_mode("inventory", self.plan, fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-FIXTURE-CARD", report.codes)
        self.assertTrue(any("not a registered MCP tool" in finding for finding in report.findings))

    def test_plan_call_to_an_unregistered_tool_fails_closed(self) -> None:
        plan = copy.deepcopy(self.plan)
        record_of(plan, "call", "http-client-1", "pre-swap")["tool"] = UNREGISTERED_TOOL
        bind_plan(plan)
        report = http.evaluate_mode("call", plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-CALL-TOOL", report.codes)

    def test_checkpoint_show_with_empty_arguments_fails_closed(self) -> None:
        """A registered tool that requires ``checkpoint_id`` must not pass with ``{}``.

        The fixture business tool and the matching observations are both
        ``libra_checkpoint_show`` with empty arguments, and the bindings are
        recomputed, so agreement between the two sides is not acceptance.
        """
        mutated = copy.deepcopy(self.fixture)
        plan = copy.deepcopy(self.plan)
        for client_id in REPOS:
            mutated["business_records"][client_id]["tool"] = "libra_checkpoint_show"
            mutated["business_records"][client_id]["input"] = {}
            for phase in ("pre-swap", "post-swap"):
                record = record_of(plan, "call", client_id, phase)
                record["tool"] = "libra_checkpoint_show"
                record["input"] = {}
        problems = http.validate_card_fixture(mutated)
        self.assertTrue(any("libra_status" in problem for problem in problems))
        fixtures = accept_mutated_fixture(plan, mutated)
        report = http.evaluate_mode("call", plan, fixtures, fixtures["SQR-235"], False)
        self.assertFalse(report.ok)
        self.assertIn("R-FIXTURE-CARD", report.codes)
        self.assertIn("R-CALL-TOOL", report.codes)
        self.assertTrue(any("frozen business tool" in finding for finding in report.findings))

    def test_server_actors_with_leading_punctuation_pass_scope(self) -> None:
        for actor in ("_svc", ".svc", "-svc"):
            with self.subTest(actor=actor):
                mutated = copy.deepcopy(self.fixture)
                plan = copy.deepcopy(self.plan)
                for client_id in REPOS:
                    mutated["actor_authorization"][client_id]["actor"] = actor
                    record_of(plan, "scope", client_id)["actor"] = actor
                self.assertEqual(http.validate_card_fixture(mutated), [])
                self.assertIsNotNone(http.ACTOR_RE.fullmatch(actor))
                fixtures = accept_mutated_fixture(plan, mutated)
                report = http.evaluate_mode("scope", plan, fixtures, fixtures["SQR-235"], False)
                self.assertEqual(report.findings, [], actor)

    def test_frozen_authorization_is_the_server_actor_model(self) -> None:
        for auth in self.fixture["actor_authorization"].values():
            self.assertEqual(sorted(auth), sorted(http.ACTOR_AUTH_KEYS))
            self.assertIs(auth["allow_write"], False)
            self.assertEqual(auth["read_tools"], list(READ_TOOLS))
            self.assertEqual(auth["write_tools"], [])

    def test_read_only_client_cannot_gain_write_tools(self) -> None:
        plan = copy.deepcopy(self.plan)
        scope = record_of(plan, "scope", "http-client-2")
        scope["allow_write"] = True
        scope["write_tools"] = list(http.WRITE_TOOLS)
        bind_plan(plan)
        report = http.evaluate_mode("scope", plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-SCOPE-WRITE", report.codes)

    def test_lost_read_tool_is_rejected(self) -> None:
        plan = copy.deepcopy(self.plan)
        record_of(plan, "scope", "http-client-1")["read_tools"].remove("libra_status")
        bind_plan(plan)
        report = http.evaluate_mode("scope", plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-SCOPE-PERMISSION", report.codes)

    def test_private_field_in_any_section_fails_closed_in_every_mode(self) -> None:
        for mutate in (
            lambda plan: record_of(plan, "rotation", "http-client-2").__setitem__("token", "synthetic-placeholder"),
            lambda plan: binding(plan, "http-client-1").__setitem__("token", "synthetic-placeholder"),
        ):
            plan = copy.deepcopy(self.plan)
            mutate(plan)
            bind_plan(plan)
            reports = [
                http.evaluate_mode(mode, plan, self.fixtures, self.fixtures["SQR-235"], False)
                for mode in MODES
            ]
            reports.append(hub.evaluate_mode("receipts", plan, self.fixtures, self.fixtures["SQR-235"], False))
            for report in reports:
                self.assertIn("R-OBSERVATION-SECRET", report.codes, report.mode)
                self.assertFalse(report.ok, report.mode)

    def test_receipt_predating_the_signoff_is_rejected_and_blocks_public_writes(self) -> None:
        plan = copy.deepcopy(self.plan)
        for receipt in plan["receipts"]:
            if receipt["key"] == "sqr458:quiesce:http-client-1:round-1":
                receipt["signed_at"] = "2026-12-28T12:00:00Z"
        plan["public_writes"] = [
            {"id": "release-upload", "step": "manual-swap", "exit": "signed-package", "kind": "release"}
        ]
        bind_plan(plan)
        for report in (
            http.evaluate_mode("quiesce", plan, self.fixtures, self.fixtures["SQR-235"], False),
            hub.evaluate_mode("receipts", plan, self.fixtures, self.fixtures["SQR-235"], False),
        ):
            self.assertIn("R-RECEIPT-FRESHNESS", report.codes)
            self.assertIn("R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE", report.codes)
            self.assertIs(report.metrics["receipts_ok"], False)

    def test_malformed_upstream_entries_fail_closed_without_traceback(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["endpoint_groups"][0]["approved_upstreams"] = [{"url": "http://127.0.0.1:49152"}]
        broken["endpoint_groups"][0]["previous_upstreams"].append(["http://127.0.0.1:49151"])
        problems = http.validate_card_fixture(broken)
        self.assertTrue(any("must be http loopback URLs" in problem for problem in problems))
        fixtures = {CARD: broken, "SQR-235": self.fixtures["SQR-235"]}
        report = http.evaluate_mode("endpoint", self.plan, fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-FIXTURE-CARD", report.codes)

    def test_explicit_policy_entry_must_equal_the_embedded_contract(self) -> None:
        embedded = copy.deepcopy(self.fixtures["SQR-235"])
        self.assertNotIn(CARD, embedded.get("card_receipt_contract", {}))
        exact = copy.deepcopy(embedded)
        exact["card_receipt_contract"][CARD] = copy.deepcopy(http.sqr458_receipt_contract())
        malformed = copy.deepcopy(embedded)
        malformed["card_receipt_contract"][CARD] = ["inventory"]
        divergent = copy.deepcopy(embedded)
        divergent["card_receipt_contract"][CARD] = copy.deepcopy(http.sqr458_receipt_contract())
        divergent["card_receipt_contract"][CARD]["modes"] = ["inventory"]
        self.assertEqual(http.contract_for(embedded, CARD), http.sqr458_receipt_contract())
        self.assertEqual(hub.contract_for(embedded, CARD), hub.sqr458_receipt_contract())
        self.assertEqual(http.contract_for(exact, CARD), http.sqr458_receipt_contract())
        self.assertEqual(hub.contract_for(exact, CARD), hub.sqr458_receipt_contract())
        for label, policy in (("malformed", malformed), ("divergent", divergent)):
            self.assertEqual(http.contract_for(policy, CARD), {}, label)
            self.assertEqual(hub.contract_for(policy, CARD), {}, label)
            for evaluator, mode in ((http, "inventory"), (hub, "receipts")):
                report = evaluator.evaluate_mode(mode, self.plan, self.fixtures, policy, False)
                self.assertIn("R-FIXTURE-SCHEMA", report.codes, label)
                self.assertFalse(report.ok, label)
        exact_report = http.evaluate_mode("inventory", self.plan, self.fixtures, exact, False)
        self.assertNotIn("R-FIXTURE-SCHEMA", exact_report.codes)
        self.assertNotIn("R-FIXTURE-MODES", exact_report.codes)

    def test_deeply_nested_json_is_a_controlled_input_error(self) -> None:
        nested = "[" * 2000 + "]" * 2000
        for module in (http, hub):
            with self.assertRaises(module.InputError) as caught:
                module.load_json_text('{{"cards": {0}}}'.format(nested), "trust plan", "<test>")
            self.assertEqual(caught.exception.code, "INPUT-JSON")

    def test_signoff_nested_array_is_rejected_before_canonical_encoding(self) -> None:
        """986 nested arrays decode, then must still be a controlled input error."""
        nested = "[" * 986 + "]" * 986
        text = '{{"signoff_at": {0}}}'.format(nested)
        for module in (http, hub):
            with self.assertRaises(module.InputError) as caught:
                module.load_json_text(text, "trust plan", "<test>")
            self.assertEqual(caught.exception.code, "INPUT-JSON")
        bounded = "[" * http.MAX_JSON_NESTING_DEPTH + "]" * http.MAX_JSON_NESTING_DEPTH
        self.assertIsInstance(http.load_json_text(bounded, "value", "<test>"), list)
        over = "[" * (http.MAX_JSON_NESTING_DEPTH + 1) + "]" * (http.MAX_JSON_NESTING_DEPTH + 1)
        with self.assertRaises(http.InputError) as caught_over:
            http.load_json_text(over, "value", "<test>")
        self.assertEqual(caught_over.exception.code, "INPUT-JSON")

    def test_https_proxy_frontend_and_http_loopback_upstream_are_separate(self) -> None:
        proxy = next(group for group in self.fixture["endpoint_groups"] if group["via"] == "original-proxy")
        direct = next(group for group in self.fixture["endpoint_groups"] if group["via"] == "client")
        self.assertTrue(proxy["approved_frontends"])
        self.assertTrue(all(url.startswith("https://127.0.0.1:") for url in proxy["approved_frontends"]))
        self.assertTrue(all(url.startswith("http://127.0.0.1:") for url in proxy["approved_upstreams"] + proxy["previous_upstreams"]))
        self.assertIsNone(direct["approved_frontends"])
        self.assertTrue(all(url.startswith("http://127.0.0.1:") for url in direct["approved_upstreams"]))


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(prog="test_sqr458_mcp_http.py")
    parser.add_argument("--workflow-cases", action="store_true")
    args = parser.parse_args(argv)
    if args.workflow_cases:
        return workflow_cases()
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
