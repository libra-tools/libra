#!/usr/bin/env python3
"""SQR-235 trust deadline / transition path / receipt gate tests.

Plan Verification spelling:

    python3 -B tests/test_check_sqr235_trust.py                    # unit suite (unittest, no pytest needed)
    python3 -B tests/test_check_sqr235_trust.py --workflow-cases   # strict negative controls through the real CLIs

``--workflow-cases`` drives ``tests/check_sqr235_trust.py`` (``--window``,
``--protocol-matrix``, ``--receipts``) and ``tests/sqr235_install.py``
(``--manual``, ``--active``) as subprocesses against synthetic, in-memory
trust plans piped on stdin (``--plan -``).  No file is written anywhere: the
frozen fixtures are only read and every plan is generated in memory.  Every
negative control must be rejected with exit 3 (fail closed), no Python
traceback, and the rule-specific finding code(s) the control targets must be
present in the output.  The base plan is fully valid, so every case is a
single-fault mutation of a passing plan.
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
import sqr235_install as installer  # noqa: E402

HUB = TESTS / "check_sqr235_trust.py"
INSTALL = TESTS / "sqr235_install.py"
FIXTURE = TESTS / "fixtures" / "sqr235_trust.json"

PLAN_ID = "sqr-wave2-offline-plan"
PHASE = "round-1"
AS_OF = "2026-12-30T00:00:00Z"
PHASE_STARTED_AT = "2026-12-27T00:00:00Z"
SIGNED_AT = "2026-12-30T00:00:00Z"
EXPIRES_AT = "2027-01-05T00:00:00Z"
OBSERVER = "independent-observer-1"
EXECUTOR = "swap-executor-1"
ARTIFACT_BYTES = 41943040
ROUND2_PHASE = "round-2"
ROUND2_PREVIOUS = "round-1"
ROUND2_AS_OF = "2026-12-31T00:00:00Z"
ROUND2_PHASE_STARTED_AT = "2026-12-29T00:00:00Z"
ROUND2_COMPLETED_BEFORE = "2026-12-28T12:00:00Z"
ROUND2_SIGNED_AT = "2026-12-31T00:00:00Z"
ROUND2_EXPIRES_AT = "2027-01-05T00:00:00Z"
ROUND2_REVOKED_AT = "2026-12-29T12:00:00Z"
PREFIX_CARD = {
    "sqr235": "SQR-235",
    "sqr245": "SQR-245",
    "sqr451": "SQR-451",
    "sqr460": "SQR-460",
    "sqr458": "SQR-458",
}
CARD_PREFIX = {card: prefix for prefix, card in PREFIX_CARD.items()}
ALL_CARDS = ["SQR-235", "SQR-245", "SQR-451", "SQR-460"]


def digest_of(text: str) -> str:
    return "sha256:" + hashlib.sha256(text.encode("utf-8")).hexdigest()


PLAN_DIGEST = digest_of("sqr-wave2-offline-plan/plan")
ARTIFACT_DIGEST = digest_of("sqr-wave2-offline-plan/artifact")


def load_card_fixtures() -> Dict[str, Dict[str, Any]]:
    return {
        "SQR-235": json.loads(FIXTURE.read_text(encoding="utf-8")),
        "SQR-245": json.loads((TESTS / "fixtures" / "sqr245_upgrade.json").read_text(encoding="utf-8")),
        "SQR-451": json.loads((TESTS / "fixtures" / "sqr451_maintenance.json").read_text(encoding="utf-8")),
        "SQR-460": json.loads((TESTS / "fixtures" / "sqr460_stdio_hosts.json").read_text(encoding="utf-8")),
        "SQR-458": json.loads((TESTS / "fixtures" / "sqr458_mcp_http.json").read_text(encoding="utf-8")),
    }


def make_receipt(key: str, fixtures: Dict[str, Dict[str, Any]]) -> Dict[str, Any]:
    prefix, mode, subject, phase = key.split(":")
    card = PREFIX_CARD[prefix]
    return {
        "key": key,
        "card": card,
        "mode": mode,
        "subject": subject,
        "phase": phase,
        "observer_id": OBSERVER,
        "executor_id": EXECUTOR,
        "independent": True,
        "approved": True,
        "signed_at": SIGNED_AT,
        "expires_at": EXPIRES_AT,
        "evidence_ref": f"controlled://{prefix}/{mode}/{subject.lower()}",
        "zero_write": True,
        "bindings": {
            "plan_id": PLAN_ID,
            "plan_digest": PLAN_DIGEST,
            "artifact_digest": ARTIFACT_DIGEST,
            "observation_digest": digest_of(key),
            "policy_digest": hub.fixture_digest(fixtures[card]),
        },
        "provenance": {
            "authenticated": False,
            "authority": "offline-replay-harness",
            "signer_id": "offline-replay-signer",
            "signature_ref": digest_of(f"signature/{key}"),
            "synthetic": True,
        },
    }


def scaffold(
    cards: List[str],
    fixtures: Dict[str, Dict[str, Any]],
    phase: str = PHASE,
) -> Dict[str, Any]:
    keys: List[str] = []
    for card in cards:
        keys.extend(hub.expected_receipt_keys(fixtures[card], phase))
    credentials: List[Dict[str, Any]] = []
    for card in cards:
        prefix = CARD_PREFIX[card]
        for identifier in fixtures[card]["required_credentials"]:
            credentials.append(
                {
                    "id": identifier,
                    "valid": True,
                    "evidence_ref": f"controlled://{prefix}/cred/{identifier}",
                }
            )
    policy = fixtures["SQR-235"]
    exit_policy = policy["public_exit_policy"]
    steps = [
        {"step": step, "allowed_exits": list(exit_policy["allowed_exits"][step])}
        for step in exit_policy["required_steps"]
    ]
    observed = [
        {"step": step["step"], "exit": exit_name}
        for step in steps
        for exit_name in step["allowed_exits"]
    ]
    return {
        "schema": hub.PLAN_SCHEMA,
        "plan_id": PLAN_ID,
        "as_of": AS_OF,
        "phase": phase,
        "phase_started_at": PHASE_STARTED_AT,
        "synthetic": True,
        "previous_phase": None,
        "recalibration": None,
        "cards": list(cards),
        "credentials": credentials,
        "public_writes": [],
        "exit_table": {
            "authorization": {
                "authority_id": "independent-release-audit",
                "approval_id": "APR-EXIT-1",
                "policy_digest": hub.fixture_digest(policy),
            },
            "steps": steps,
        },
        "observed_exits": observed,
        "receipts": [make_receipt(key, fixtures) for key in keys],
        "bindings": {
            "plan_digest": PLAN_DIGEST,
            "artifact_digest": ARTIFACT_DIGEST,
            "observation_digests": {key: digest_of(key) for key in keys},
        },
        "revocations": [],
    }


def bind_plan(plan: Dict[str, Any]) -> Dict[str, Any]:
    """Write the digests recomputed over the ACTUAL content into the plan and its receipts."""
    fixtures = load_card_fixtures()
    prefix_to_card = {fixture["receipt_key_prefix"]: card for card, fixture in fixtures.items()}
    plan_digest = hub.plan_content_digest(plan)
    artifact_digest = hub.artifact_content_digest(plan)
    observation_digests: Dict[str, str] = {}
    for key in list(plan["bindings"]["observation_digests"]):
        prefix, mode, subject, phase = key.split(":")
        card = prefix_to_card[prefix]
        observation_digests[key] = hub.observation_content_digest(plan, key, card, mode, subject, phase)
    plan["bindings"]["plan_digest"] = plan_digest
    plan["bindings"]["artifact_digest"] = artifact_digest
    plan["bindings"]["observation_digests"] = observation_digests
    for receipt in plan["receipts"]:
        key = receipt["key"]
        receipt["bindings"]["plan_id"] = plan["plan_id"]
        receipt["bindings"]["plan_digest"] = plan_digest
        receipt["bindings"]["artifact_digest"] = artifact_digest
        receipt["bindings"]["observation_digest"] = observation_digests.get(key)
        receipt["bindings"]["policy_digest"] = hub.fixture_digest(fixtures[receipt["card"]])
    return plan


# --------------------------------------------------------------------------- #
# SQR-235 plan section
# --------------------------------------------------------------------------- #


def build_visa(generation: Dict[str, Any]) -> Dict[str, Any]:
    record: Dict[str, Any] = {
        "generation": generation["id"],
        "formats": list(generation.get("formats", [])),
        "channels": list(generation.get("channels", [])),
        "platforms": list(generation.get("platforms", [])),
        "checks": list(generation.get("checks", [])),
        "max_manifest_bytes": generation.get("max_manifest_bytes"),
        "max_artifact_bytes": generation.get("max_artifact_bytes"),
        "trust_deadline": generation.get("trust_deadline"),
        "native_applicable": generation.get("native_applicable"),
        "entered_stable": generation.get("entered_stable"),
        "usable": True,
        "source_proof": None,
        "alternative_entry": None,
        "explicit_direct_upgrade_approval": None,
        "upgrade_source": None,
    }
    if generation.get("native_applicable") is True and generation.get("entered_stable") is True:
        record["ran_target_program"] = True
    if generation.get("requires_explicit_direct_upgrade_approval") is True:
        record["explicit_direct_upgrade_approval"] = {
            "approved": True,
            "approval_id": f"APR-DU-{generation['id']}",
            "scope": list(generation.get("direct_upgrade_scope", [])),
        }
    if generation.get("native_applicable") is False:
        record["source_proof"] = {
            "verified": True,
            "observer_id": OBSERVER,
            "evidence_ref": f"controlled://sqr235/source/{generation['id']}",
        }
        record["alternative_entry"] = {
            "kind": generation.get("alternative_entry_kind"),
            "approval_id": f"APR-ALT-{generation['id']}",
            "trust_scope": ["stable", "signed-reinstall"],
        }
    return record


def build_attempt(case: Dict[str, Any], data: Dict[str, Any]) -> Dict[str, Any]:
    installer_id = case["installer"]
    approved = bool(case["approved"])
    changes = [dict(item) for item in case["expected_changes"]]
    targets = [item["target"] for item in changes]
    rule = next(
        (item for item in data["rejection_table"] if item.get("case") == case.get("rejection_case")),
        None,
    )
    reason = (rule or {}).get("must_include", ["rejected"])[0]

    argv = [installer_id]
    if installer_id == "install.sh":
        argv.append("--no-modify-path")
        if case["shell_integration_requested"] is False:
            argv.append("--no-shell-integration")
    else:
        argv.append("-NoModifyPath")

    attempt: Dict[str, Any] = {
        "case": case["id"],
        "approved": approved,
        "platform": case["platform"],
        "generation": "gen-0.30-signed",
        "originals_exclusion_verified_before_execution": True,
        "launch_verification": {
            "verified_before_install": True,
            "signature_verified_before_write": True,
            "program": "/usr/local/bin/libra",
            "argv": argv,
            "cwd": "/work/swap",
            "env": {"PATH": "/usr/bin", "HOME": "/tmp/home", "TMPDIR": "/tmp/tmp"},
        },
        "upgrade_mode_check": {
            "verified": True,
            "original_mode": "auto",
            "observed_reads": list(data["required_upgrade_mode_reads"]),
            "expected_writes": list(targets),
        },
        "protected_changes": changes,
        "originals": [
            {
                "path": item["path"],
                "digest_before": item["digest"],
                "digest_after": item["digest"],
                "excluded_from_writes": True,
            }
            for item in case["expected_originals"]
        ],
        "security_watermarks": {
            "before": {"signature_required": True, "min_key_epoch": 3, "manifest_floor": "0.30.0"},
            "after": {"signature_required": True, "min_key_epoch": 3, "manifest_floor": "0.30.0"},
        },
        "observed": {
            "outcome": case["expected_outcome"],
            "exit_code": case["expected_exit_code"],
            "output": (
                "install completed; the approved program was replaced"
                if approved
                else f"error: {reason} check failed; the install was refused and nothing was written"
            ),
            "writes": list(targets),
            "originals_touched": [],
            "config_store_touched": False,
            "shell_integration_written": bool(case["expected_shell_integration_written"]),
        },
    }
    if case["mode"] == "active":
        attempt["observed"]["script_path"] = installer_id
    if case["windows_forwarding"]:
        forwarding = next(
            item["forwarding"] for item in data["installers"] if item["id"] == installer_id
        )
        resolved = forwarding["expected_resolved_dir"]
        attempt["windows_forwarding"] = {
            "candidate_dirs": list(forwarding["authorized_dirs"]),
            "resolved_dir": resolved,
            "resolution_evidence": "controlled://sqr235/forwarding/resolved",
            "retry_count": 1,
            "writes": [f"{resolved}/{name}" for name in forwarding["expected_files"]] if approved else [],
            "original_target_verified": True,
        }
    return attempt


def build_original_generation_verifications(data: Dict[str, Any]) -> List[Dict[str, Any]]:
    """The frozen original-generation verifier rejection observations derived from the table."""
    rules = {item["case"]: item for item in data["rejection_table"]}
    records = []
    for row in data["rejection_applicability"]:
        if row["component"] != "original-generation-verifier":
            continue
        rule = rules[row["rejection_case"]]
        records.append(
            {
                "generation": row["generation"],
                "verifier": row["component"],
                "platform": row["platform"],
                "rejection_case": row["rejection_case"],
                "observed_reason": rule["must_include"][0],
                "zero_write": True,
                "evidence_ref": f"controlled://sqr235/original-generation/{row['rejection_case']}",
            }
        )
    return records


def card_section(data: Dict[str, Any], phase: str = PHASE) -> Dict[str, Any]:
    coverage = data["required_manifest_coverage"]
    observations = []
    for platform, channel, client, generation_id, installer_id in hub.required_execution_combinations(data):
        observations.append(
            {
                "platform": platform,
                "channel": channel,
                "client": client,
                "generation": generation_id,
                "installer": installer_id,
                "reachable": True,
                "ran_target_program": True,
                "artifact_bytes": ARTIFACT_BYTES,
            }
        )
    native_inapplicable = sum(1 for item in data["generations"] if item.get("native_applicable") is False)
    explicit_direct = sum(
        1
        for item in data["generations"]
        if item.get("native_applicable") is True
        and item.get("entered_stable") is True
        and item.get("requires_explicit_direct_upgrade_approval") is True
    )
    labels = []
    for generation in data["generations"]:
        target = generation.get("separate_from")
        if generation.get("entered_stable") is not True and isinstance(target, str):
            labels.append({"generation": generation["id"], "treated_as_stable": False})
            labels.append({"generation": target, "treated_as_stable": True})
    if phase == ROUND2_PHASE:
        window_id = "window-B"
        claimed_effective_start = "2026-12-29T06:00:00Z"
        first_observation_at = "2026-12-29T06:00:00Z"
        restart_at = "2026-12-29T12:00:00Z"
        continuous_at = "2026-12-30T18:00:00Z"
        recalibrated = True
        completed_before: Optional[str] = ROUND2_COMPLETED_BEFORE
    else:
        window_id = "window-A"
        claimed_effective_start = "2026-12-28T00:00:00Z"
        first_observation_at = "2026-12-28T00:00:00Z"
        restart_at = "2026-12-28T06:00:00Z"
        continuous_at = "2026-12-29T12:00:00Z"
        recalibrated = False
        completed_before = None
    round_record: Dict[str, Any] = {
        "round": phase,
        "window": window_id,
        "claimed_effective_start": claimed_effective_start,
        "window_opened": True,
        "opened_for_generation": "gen-0.30-signed",
        "events": [
            {"kind": "first-observation", "at": first_observation_at, "round": phase},
            {"kind": "restart", "at": restart_at, "round": phase},
            {
                "kind": "continuous-full-window",
                "at": continuous_at,
                "round": phase,
                "duration_seconds": 86400,
            },
        ],
        "promotion_evidence": ["first-observation"],
        "transitional_artifact": {
            "verified": True,
            "approval_id": "APR-T1",
            "evidence_ref": "controlled://sqr235/transitional",
        },
        "compat_path": {"approved": True, "approval_id": "APR-C1"},
        "recalibrated": recalibrated,
    }
    if completed_before is not None:
        round_record["completed_before"] = completed_before
    return {
        "windows": {"rounds": [round_record]},
        "protocol_matrix": {
            "self_reported_version_used_for_acceptance": False,
            "visa": [build_visa(generation) for generation in data["generations"]],
            "actual_manifest": {
                "format": "manifest-v1",
                "bytes": 1048576,
                "channels": list(coverage["channels"]),
                "entries": [
                    {"platform": platform, "artifact_bytes": ARTIFACT_BYTES}
                    for platform in coverage["platforms"]
                ],
            },
            "execution_observations": observations,
            "group_denominators": {
                "native-applicable": sum(1 for item in observations if item["client"] == "native"),
                "native-inapplicable": native_inapplicable,
                "script-installer": sum(1 for item in observations if item["client"] == "script"),
                "explicit-direct-upgrade": explicit_direct,
            },
            "old_label_separation": {
                "source_conversion_executed_before_sqr74": True,
                "labels": labels,
            },
        },
        "install": {
            "attempts": [build_attempt(case, data) for case in data["install_cases"]],
            "original_generation_verifications": build_original_generation_verifications(data),
        },
    }


def build_plan() -> Dict[str, Any]:
    fixtures = load_card_fixtures()
    plan = scaffold(["SQR-235"], fixtures)
    plan["sqr235"] = card_section(fixtures["SQR-235"])
    return bind_plan(plan)


def combined_plan() -> Dict[str, Any]:
    """One SQR_TRUST_PLAN covering all four cards of this track."""
    import test_sqr245_upgrade as card245
    import test_sqr451_maintenance as card451
    import test_sqr460_stdio_hosts as card460

    fixtures = load_card_fixtures()
    plan = scaffold(ALL_CARDS, fixtures)
    plan["sqr235"] = card_section(fixtures["SQR-235"])
    plan["sqr245"] = card245.card_section(fixtures["SQR-245"])
    plan["sqr451"] = card451.card_section(fixtures["SQR-451"])
    plan["sqr460"] = card460.card_section(fixtures["SQR-460"])
    return bind_plan(plan)


def round2_plan() -> Dict[str, Any]:
    """A fully valid Round 2 combined plan: predecessor, complete revocations, recalibration."""
    import test_sqr245_upgrade as card245
    import test_sqr451_maintenance as card451
    import test_sqr460_stdio_hosts as card460

    fixtures = load_card_fixtures()
    plan = scaffold(ALL_CARDS, fixtures, phase=ROUND2_PHASE)
    plan["as_of"] = ROUND2_AS_OF
    plan["phase_started_at"] = ROUND2_PHASE_STARTED_AT
    plan["previous_phase"] = ROUND2_PREVIOUS
    plan["recalibration"] = {
        "previous_phase": ROUND2_PREVIOUS,
        "recalibrated": True,
        "completed_before": ROUND2_COMPLETED_BEFORE,
        "approval_id": "APR-RECAL-1",
    }
    revocations: List[Dict[str, Any]] = []
    for card in ALL_CARDS:
        prefix = CARD_PREFIX[card]
        for key in hub.expected_receipt_keys(fixtures[card], ROUND2_PREVIOUS):
            revocations.append(
                {
                    "key": key,
                    "revoked_at": ROUND2_REVOKED_AT,
                    "reason": "superseded by the recalibrated round",
                    "authority_ref": f"controlled://{prefix}/revocation/round-1",
                }
            )
    plan["revocations"] = revocations
    for receipt in plan["receipts"]:
        receipt["signed_at"] = ROUND2_SIGNED_AT
        receipt["expires_at"] = ROUND2_EXPIRES_AT
    plan["sqr235"] = card_section(fixtures["SQR-235"], phase=ROUND2_PHASE)
    plan["sqr245"] = card245.card_section(fixtures["SQR-245"])
    plan["sqr451"] = card451.card_section(fixtures["SQR-451"])
    plan["sqr460"] = card460.card_section(fixtures["SQR-460"])
    return bind_plan(plan)


def attempt(plan: Dict[str, Any], case_id: str) -> Dict[str, Any]:
    for entry in plan["sqr235"]["install"]["attempts"]:
        if entry.get("case") == case_id:
            return entry
    raise KeyError(case_id)


def visa(plan: Dict[str, Any], generation_id: str) -> Dict[str, Any]:
    for entry in plan["sqr235"]["protocol_matrix"]["visa"]:
        if entry.get("generation") == generation_id:
            return entry
    raise KeyError(generation_id)


def receipt_entry(plan: Dict[str, Any], key: str) -> Dict[str, Any]:
    for entry in plan["receipts"]:
        if entry.get("key") == key:
            return entry
    raise KeyError(key)


def observation(plan: Dict[str, Any], platform: str, client: str) -> Dict[str, Any]:
    for entry in plan["sqr235"]["protocol_matrix"]["execution_observations"]:
        if entry.get("platform") == platform and entry.get("client") == client:
            return entry
    raise KeyError((platform, client))


# --------------------------------------------------------------------------- #
# CLI helpers
# --------------------------------------------------------------------------- #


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


def run_cli_json(
    script: Path,
    argv: List[str],
    plan: Dict[str, Any],
    live: bool = False,
) -> subprocess.CompletedProcess:
    """Run one mode with ``--json`` so the machine-readable metrics can be asserted."""
    command = [
        sys.executable,
        "-B",
        str(script),
        *argv,
        "--live-acceptance" if live else "--offline-replay",
        "--json",
        "--plan",
        "-",
    ]
    return subprocess.run(command, input=json.dumps(plan), capture_output=True, text=True)


def run_cli_raw(script: Path, argv: List[str], payload: bytes, live: bool = False) -> subprocess.CompletedProcess:
    command = [
        sys.executable,
        "-B",
        str(script),
        *argv,
        "--live-acceptance" if live else "--offline-replay",
        "--plan",
        "-",
    ]
    return subprocess.run(command, input=payload, capture_output=True)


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
    json_metrics: Tuple[Tuple[str, Any], ...] = ()


def _metric_problems(metrics: Dict[str, Any], expected: Tuple[Tuple[str, Any], ...]) -> List[str]:
    """Exact-identity metric assertions (never a truthiness or equality check)."""
    problems: List[str] = []
    for key, value in expected:
        if metrics.get(key) is not value:
            problems.append(f"metric {key}={metrics.get(key)!r} is not {value!r}")
    return problems


def _drop_receipt(plan: Dict[str, Any], key: str) -> None:
    plan["receipts"] = [entry for entry in plan["receipts"] if entry.get("key") != key]


FORBIDDEN_ADVICE = [
    "clear the directory settings",
    "pin the old version",
    "re-run the download pipeline",
    "unverified fallback",
    "just retry",
    "清空目录设置",
    "固定旧版本",
    "重跑下载管道",
    "未验签回退",
]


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
        json_metrics: Tuple[Tuple[str, Any], ...] = (),
    ) -> None:
        cases.append(
            Case(group, name, script, argv, mutate, expect, codes, live, rebind, json_metrics)
        )

    # ---- --window ---------------------------------------------------------- #
    def w_start(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["claimed_effective_start"] = "2026-12-27T00:00:00Z"

    def w_no_restart(plan: Dict[str, Any]) -> None:
        record = plan["sqr235"]["windows"]["rounds"][0]
        record["events"] = [event for event in record["events"] if event["kind"] != "restart"]

    def w_bridge_restore(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["events"].append(
            {"kind": "bridge-restore", "at": "2026-12-29T00:00:00Z", "round": PHASE}
        )

    def w_revoked_switch_promotion(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["promotion_evidence"] = [
            "first-observation",
            "revoked-default-switch",
        ]

    def w_borrowed_stable(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["events"].append(
            {"kind": "borrowed-pre-revocation-stable", "at": "2026-12-29T00:00:00Z", "round": PHASE}
        )

    def w_short_window(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "continuous-full-window":
                event["duration_seconds"] = 3600

    def w_window_after_as_of(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "continuous-full-window":
                event["at"] = "2027-01-05T12:00:00Z"

    def w_future_restart(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "restart":
                event["at"] = "2027-01-05T06:00:00Z"

    def w_restart_before_start(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "restart":
                event["at"] = "2026-12-27T06:00:00Z"

    def w_continuous_misses_restart(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "continuous-full-window":
                event["at"] = "2026-12-28T07:00:00Z"
                event["duration_seconds"] = 86400

    def w_transitional(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["transitional_artifact"]["verified"] = False

    def w_compat(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["compat_path"]["approved"] = False

    def w_deadline(plan: Dict[str, Any]) -> None:
        plan["as_of"] = "2027-01-09T00:00:00Z"
        plan["sqr235"]["windows"]["rounds"][0]["opened_for_generation"] = "gen-0.22.49-native"

    def w_recalibrated_without_previous_phase(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["recalibrated"] = True

    def w_completed_before_without_recalibration(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["completed_before"] = "2026-12-29T00:00:00Z"

    def w_foreign_round(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["round"] = "round-9"

    def w_missing_round(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"] = []

    def w_unknown_window(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["window"] = "window-Z"

    def w_undeclared_round_field(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["revoked_receipt_keys"] = ["sqr235:window:window-A:round-0"]

    def w_undeclared_event_field(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["events"][0]["extra"] = "value"

    def w_oversized_duration(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "continuous-full-window":
                event["duration_seconds"] = 1000000000000

    def w_boundary_duration(plan: Dict[str, Any]) -> None:
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "continuous-full-window":
                event["duration_seconds"] = 108000

    def w_transitional_ref_stale_binding(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["transitional_artifact"][
            "evidence_ref"
        ] = "controlled://sqr235/transitional/other"

    def w_transitional_undeclared_field(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["transitional_artifact"]["shadow"] = True

    def w_compat_undeclared_field(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["compat_path"]["shadow"] = True

    add("window", "effective-start-not-backed-by-event", HUB, ["--window"], w_start, ("R-WINDOW-START",))
    add("window", "missing-restart-boundary", HUB, ["--window"], w_no_restart, ("R-WINDOW-BOUNDARY",))
    add("window", "bridge-restore-counted-as-repromotion", HUB, ["--window"], w_bridge_restore, ("R-WINDOW-FORBIDDEN-EVIDENCE",))
    add("window", "revoked-default-switch-as-promotion", HUB, ["--window"], w_revoked_switch_promotion, ("R-WINDOW-PROMOTION",))
    add("window", "borrowed-pre-revocation-stable", HUB, ["--window"], w_borrowed_stable, ("R-WINDOW-FORBIDDEN-EVIDENCE",))
    add("window", "continuous-window-too-short", HUB, ["--window"], w_short_window, ("R-WINDOW-CONTINUOUS",))
    add("window", "continuous-window-ends-after-as-of", HUB, ["--window"], w_window_after_as_of, ("R-WINDOW-CONTINUOUS",))
    add("window", "future-restart-event", HUB, ["--window"], w_future_restart, ("R-WINDOW-CHRONOLOGY",))
    add("window", "restart-before-the-effective-start", HUB, ["--window"], w_restart_before_start, ("R-WINDOW-CHRONOLOGY",))
    add("window", "continuous-window-misses-the-restart", HUB, ["--window"], w_continuous_misses_restart, ("R-WINDOW-CHRONOLOGY",))
    add("window", "transitional-artifact-unverified", HUB, ["--window"], w_transitional, ("R-WINDOW-TRANSITIONAL",))
    add("window", "compat-path-unapproved", HUB, ["--window"], w_compat, ("R-WINDOW-COMPAT",))
    add("window", "insufficient-trust-deadline", HUB, ["--window"], w_deadline, ("R-WINDOW-DEADLINE",))
    add("window", "recalibrated-without-a-previous-phase", HUB, ["--window"], w_recalibrated_without_previous_phase, ("R-WINDOW-RECALIBRATION",))
    add("window", "completed-before-without-recalibration", HUB, ["--window"], w_completed_before_without_recalibration, ("R-WINDOW-RECALIBRATION",))
    add("window", "round-not-a-frozen-phase", HUB, ["--window"], w_foreign_round, ("R-WINDOW-ROUND",))
    add("window", "no-round-record-for-the-phase", HUB, ["--window"], w_missing_round, ("R-WINDOW-ROUNDS",))
    add("window", "unknown-window-definition", HUB, ["--window"], w_unknown_window, ("R-WINDOW-DEFINITION",))
    add("window", "undeclared-round-field", HUB, ["--window"], w_undeclared_round_field, ("R-WINDOW-SCHEMA",))
    add("window", "undeclared-event-field", HUB, ["--window"], w_undeclared_event_field, ("R-WINDOW-EVENTS",))
    add(
        "window",
        "oversized-continuous-observation-duration",
        HUB,
        ["--window"],
        w_oversized_duration,
        ("R-WINDOW-CONTINUOUS",),
    )
    add(
        "window",
        "boundary-continuous-observation-duration",
        HUB,
        ["--window"],
        w_boundary_duration,
        (),
        expect=0,
        rebind=True,
    )
    add(
        "window",
        "transitional-artifact-ref-changed-with-stale-bindings",
        HUB,
        ["--window"],
        w_transitional_ref_stale_binding,
        ("R-PLAN-BINDINGS", "R-RECEIPT-BINDINGS"),
    )
    add(
        "window",
        "transitional-artifact-carries-an-undeclared-field",
        HUB,
        ["--window"],
        w_transitional_undeclared_field,
        ("R-WINDOW-TRANSITIONAL",),
    )
    add(
        "window",
        "compat-path-carries-an-undeclared-field",
        HUB,
        ["--window"],
        w_compat_undeclared_field,
        ("R-WINDOW-COMPAT",),
    )

    # ---- --protocol-matrix ------------------------------------------------- #
    def m_missing_generation(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["visa"] = [
            entry for entry in plan["sqr235"]["protocol_matrix"]["visa"] if entry["generation"] != "gen-source-build"
        ]

    def m_duplicate_generation(plan: Dict[str, Any]) -> None:
        entries = plan["sqr235"]["protocol_matrix"]["visa"]
        entries.append(copy.deepcopy(entries[0]))

    def m_deadline(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.30-signed")["trust_deadline"] = "2028-01-01T00:00:00Z"

    def m_cap(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.22.49-native")["max_artifact_bytes"] = 268435456

    def m_no_source_proof(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-homebrew")["source_proof"] = None

    def m_no_alternative(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-homebrew")["alternative_entry"] = None

    def m_wrong_alternative(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-source-build")["alternative_entry"]["kind"] = "generic-reinstall"

    def m_no_explicit_approval(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.22.49-native")["explicit_direct_upgrade_approval"] = None

    def m_wrong_scope(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.22.49-native")["explicit_direct_upgrade_approval"]["scope"] = ["beta"]

    def m_denominator(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["group_denominators"]["native-applicable"] = 3

    def m_unlisted_as_stable(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["old_label_separation"]["labels"][0]["treated_as_stable"] = True

    def m_self_reported(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["self_reported_version_used_for_acceptance"] = True

    def m_manifest_too_long(plan: Dict[str, Any]) -> None:
        for entry in plan["sqr235"]["protocol_matrix"]["actual_manifest"]["entries"]:
            entry["artifact_bytes"] = 200 * 1024 * 1024
        for entry in plan["sqr235"]["protocol_matrix"]["execution_observations"]:
            entry["artifact_bytes"] = 200 * 1024 * 1024

    def m_upgrade_source(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.30-signed")["upgrade_source"] = "gen-0.31.0-unlisted"

    def m_no_target_run(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.30-signed")["ran_target_program"] = False

    def m_channel_out_of_scope(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["actual_manifest"]["channels"] = ["nightly"]

    def m_missing_macos_arm64(plan: Dict[str, Any]) -> None:
        entries = plan["sqr235"]["protocol_matrix"]["actual_manifest"]["entries"]
        plan["sqr235"]["protocol_matrix"]["actual_manifest"]["entries"] = [
            entry for entry in entries if entry["platform"] != "macos-arm64"
        ]

    def m_missing_observation(plan: Dict[str, Any]) -> None:
        observations = plan["sqr235"]["protocol_matrix"]["execution_observations"]
        plan["sqr235"]["protocol_matrix"]["execution_observations"] = [
            entry for entry in observations if entry["platform"] != "windows-x86_64"
        ]

    def m_observation_not_run(plan: Dict[str, Any]) -> None:
        observation(plan, "linux-x86_64", "native")["ran_target_program"] = False

    def m_observation_unreachable(plan: Dict[str, Any]) -> None:
        observation(plan, "linux-x86_64", "script")["reachable"] = False

    def m_observation_artifact_mismatch(plan: Dict[str, Any]) -> None:
        observation(plan, "macos-x86_64", "native")["artifact_bytes"] = 1024

    def m_native_with_source_proof(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.30-signed")["source_proof"] = {
            "verified": True,
            "observer_id": OBSERVER,
            "evidence_ref": "controlled://sqr235/source/gen-0.30-signed",
        }

    def m_artifact_size_stale_binding(plan: Dict[str, Any]) -> None:
        for entry in plan["sqr235"]["protocol_matrix"]["actual_manifest"]["entries"]:
            if entry["platform"] == "linux-x86_64":
                entry["artifact_bytes"] = 83886080
        for entry in plan["sqr235"]["protocol_matrix"]["execution_observations"]:
            if entry["platform"] == "linux-x86_64":
                entry["artifact_bytes"] = 83886080

    def m_observation_stale_binding(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["execution_observations"][0]["reachable"] = False

    def m_source_proof_undeclared_field(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-homebrew")["source_proof"]["shadow"] = True

    def m_alternative_undeclared_field(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-homebrew")["alternative_entry"]["shadow"] = True

    def m_direct_approval_undeclared_field(plan: Dict[str, Any]) -> None:
        visa(plan, "gen-0.22.49-native")["explicit_direct_upgrade_approval"]["shadow"] = True

    add("protocol-matrix", "visa-missing-a-generation", HUB, ["--protocol-matrix"], m_missing_generation, ("R-VISA-COVERAGE",))
    add("protocol-matrix", "visa-duplicated-generation", HUB, ["--protocol-matrix"], m_duplicate_generation, ("R-VISA-COVERAGE",))
    add("protocol-matrix", "visa-deadline-differs-from-frozen", HUB, ["--protocol-matrix"], m_deadline, ("R-VISA-DEADLINE",))
    add("protocol-matrix", "visa-length-cap-inflated", HUB, ["--protocol-matrix"], m_cap, ("R-VISA-CAPABILITY",))
    add("protocol-matrix", "native-inapplicable-without-source-proof", HUB, ["--protocol-matrix"], m_no_source_proof, ("R-VISA-PROOF",))
    add("protocol-matrix", "native-inapplicable-without-alternative-entry", HUB, ["--protocol-matrix"], m_no_alternative, ("R-VISA-ALTERNATIVE",))
    add("protocol-matrix", "alternative-entry-kind-not-approved", HUB, ["--protocol-matrix"], m_wrong_alternative, ("R-VISA-ALTERNATIVE",))
    add("protocol-matrix", "missing-explicit-direct-upgrade-approval", HUB, ["--protocol-matrix"], m_no_explicit_approval, ("R-VISA-DIRECT-APPROVAL",))
    add("protocol-matrix", "explicit-direct-upgrade-scope-wrong", HUB, ["--protocol-matrix"], m_wrong_scope, ("R-VISA-DIRECT-APPROVAL",))
    add("protocol-matrix", "group-denominator-not-recomputed", HUB, ["--protocol-matrix"], m_denominator, ("R-DENOMINATOR",))
    add("protocol-matrix", "unlisted-label-treated-as-stable", HUB, ["--protocol-matrix"], m_unlisted_as_stable, ("R-LABEL-SEPARATION",))
    add("protocol-matrix", "self-reported-version-used-for-acceptance", HUB, ["--protocol-matrix"], m_self_reported, ("R-MATRIX-SELF-REPORTED",))
    add("protocol-matrix", "manifest-longer-than-the-frozen-cap", HUB, ["--protocol-matrix"], m_manifest_too_long, ("R-EXECUTION-UNREACHABLE",))
    add("protocol-matrix", "upgrade-source-is-a-never-stable-label", HUB, ["--protocol-matrix"], m_upgrade_source, ("R-VISA-UPGRADE-SOURCE",))
    add("protocol-matrix", "reachable-group-did-not-run-the-target", HUB, ["--protocol-matrix"], m_no_target_run, ("R-VISA-TARGET-RUN",))
    add("protocol-matrix", "manifest-channel-outside-approved-scope", HUB, ["--protocol-matrix"], m_channel_out_of_scope, ("R-MANIFEST-CHANNELS",))
    add("protocol-matrix", "manifest-missing-macos-arm64", HUB, ["--protocol-matrix"], m_missing_macos_arm64, ("R-MANIFEST-COVERAGE",))
    add("protocol-matrix", "execution-observation-coverage-incomplete", HUB, ["--protocol-matrix"], m_missing_observation, ("R-EXECUTION-COVERAGE",))
    add("protocol-matrix", "execution-combination-did-not-run", HUB, ["--protocol-matrix"], m_observation_not_run, ("R-EXECUTION-NOT-RUN",))
    add("protocol-matrix", "execution-combination-unreachable", HUB, ["--protocol-matrix"], m_observation_unreachable, ("R-EXECUTION-UNREACHABLE",))
    add("protocol-matrix", "execution-artifact-bytes-mismatch", HUB, ["--protocol-matrix"], m_observation_artifact_mismatch, ("R-EXECUTION-ARTIFACT",))
    add("protocol-matrix", "native-applicable-carries-source-proof", HUB, ["--protocol-matrix"], m_native_with_source_proof, ("R-VISA-PROOF",))
    add(
        "protocol-matrix",
        "artifact-size-changed-with-stale-bindings",
        HUB,
        ["--protocol-matrix"],
        m_artifact_size_stale_binding,
        ("R-PLAN-BINDINGS", "R-RECEIPT-BINDINGS"),
    )
    add(
        "protocol-matrix",
        "observation-changed-with-stale-bindings",
        HUB,
        ["--protocol-matrix"],
        m_observation_stale_binding,
        ("R-PLAN-OBSERVATION-DIGESTS",),
    )
    add(
        "protocol-matrix",
        "source-proof-carries-an-undeclared-field",
        HUB,
        ["--protocol-matrix"],
        m_source_proof_undeclared_field,
        ("R-VISA-PROOF",),
    )
    add(
        "protocol-matrix",
        "alternative-entry-carries-an-undeclared-field",
        HUB,
        ["--protocol-matrix"],
        m_alternative_undeclared_field,
        ("R-VISA-ALTERNATIVE",),
    )
    add(
        "protocol-matrix",
        "direct-upgrade-approval-carries-an-undeclared-field",
        HUB,
        ["--protocol-matrix"],
        m_direct_approval_undeclared_field,
        ("R-VISA-DIRECT-APPROVAL",),
    )

    # ---- --receipts ------------------------------------------------------- #
    def r_missing(plan: Dict[str, Any]) -> None:
        _drop_receipt(plan, f"sqr235:window:window-A:{PHASE}")

    def r_duplicate(plan: Dict[str, Any]) -> None:
        plan["receipts"].append(copy.deepcopy(receipt_entry(plan, f"sqr235:install:active-approve-linux:{PHASE}")))

    def r_extra(plan: Dict[str, Any]) -> None:
        plan["receipts"].append(make_receipt(f"sqr235:window:window-Z:{PHASE}", load_card_fixtures()))

    def r_stale_phase(plan: Dict[str, Any]) -> None:
        entry = receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")
        entry["phase"] = "round-0"
        entry["key"] = f"sqr235:window:window-A:round-0"

    def r_self_signed(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["executor_id"] = OBSERVER

    def r_not_independent(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["independent"] = False

    def r_not_approved(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["approved"] = False

    def r_bad_evidence(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["evidence_ref"] = "/Users/agent/host/settings.json"

    def r_private_evidence_component(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["evidence_ref"] = "controlled://users/agent/window"

    def r_short_digest_evidence(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["evidence_ref"] = "sha256:deadbeef"

    def r_secret_field(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["session_body"] = "user transcript"

    def r_secret_value(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["evidence_ref"] = "Bearer abcdefghijklmnop"

    def r_undeclared_receipt_field(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["extra"] = "value"

    def r_missing_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"] = [entry for entry in plan["credentials"] if entry["id"] != "install-script-policy"]

    def r_invalid_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"][0]["valid"] = False

    def r_unexpected_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"].append(
            {"id": "shadow-policy", "valid": True, "evidence_ref": "controlled://sqr235/cred/shadow"}
        )

    def r_public_write_without_receipt(plan: Dict[str, Any]) -> None:
        _drop_receipt(plan, f"sqr235:protocol-matrix:gen-homebrew:{PHASE}")
        plan["public_writes"] = [{"id": "release-upload", "kind": "release"}]

    def r_public_write_unauthorized_exit(plan: Dict[str, Any]) -> None:
        plan["public_writes"] = [
            {"id": "release-upload", "step": "website-deploy", "exit": "cdn", "kind": "release"}
        ]

    def r_exit_not_allowed(plan: Dict[str, Any]) -> None:
        plan["observed_exits"].append({"step": "window-open", "exit": "website-deploy"})

    def r_undeclared_card(plan: Dict[str, Any]) -> None:
        plan["receipts"].append(make_receipt("sqr460:launch:host-ide-main:round-1", load_card_fixtures()))

    def r_missing_plan_id(plan: Dict[str, Any]) -> None:
        del plan["plan_id"]

    def r_missing_plan_digest(plan: Dict[str, Any]) -> None:
        del plan["bindings"]["plan_digest"]

    def r_observation_digest_mismatch(plan: Dict[str, Any]) -> None:
        entry = receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")
        entry["bindings"]["observation_digest"] = digest_of("something-else")

    def r_policy_digest_mismatch(plan: Dict[str, Any]) -> None:
        entry = receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")
        entry["bindings"]["policy_digest"] = digest_of("not-the-fixture")

    def r_observation_digest_coverage(plan: Dict[str, Any]) -> None:
        plan["bindings"]["observation_digests"].pop(f"sqr235:install:manual-approve-linux:{PHASE}")

    def r_expired(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["expires_at"] = "2026-12-30T00:00:00Z"

    def r_signed_before_phase(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["signed_at"] = "2026-12-20T00:00:00Z"

    def r_validity_too_long(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["expires_at"] = "2027-06-01T00:00:00Z"

    def r_offline_claims_authentication(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["provenance"]["authenticated"] = True

    def r_offline_not_synthetic(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["provenance"]["synthetic"] = False

    def r_duplicate_card(plan: Dict[str, Any]) -> None:
        plan["cards"] = ["SQR-235", "SQR-235"]

    def r_unknown_card(plan: Dict[str, Any]) -> None:
        plan["cards"] = ["SQR-235", "SQR-999"]
        plan["sqr999"] = {}

    def r_missing_section(plan: Dict[str, Any]) -> None:
        del plan["sqr235"]

    def r_undeclared_plan_field(plan: Dict[str, Any]) -> None:
        plan["shadow"] = True

    def r_revocations_without_previous_phase(plan: Dict[str, Any]) -> None:
        plan["revocations"] = [
            {
                "key": f"sqr235:window:window-A:{PHASE}",
                "revoked_at": "2026-12-29T00:00:00Z",
                "reason": "superseded",
                "authority_ref": "controlled://sqr235/revocation/window-a",
            }
        ]

    def r_exit_authority(plan: Dict[str, Any]) -> None:
        plan["exit_table"]["authorization"]["authority_id"] = "shadow-board"

    def r_exit_policy_digest(plan: Dict[str, Any]) -> None:
        plan["exit_table"]["authorization"]["policy_digest"] = digest_of("not-the-policy")

    def r_exit_step_coverage(plan: Dict[str, Any]) -> None:
        plan["exit_table"]["steps"] = [plan["exit_table"]["steps"][0]]
        plan["observed_exits"] = [{"step": "window-open", "exit": "release-manifest"}]

    def r_empty_exit_table(plan: Dict[str, Any]) -> None:
        plan["exit_table"]["steps"] = []
        plan["observed_exits"] = []

    def r_credential_ref_line_break(plan: Dict[str, Any]) -> None:
        plan["credentials"][0]["evidence_ref"] = "controlled://sqr235/cred/bad\ncomponent"

    def r_receipt_ref_line_break(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")[
            "evidence_ref"
        ] = "controlled://sqr235/window/window-a\n"

    def r_receipt_ref_uppercase(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")[
            "evidence_ref"
        ] = "controlled://sqr235/window/Window-A"

    def r_declared_section_is_null(plan: Dict[str, Any]) -> None:
        plan["sqr235"] = None

    def r_undeclared_section_container(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["shadow"] = {}

    def r_compound_invalid_credential_evidence(plan: Dict[str, Any]) -> None:
        plan["credentials"][0]["evidence_ref"] = "controlled://sqr235/cred/bad\ncomponent"
        plan["public_writes"] = [
            {
                "id": "release-upload",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]

    add("receipts", "missing-required-receipt", HUB, ["--receipts"], r_missing, ("R-RECEIPT-KEYS",))
    add("receipts", "duplicated-receipt", HUB, ["--receipts"], r_duplicate, ("R-RECEIPT-KEYS",))
    add("receipts", "unexpected-receipt-key", HUB, ["--receipts"], r_extra, ("R-RECEIPT-UNEXPECTED-KEY",))
    add("receipts", "stale-round-receipt", HUB, ["--receipts"], r_stale_phase, ("R-RECEIPT-KEYS",))
    add("receipts", "observer-equals-executor", HUB, ["--receipts"], r_self_signed, ("R-RECEIPT-INDEPENDENCE",))
    add("receipts", "receipt-not-independent", HUB, ["--receipts"], r_not_independent, ("R-RECEIPT-INDEPENDENCE",))
    add("receipts", "receipt-not-approved", HUB, ["--receipts"], r_not_approved, ("R-RECEIPT-APPROVAL",))
    add("receipts", "receipt-evidence-not-redacted", HUB, ["--receipts"], r_bad_evidence, ("R-RECEIPT-EVIDENCE",))
    add("receipts", "receipt-evidence-private-component", HUB, ["--receipts"], r_private_evidence_component, ("R-RECEIPT-EVIDENCE",))
    add("receipts", "receipt-evidence-digest-too-short", HUB, ["--receipts"], r_short_digest_evidence, ("R-RECEIPT-EVIDENCE",))
    add("receipts", "receipt-carries-session-body", HUB, ["--receipts"], r_secret_field, ("R-RECEIPT-SECRET",))
    add("receipts", "receipt-carries-credential-value", HUB, ["--receipts"], r_secret_value, ("R-RECEIPT-SECRET",))
    add("receipts", "receipt-carries-an-undeclared-field", HUB, ["--receipts"], r_undeclared_receipt_field, ("R-RECEIPT-SCHEMA",))
    add("receipts", "missing-required-credential", HUB, ["--receipts"], r_missing_credential, ("R-CREDENTIAL-MISSING",))
    add("receipts", "invalid-required-credential", HUB, ["--receipts"], r_invalid_credential, ("R-CREDENTIAL-VALID",))
    add("receipts", "unexpected-credential", HUB, ["--receipts"], r_unexpected_credential, ("R-CREDENTIAL-UNEXPECTED",))
    add(
        "receipts",
        "public-write-without-receipt",
        HUB,
        ["--receipts"],
        r_public_write_without_receipt,
        (
            "R-RECEIPT-KEYS",
            "R-PUBLIC-WRITE-UNAUTHORIZED",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        ),
    )
    add(
        "receipts",
        "credential-evidence-component-with-a-line-break",
        HUB,
        ["--receipts"],
        r_credential_ref_line_break,
        ("R-CREDENTIAL-EVIDENCE",),
    )
    add(
        "receipts",
        "receipt-evidence-component-with-a-line-break",
        HUB,
        ["--receipts"],
        r_receipt_ref_line_break,
        ("R-RECEIPT-EVIDENCE",),
    )
    add(
        "receipts",
        "receipt-evidence-component-not-lowercase",
        HUB,
        ["--receipts"],
        r_receipt_ref_uppercase,
        ("R-RECEIPT-EVIDENCE",),
    )
    add(
        "receipts",
        "declared-card-section-is-null",
        HUB,
        ["--receipts"],
        r_declared_section_is_null,
        ("R-PLAN-SECTION",),
    )
    add(
        "receipts",
        "undeclared-card-section-container",
        HUB,
        ["--receipts"],
        r_undeclared_section_container,
        ("R-PLAN-SECTION",),
    )
    add(
        "receipts",
        "public-write-with-invalid-credential-evidence",
        HUB,
        ["--receipts"],
        r_compound_invalid_credential_evidence,
        (
            "R-CREDENTIAL-EVIDENCE",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        ),
        rebind=True,
        json_metrics=(("credentials_ok", False), ("receipts_ok", True)),
    )
    add("receipts", "public-write-outside-the-authorized-exit", HUB, ["--receipts"], r_public_write_unauthorized_exit, ("R-PUBLIC-WRITE-UNAUTHORIZED",))
    add("receipts", "public-exit-outside-signed-off-table", HUB, ["--receipts"], r_exit_not_allowed, ("R-EXIT-COVERAGE",))
    add("receipts", "receipt-for-undeclared-card", HUB, ["--receipts"], r_undeclared_card, ("R-RECEIPT-UNDECLARED-CARD",))
    add("receipts", "missing-plan-identifier", HUB, ["--receipts"], r_missing_plan_id, ("R-PLAN-ID",))
    add("receipts", "missing-plan-digest-binding", HUB, ["--receipts"], r_missing_plan_digest, ("R-PLAN-BINDINGS",))
    add("receipts", "mismatched-observation-digest", HUB, ["--receipts"], r_observation_digest_mismatch, ("R-RECEIPT-BINDINGS",))
    add("receipts", "mismatched-policy-digest", HUB, ["--receipts"], r_policy_digest_mismatch, ("R-RECEIPT-BINDINGS",))
    add("receipts", "observation-digest-coverage-incomplete", HUB, ["--receipts"], r_observation_digest_coverage, ("R-PLAN-OBSERVATION-DIGESTS",))
    add("receipts", "receipt-already-expired", HUB, ["--receipts"], r_expired, ("R-RECEIPT-EXPIRY",))
    add("receipts", "receipt-signed-before-the-phase-start", HUB, ["--receipts"], r_signed_before_phase, ("R-RECEIPT-FRESHNESS",))
    add("receipts", "receipt-validity-exceeds-the-frozen-maximum", HUB, ["--receipts"], r_validity_too_long, ("R-RECEIPT-EXPIRY",))
    add("receipts", "offline-receipt-claims-authentication", HUB, ["--receipts"], r_offline_claims_authentication, ("R-OFFLINE-PROVENANCE",))
    add("receipts", "offline-receipt-not-declared-synthetic", HUB, ["--receipts"], r_offline_not_synthetic, ("R-OFFLINE-PROVENANCE",))
    add("receipts", "duplicated-card-declaration", HUB, ["--receipts"], r_duplicate_card, ("R-PLAN-CARD-DUPLICATE",))
    add("receipts", "unknown-card-declaration", HUB, ["--receipts"], r_unknown_card, ("R-PLAN-UNKNOWN-CARD",))
    add("receipts", "declared-card-without-a-section", HUB, ["--receipts"], r_missing_section, ("R-PLAN-SECTION",))
    add("receipts", "undeclared-plan-field", HUB, ["--receipts"], r_undeclared_plan_field, ("R-PLAN-SCHEMA",))
    add("receipts", "revocations-without-a-previous-phase", HUB, ["--receipts"], r_revocations_without_previous_phase, ("R-REVOCATION-COVERAGE",))
    add("receipts", "exit-authority-not-approved", HUB, ["--receipts"], r_exit_authority, ("R-EXIT-AUTHORIZATION",))
    add("receipts", "exit-policy-digest-mismatch", HUB, ["--receipts"], r_exit_policy_digest, ("R-EXIT-AUTHORIZATION",))
    add("receipts", "exit-step-coverage-incomplete", HUB, ["--receipts"], r_exit_step_coverage, ("R-EXIT-STEPS",))
    add("receipts", "empty-exit-policy", HUB, ["--receipts"], r_empty_exit_table, ("R-EXIT-STEPS",))

    # ---- live acceptance must fail closed ---------------------------------- #
    add("live", "synthetic-fixture-may-not-satisfy-live-acceptance", HUB, ["--receipts"], None, ("R-LIVE-SYNTHETIC-FIXTURE",), live=True)
    add(
        "live",
        "non-synthetic-plan-still-fails-closed-on-synthetic-evidence",
        HUB,
        ["--receipts"],
        lambda plan: plan.__setitem__("synthetic", False),
        ("R-LIVE-SYNTHETIC-FIXTURE", "R-LIVE-SYNTHETIC-RECEIPT", "R-LIVE-PROVENANCE-UNAUTHENTICATED"),
        live=True,
    )
    add(
        "live",
        "unauthenticated-receipt-provenance",
        HUB,
        ["--receipts"],
        lambda plan: receipt_entry(plan, f"sqr235:window:window-A:{PHASE}")["provenance"].__setitem__("synthetic", False),
        ("R-LIVE-SYNTHETIC-RECEIPT", "R-LIVE-PROVENANCE-UNAUTHENTICATED"),
        live=True,
    )

    def live_metadata_only(plan: Dict[str, Any]) -> None:
        plan["synthetic"] = False
        for receipt in plan["receipts"]:
            receipt["provenance"]["authenticated"] = True
            receipt["provenance"]["synthetic"] = False
            receipt["provenance"]["authority"] = "independent-release-audit"
            receipt["provenance"]["signer_id"] = "release-control-signer"

    add(
        "live",
        "metadata-alone-cannot-authorize-live-acceptance",
        HUB,
        ["--receipts"],
        live_metadata_only,
        ("R-LIVE-VERIFIER-NOT-WIRED",),
        live=True,
    )

    # ---- --manual / --active ---------------------------------------------- #
    def i_launch_unverified(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["launch_verification"]["verified_before_install"] = False

    def i_signature_unverified(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["launch_verification"]["signature_verified_before_write"] = False

    def i_forbidden_env(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["launch_verification"]["env"]["LIBRA_SKIP_SIGNATURE"] = "1"

    def i_unapproved_switch(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["launch_verification"]["argv"].append("--force")

    def i_missing_change(plan: Dict[str, Any]) -> None:
        entry = attempt(plan, "manual-approve-linux")
        entry["protected_changes"] = [
            change for change in entry["protected_changes"] if change["kind"] != "temp-item"
        ]
        entry["upgrade_mode_check"]["expected_writes"] = [
            change["target"] for change in entry["protected_changes"]
        ]
        entry["observed"]["writes"] = [change["target"] for change in entry["protected_changes"]]

    def i_change_digest_mismatch(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["protected_changes"][0]["after"] = digest_of("tampered")

    def i_change_target_mismatch(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["protected_changes"][0]["target"] = "/opt/libra/bin/other"

    def i_rejected_writes(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-reject-signature-invalid-linux")["observed"]["writes"] = ["/opt/libra/bin/libra"]

    def i_missing_reason(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-reject-signature-invalid-linux")["observed"]["output"] = "error: install refused"

    def i_original_changed(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["originals"][0]["digest_after"] = digest_of("touched")

    def i_original_not_excluded(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["originals"][0]["excluded_from_writes"] = False

    def i_original_overlaps_change(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["originals"][0]["path"] = "/opt/libra/bin/libra"

    def i_approved_nonzero_exit(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["exit_code"] = 1

    def i_wrong_outcome(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["outcome"] = "rejected"

    def i_windows_dirs(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-windows")["windows_forwarding"]["candidate_dirs"] = ["C:/Program Files/Libra"]

    def i_windows_write_outside(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-windows")["windows_forwarding"]["writes"] = [
            "C:/Windows/System32/libra.cmd"
        ]

    def i_windows_rejected_writes(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-reject-length-cap-windows")["windows_forwarding"]["writes"] = [
            "C:/Program Files/Libra/libra.cmd"
        ]

    def i_windows_retry_budget(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-windows")["windows_forwarding"]["retry_count"] = 9

    def i_windows_resolution_evidence(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-windows")["windows_forwarding"]["resolution_evidence"] = "/Users/agent/notes"

    def i_windows_file_coverage(plan: Dict[str, Any]) -> None:
        entry = attempt(plan, "manual-approve-windows")
        entry["windows_forwarding"]["writes"] = entry["windows_forwarding"]["writes"][:1]

    def i_config_store(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["config_store_touched"] = True

    def i_shell_integration(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-no-shell-integration-linux")["observed"][
            "shell_integration_written"
        ] = True

    def i_rejected_shell_integration(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-reject-signature-invalid-linux")["observed"]["shell_integration_written"] = True

    def i_watermark(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["security_watermarks"]["after"]["min_key_epoch"] = 2

    def i_watermark_empty(plan: Dict[str, Any]) -> None:
        entry = attempt(plan, "manual-approve-linux")
        entry["security_watermarks"]["before"] = {}
        entry["security_watermarks"]["after"] = {}

    def _set_manifest_floor(plan: Dict[str, Any], before: str, after: str) -> None:
        entry = attempt(plan, "manual-approve-linux")
        entry["security_watermarks"]["before"]["manifest_floor"] = before
        entry["security_watermarks"]["after"]["manifest_floor"] = after

    def i_watermark_stable_to_beta(plan: Dict[str, Any]) -> None:
        _set_manifest_floor(plan, "0.30.0", "0.30.0-beta.1")

    def i_watermark_decreasing_beta(plan: Dict[str, Any]) -> None:
        _set_manifest_floor(plan, "0.30.0-beta.2", "0.30.0-beta.1")

    def i_watermark_beta_to_stable(plan: Dict[str, Any]) -> None:
        _set_manifest_floor(plan, "0.30.0-beta.1", "0.30.0")

    def i_watermark_type(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["security_watermarks"]["after"]["min_key_epoch"] = "3"

    def i_upgrade_mode(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["upgrade_mode_check"]["verified"] = False

    def i_missing_read(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["upgrade_mode_check"]["observed_reads"] = ["upgrade.mode"]

    def i_originals_exclusion(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["originals_exclusion_verified_before_execution"] = False

    def i_missing_attempt(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["attempts"] = [
            entry
            for entry in plan["sqr235"]["install"]["attempts"]
            if entry["case"] != "manual-reject-length-cap-windows"
        ]

    def i_missing_install_receipt(plan: Dict[str, Any]) -> None:
        _drop_receipt(plan, f"sqr235:install:manual-approve-linux:{PHASE}")

    def i_predicted_writes_differ(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["upgrade_mode_check"]["expected_writes"] = ["/opt/libra/tmp/other"]

    def i_undeclared_attempt_field(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["shadow"] = True

    def i_unknown_generation(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["generation"] = "gen-not-frozen"

    def a_suspended_script(plan: Dict[str, Any]) -> None:
        attempt(plan, "active-approve-linux")["observed"]["script_path"] = "install-legacy.sh"

    def a_missing_attempt(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["attempts"] = [
            entry
            for entry in plan["sqr235"]["install"]["attempts"]
            if entry["case"] != "active-reject-paused-macos-arm64"
        ]

    def a_config_store(plan: Dict[str, Any]) -> None:
        attempt(plan, "active-refresh-macos-x86_64")["observed"]["config_store_touched"] = True

    def a_missing_forwarding(plan: Dict[str, Any]) -> None:
        del attempt(plan, "active-approve-windows")["windows_forwarding"]

    def a_script_path_mismatch(plan: Dict[str, Any]) -> None:
        attempt(plan, "active-approve-macos-arm64")["observed"]["script_path"] = "install.ps1"

    def i_exit_code_boolean(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["exit_code"] = False

    def i_exit_code_float(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["exit_code"] = 0.0

    def i_exit_code_null(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["exit_code"] = None

    def i_exit_code_string(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["observed"]["exit_code"] = "0"

    def i_semver_leading_zero(plan: Dict[str, Any]) -> None:
        entry = attempt(plan, "manual-approve-linux")
        entry["security_watermarks"]["before"]["manifest_floor"] = "00.030.00"
        entry["security_watermarks"]["after"]["manifest_floor"] = "00.030.00"

    def i_generation_substitution(plan: Dict[str, Any]) -> None:
        for entry in plan["sqr235"]["install"]["attempts"]:
            entry["generation"] = "gen-0.31.0-unlisted"

    def i_optout_with_shell_writes(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["launch_verification"]["argv"].append(
            "--no-shell-integration"
        )

    def i_missing_original_generation_verification(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["original_generation_verifications"].pop()

    def i_original_generation_stale_advice(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["original_generation_verifications"][0][
            "observed_reason"
        ] = "please clear the directory settings"

    def i_original_generation_wrote(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["original_generation_verifications"][0]["zero_write"] = False

    def i_original_generation_wrong_verifier(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["original_generation_verifications"][0][
            "verifier"
        ] = "shadow-verifier"

    add("install", "launch-environment-not-verified", INSTALL, ["--manual"], i_launch_unverified, ("R-LAUNCH-UNVERIFIED",))
    add("install", "signature-not-verified-before-write", INSTALL, ["--manual"], i_signature_unverified, ("R-LAUNCH-SIGNATURE",))
    add("install", "forbidden-env-override", INSTALL, ["--manual"], i_forbidden_env, ("R-LAUNCH-ENV",))
    add("install", "unapproved-installer-switch", INSTALL, ["--manual"], i_unapproved_switch, ("R-LAUNCH-ARGV",))
    add("install", "protected-change-set-incomplete", INSTALL, ["--manual"], i_missing_change, ("R-CHANGE-MULTISET",))
    add("install", "protected-change-digest-mismatch", INSTALL, ["--manual"], i_change_digest_mismatch, ("R-CHANGE-MULTISET",))
    add("install", "protected-change-target-mismatch", INSTALL, ["--manual"], i_change_target_mismatch, ("R-CHANGE-MULTISET",))
    add(
        "install",
        "rejected-attempt-wrote",
        INSTALL,
        ["--manual"],
        i_rejected_writes,
        ("R-WRITE-RECONCILIATION", "R-REJECTION-ZERO-WRITE"),
    )
    add("install", "rejected-attempt-without-frozen-reason", INSTALL, ["--manual"], i_missing_reason, ("R-REJECTION-REASON",))
    add("install", "original-digest-changed", INSTALL, ["--manual"], i_original_changed, ("R-ORIGINAL-CHANGED",))
    add("install", "original-not-excluded-from-writes", INSTALL, ["--manual"], i_original_not_excluded, ("R-ORIGINAL-EXCLUSION",))
    add("install", "preserved-original-overlaps-a-change-target", INSTALL, ["--manual"], i_original_overlaps_change, ("R-ORIGINAL-DISJOINT",))
    add("install", "approved-install-reported-a-failed-exit-code", INSTALL, ["--manual"], i_approved_nonzero_exit, ("R-OBSERVED-EXIT-CODE",))
    add("install", "observed-outcome-differs-from-frozen", INSTALL, ["--manual"], i_wrong_outcome, ("R-OBSERVED-OUTCOME",))
    add("install", "windows-candidate-directories-incomplete", INSTALL, ["--manual"], i_windows_dirs, ("R-FORWARDING-CANDIDATES",))
    add("install", "windows-forwarding-write-outside-candidates", INSTALL, ["--manual"], i_windows_write_outside, ("R-FORWARDING-CONTAINMENT",))
    add("install", "windows-rejected-attempt-wrote-forwarding", INSTALL, ["--manual"], i_windows_rejected_writes, ("R-FORWARDING-FILES",))
    add("install", "windows-forwarding-retry-out-of-budget", INSTALL, ["--manual"], i_windows_retry_budget, ("R-FORWARDING-RETRY",))
    add("install", "windows-forwarding-without-resolution-evidence", INSTALL, ["--manual"], i_windows_resolution_evidence, ("R-FORWARDING-RESOLUTION",))
    add("install", "windows-forwarding-file-coverage-incomplete", INSTALL, ["--manual"], i_windows_file_coverage, ("R-FORWARDING-FILES",))
    add("install", "approved-reinstall-touched-config-store", INSTALL, ["--manual"], i_config_store, ("R-CONFIG-STORE",))
    add("install", "shell-integration-written-despite-switch", INSTALL, ["--manual"], i_shell_integration, ("R-SHELL-INTEGRATION",))
    add(
        "install",
        "rejected-attempt-wrote-shell-integration",
        INSTALL,
        ["--manual"],
        i_rejected_shell_integration,
        ("R-SHELL-INTEGRATION", "R-REJECTION-ZERO-WRITE"),
    )
    add("install", "security-watermark-regressed", INSTALL, ["--manual"], i_watermark, ("R-WATERMARK-REGRESSION",))
    add("install", "empty-security-watermark-maps", INSTALL, ["--manual"], i_watermark_empty, ("R-WATERMARK-SCHEMA",))
    add("install", "security-watermark-wrong-type", INSTALL, ["--manual"], i_watermark_type, ("R-WATERMARK-TYPE",))
    add("install", "upgrade-mode-not-verified", INSTALL, ["--manual"], i_upgrade_mode, ("R-UPGRADE-MODE-UNVERIFIED",))
    add("install", "missing-original-generation-read", INSTALL, ["--manual"], i_missing_read, ("R-UPGRADE-MODE-READS",))
    add("install", "originals-exclusion-not-verified-before-execution", INSTALL, ["--manual"], i_originals_exclusion, ("R-ORIGINALS-EXCLUSION",))
    add("install", "manual-case-coverage-incomplete", INSTALL, ["--manual"], i_missing_attempt, ("R-ATTEMPT-COVERAGE",))
    add("install", "missing-install-receipt", INSTALL, ["--manual"], i_missing_install_receipt, ("R-RECEIPT-KEYS",))
    add("install", "predicted-writes-differ-from-observed", INSTALL, ["--manual"], i_predicted_writes_differ, ("R-WRITE-RECONCILIATION",))
    add("install", "attempt-carries-an-undeclared-field", INSTALL, ["--manual"], i_undeclared_attempt_field, ("R-ATTEMPT-SCHEMA",))
    add("install", "attempt-names-an-unknown-generation", INSTALL, ["--manual"], i_unknown_generation, ("R-ATTEMPT-GENERATION",))
    add("install", "active-suspended-legacy-script", INSTALL, ["--active"], a_suspended_script, ("R-ACTIVE-SCRIPT",))
    add("install", "active-case-coverage-incomplete", INSTALL, ["--active"], a_missing_attempt, ("R-ATTEMPT-COVERAGE",))
    add("install", "active-refresh-touched-config-store", INSTALL, ["--active"], a_config_store, ("R-CONFIG-STORE",))
    add("install", "active-windows-forwarding-missing", INSTALL, ["--active"], a_missing_forwarding, ("R-FORWARDING-SCHEMA",))
    add("install", "active-script-path-mismatch", INSTALL, ["--active"], a_script_path_mismatch, ("R-ACTIVE-SCRIPT",))
    add(
        "install",
        "approved-install-reported-a-boolean-exit-code",
        INSTALL,
        ["--manual"],
        i_exit_code_boolean,
        ("R-OBSERVED-EXIT-CODE",),
    )
    add(
        "install",
        "approved-install-reported-a-float-exit-code",
        INSTALL,
        ["--manual"],
        i_exit_code_float,
        ("R-OBSERVED-EXIT-CODE",),
    )
    add(
        "install",
        "approved-install-reported-a-null-exit-code",
        INSTALL,
        ["--manual"],
        i_exit_code_null,
        ("R-OBSERVED-EXIT-CODE",),
    )
    add(
        "install",
        "approved-install-reported-a-string-exit-code",
        INSTALL,
        ["--manual"],
        i_exit_code_string,
        ("R-OBSERVED-EXIT-CODE",),
    )
    add(
        "install",
        "security-watermark-with-a-leading-zero-version",
        INSTALL,
        ["--manual"],
        i_semver_leading_zero,
        ("R-WATERMARK-TYPE",),
    )
    # Round 5: the semver comparison key must preserve prerelease precedence, so a
    # stable release orders strictly above every beta of the same numeric release
    # and beta sequence numbers compare numerically.
    add(
        "install",
        "security-watermark-regressed-from-a-stable-release-to-its-beta",
        INSTALL,
        ["--manual"],
        i_watermark_stable_to_beta,
        ("R-WATERMARK-REGRESSION",),
        rebind=True,
    )
    add(
        "install",
        "security-watermark-regressed-between-beta-sequence-numbers",
        INSTALL,
        ["--manual"],
        i_watermark_decreasing_beta,
        ("R-WATERMARK-REGRESSION",),
        rebind=True,
    )
    add(
        "install",
        "security-watermark-advanced-from-a-beta-to-its-stable-release",
        INSTALL,
        ["--manual"],
        i_watermark_beta_to_stable,
        (),
        expect=0,
        rebind=True,
    )
    add(
        "install",
        "unlisted-generation-substitution-manual",
        INSTALL,
        ["--manual"],
        i_generation_substitution,
        ("R-ATTEMPT-GENERATION", "R-REJECTION-APPLICABILITY"),
    )
    add(
        "install",
        "unlisted-generation-substitution-active",
        INSTALL,
        ["--active"],
        i_generation_substitution,
        ("R-ATTEMPT-GENERATION", "R-REJECTION-APPLICABILITY"),
    )
    add(
        "install",
        "shell-integration-opt-out-with-shell-writes",
        INSTALL,
        ["--manual"],
        i_optout_with_shell_writes,
        ("R-LAUNCH-ARGV", "R-SHELL-INTEGRATION"),
    )
    add(
        "install",
        "original-generation-verification-missing",
        INSTALL,
        ["--manual"],
        i_missing_original_generation_verification,
        ("R-REJECTION-APPLICABILITY",),
    )
    add(
        "install",
        "original-generation-verification-repeats-stale-advice",
        INSTALL,
        ["--manual"],
        i_original_generation_stale_advice,
        ("R-REJECTION-STALE-ADVICE",),
    )
    add(
        "install",
        "original-generation-verification-wrote",
        INSTALL,
        ["--manual"],
        i_original_generation_wrote,
        ("R-REJECTION-ZERO-WRITE",),
    )
    add(
        "install",
        "original-generation-verification-names-an-unfrozen-verifier",
        INSTALL,
        ["--manual"],
        i_original_generation_wrong_verifier,
        ("R-ORIGINAL-GENERATION-SCHEMA", "R-REJECTION-APPLICABILITY"),
    )

    # ---- Round 4: strict replay context, generation coverage, closed schemas --- #
    def r_replay_context_phase_start(plan: Dict[str, Any]) -> None:
        plan["phase_started_at"] = "2026-01-01T00:00:00Z"

    def r_replay_context_historical_evaluation(plan: Dict[str, Any]) -> None:
        plan["as_of"] = "2026-01-03T00:00:00Z"
        for receipt in plan["receipts"]:
            receipt["signed_at"] = "2026-01-02T00:00:00Z"
            receipt["expires_at"] = "2026-01-04T00:00:00Z"

    def i_verifier_generation_removed(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["original_generation_verifications"] = [
            row
            for row in plan["sqr235"]["install"]["original_generation_verifications"]
            if row["generation"] != "gen-0.30-signed"
        ]

    def i_installer_reason_removed(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["install"]["attempts"] = [
            row
            for row in plan["sqr235"]["install"]["attempts"]
            if row["case"] != "manual-reject-unknown-channel-windows"
        ]

    def m_label_undeclared_field(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["old_label_separation"]["labels"][0]["approved"] = False

    def m_separation_undeclared_field(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["old_label_separation"]["shadow"] = True

    def m_denominator_boolean(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["protocol_matrix"]["group_denominators"]["explicit-direct-upgrade"] = True

    def m_denominator_float(plan: Dict[str, Any]) -> None:
        denominators = plan["sqr235"]["protocol_matrix"]["group_denominators"]
        for group in list(denominators):
            denominators[group] = float(denominators[group])

    def i_watermark_unicode_digit(plan: Dict[str, Any]) -> None:
        attempt(plan, "manual-approve-linux")["security_watermarks"]["after"][
            "manifest_floor"
        ] = "0.3\uff10.0"

    def r_incorrect_declared_artifact_digest(plan: Dict[str, Any]) -> None:
        wrong = digest_of("not-the-artifact")
        plan["bindings"]["artifact_digest"] = wrong
        for receipt in plan["receipts"]:
            receipt["bindings"]["artifact_digest"] = wrong
        plan["public_writes"] = [
            {
                "id": "release-upload",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]

    add(
        "receipts",
        "phase-start-is-not-the-frozen-replay-instant",
        HUB,
        ["--receipts"],
        r_replay_context_phase_start,
        ("R-REPLAY-CONTEXT",),
        rebind=True,
    )
    add(
        "receipts",
        "historical-evaluation-instant-outside-the-frozen-replay-context",
        HUB,
        ["--receipts"],
        r_replay_context_historical_evaluation,
        ("R-REPLAY-CONTEXT",),
        rebind=True,
    )
    add(
        "install",
        "applicable-verifier-generation-removed",
        INSTALL,
        ["--manual"],
        i_verifier_generation_removed,
        ("R-REJECTION-APPLICABILITY",),
        rebind=True,
    )
    add(
        "install",
        "installer-loses-an-applicable-rejection-reason",
        INSTALL,
        ["--manual"],
        i_installer_reason_removed,
        ("R-REJECTION-APPLICABILITY", "R-ATTEMPT-COVERAGE"),
        rebind=True,
    )
    add(
        "protocol-matrix",
        "old-label-observation-carries-an-undeclared-field",
        HUB,
        ["--protocol-matrix"],
        m_label_undeclared_field,
        ("R-LABEL-SEPARATION",),
        rebind=True,
    )
    add(
        "protocol-matrix",
        "old-label-separation-carries-an-undeclared-field",
        HUB,
        ["--protocol-matrix"],
        m_separation_undeclared_field,
        ("R-LABEL-SEPARATION",),
        rebind=True,
    )
    add(
        "protocol-matrix",
        "group-denominator-is-a-boolean",
        HUB,
        ["--protocol-matrix"],
        m_denominator_boolean,
        ("R-DENOMINATOR",),
        rebind=True,
    )
    add(
        "protocol-matrix",
        "group-denominator-is-a-float",
        HUB,
        ["--protocol-matrix"],
        m_denominator_float,
        ("R-DENOMINATOR",),
        rebind=True,
    )
    add(
        "install",
        "security-watermark-with-a-unicode-decimal-digit",
        INSTALL,
        ["--manual"],
        i_watermark_unicode_digit,
        ("R-WATERMARK-TYPE",),
        rebind=True,
    )
    add(
        "receipts",
        "incorrect-declared-artifact-digest-invalidates-the-receipt-status",
        HUB,
        ["--receipts"],
        r_incorrect_declared_artifact_digest,
        (
            "R-PLAN-BINDINGS",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        ),
        json_metrics=(("receipts_ok", False),),
    )

    for index, phrase in enumerate(FORBIDDEN_ADVICE):
        def make(phrase: str = phrase) -> Callable[[Dict[str, Any]], None]:
            def mutate(plan: Dict[str, Any]) -> None:
                entry = attempt(plan, "manual-reject-signature-invalid-linux")
                entry["observed"]["output"] += f"; please {phrase} now"

            return mutate

        add(
            "install",
            f"rejected-attempt-repeats-stale-advice-{index + 1}",
            INSTALL,
            ["--manual"],
            make(),
            ("R-REJECTION-STALE-ADVICE",),
        )
    return cases


def round2_case_list() -> List[Case]:
    """Round 2 retirement controls: predecessor, complete revocations and recalibration."""
    cases: List[Case] = []

    def add(
        name: str,
        argv: List[str],
        mutate: Optional[Callable[[Dict[str, Any]], None]],
        codes: Tuple[str, ...] = (),
        expect: int = 3,
        rebind: bool = False,
        json_metrics: Tuple[Tuple[str, Any], ...] = (),
    ) -> None:
        cases.append(
            Case("round-2", name, HUB, argv, mutate, expect, codes, False, rebind, json_metrics)
        )

    def no_predecessor(plan: Dict[str, Any]) -> None:
        plan["previous_phase"] = None
        plan["recalibration"] = None

    def no_revocations(plan: Dict[str, Any]) -> None:
        plan["revocations"] = []

    def partial_revocations(plan: Dict[str, Any]) -> None:
        plan["revocations"] = plan["revocations"][:-1]

    def no_recalibration(plan: Dict[str, Any]) -> None:
        plan["recalibration"] = None

    def unapproved_recalibration(plan: Dict[str, Any]) -> None:
        plan["recalibration"]["recalibrated"] = False

    def stale_completed_before(plan: Dict[str, Any]) -> None:
        plan["recalibration"]["completed_before"] = ROUND2_PHASE_STARTED_AT

    def stale_phase_start(plan: Dict[str, Any]) -> None:
        plan["phase_started_at"] = "2019-01-01T00:00:00Z"

    add(
        "round-2-without-a-declared-predecessor",
        ["--receipts"],
        no_predecessor,
        ("R-PHASE-PREDECESSOR", "R-RECALIBRATION"),
    )
    add("round-2-without-prior-round-revocations", ["--receipts"], no_revocations, ("R-REVOCATION-COVERAGE",))
    add(
        "round-2-with-incomplete-prior-round-revocations",
        ["--receipts"],
        partial_revocations,
        ("R-REVOCATION-COVERAGE",),
    )
    add("round-2-without-a-recalibration", ["--receipts"], no_recalibration, ("R-RECALIBRATION",))
    add(
        "round-2-with-an-unapproved-recalibration",
        ["--receipts"],
        unapproved_recalibration,
        ("R-RECALIBRATION",),
    )
    add(
        "round-2-with-a-recalibration-that-did-not-complete-the-prior-round",
        ["--receipts"],
        stale_completed_before,
        ("R-RECALIBRATION",),
    )
    add(
        "phase-start-outside-the-trusted-replay-context",
        ["--receipts"],
        stale_phase_start,
        ("R-REPLAY-CONTEXT",),
    )
    add("round-2-without-a-declared-predecessor-window", ["--window"], no_predecessor, ("R-PHASE-PREDECESSOR",))
    add("round-2-without-a-recalibration-window", ["--window"], no_recalibration, ("R-RECALIBRATION",))

    def pre_context_recalibration(plan: Dict[str, Any]) -> None:
        plan["recalibration"]["completed_before"] = "2019-01-01T00:00:00Z"
        plan["sqr235"]["windows"]["rounds"][0]["completed_before"] = "2019-01-01T00:00:00Z"

    def window_boundary_drift(plan: Dict[str, Any]) -> None:
        plan["sqr235"]["windows"]["rounds"][0]["completed_before"] = "2026-12-28T13:00:00Z"

    def missing_revocation_with_public_write(plan: Dict[str, Any]) -> None:
        plan["revocations"] = plan["revocations"][:-1]
        plan["public_writes"] = [
            {
                "id": "round2-release",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]

    add(
        "recalibration-completion-outside-the-predecessor-replay-interval",
        ["--receipts"],
        pre_context_recalibration,
        ("R-RECALIBRATION",),
        rebind=True,
    )
    add(
        "recalibration-completion-outside-the-predecessor-replay-interval-window",
        ["--window"],
        pre_context_recalibration,
        ("R-RECALIBRATION", "R-WINDOW-RECALIBRATION"),
        rebind=True,
    )
    add(
        "window-recalibration-boundary-not-reconciled-with-the-plan",
        ["--window"],
        window_boundary_drift,
        ("R-WINDOW-RECALIBRATION",),
        rebind=True,
    )
    add(
        "missing-prior-round-revocation-with-an-authorized-public-write",
        ["--receipts"],
        missing_revocation_with_public_write,
        (
            "R-REVOCATION-COVERAGE",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        ),
        rebind=True,
        json_metrics=(("receipts_ok", False), ("credentials_ok", True)),
    )
    return cases


COMBINED_BASELINES: Tuple[Tuple[str, Path, List[str]], ...] = (
    ("hub", HUB, ["--receipts"]),
    ("hub", HUB, ["--window"]),
    ("hub", HUB, ["--protocol-matrix"]),
    ("install", INSTALL, ["--manual"]),
    ("install", INSTALL, ["--active"]),
    ("sqr245", TESTS / "sqr245_upgrade.py", ["--external"]),
    ("sqr245", TESTS / "sqr245_upgrade.py", ["--beta-stable"]),
    ("sqr245", TESTS / "sqr245_upgrade.py", ["--locked"]),
    ("sqr245", TESTS / "sqr245_upgrade.py", ["--restore"]),
    ("sqr451", TESTS / "sqr451_maintenance.py", ["--inventory"]),
    ("sqr451", TESTS / "sqr451_maintenance.py", ["--quiesce"]),
    ("sqr451", TESTS / "sqr451_maintenance.py", ["--readonly"]),
    ("sqr451", TESTS / "sqr451_maintenance.py", ["--settings"]),
    ("sqr451", TESTS / "sqr451_maintenance.py", ["--trigger"]),
    ("sqr451", TESTS / "sqr451_maintenance.py", ["--recover"]),
    ("sqr460", TESTS / "sqr460_stdio_hosts.py", ["--launch"]),
    ("sqr460", TESTS / "sqr460_stdio_hosts.py", ["--drain"]),
    ("sqr460", TESTS / "sqr460_stdio_hosts.py", ["--negotiate"]),
    ("sqr460", TESTS / "sqr460_stdio_hosts.py", ["--read"]),
    ("sqr460", TESTS / "sqr460_stdio_hosts.py", ["--write"]),
    ("sqr460", TESTS / "sqr460_stdio_hosts.py", ["--restart"]),
)


# Every all-mode mutation must target a genuinely DIFFERENT card than the
# verifier under test, so a cross-card isolation regression can never be masked
# by a local rejection.
FOREIGN_MUTATIONS: Dict[str, Dict[str, str]] = {
    "hub": {
        "receipt": f"sqr460:restart:host-harness:{PHASE}",
        "credential": "scheduler-registry",
        "card": "SQR-451",
    },
    "install": {
        "receipt": f"sqr460:restart:host-harness:{PHASE}",
        "credential": "scheduler-registry",
        "card": "SQR-451",
    },
    "sqr245": {
        "receipt": f"sqr460:restart:host-harness:{PHASE}",
        "credential": "scheduler-registry",
        "card": "SQR-451",
    },
    "sqr451": {
        "receipt": f"sqr460:restart:host-harness:{PHASE}",
        "credential": "host-handoff-ledger",
        "card": "SQR-460",
    },
    "sqr460": {
        "receipt": f"sqr235:window:window-A:{PHASE}",
        "credential": "scheduler-registry",
        "card": "SQR-451",
    },
}
GROUP_CARD = {
    "hub": "SQR-235",
    "install": "SQR-235",
    "sqr245": "SQR-245",
    "sqr451": "SQR-451",
    "sqr460": "SQR-460",
}


def combined_case_list() -> List[Case]:
    cases: List[Case] = []

    def make_drop_foreign_receipt(group: str) -> Callable[[Dict[str, Any]], None]:
        key = FOREIGN_MUTATIONS[group]["receipt"]

        def mutate(plan: Dict[str, Any]) -> None:
            _drop_receipt(plan, key)

        return mutate

    def make_invalidate_foreign_credential(group: str) -> Callable[[Dict[str, Any]], None]:
        identifier = FOREIGN_MUTATIONS[group]["credential"]

        def mutate(plan: Dict[str, Any]) -> None:
            for entry in plan["credentials"]:
                if entry["id"] == identifier:
                    entry["valid"] = False

        return mutate

    def make_undeclare_card(group: str) -> Callable[[Dict[str, Any]], None]:
        card = FOREIGN_MUTATIONS[group]["card"]

        def mutate(plan: Dict[str, Any]) -> None:
            plan["cards"] = [item for item in plan["cards"] if item != card]

        return mutate

    def _compound_foreign_credential_evidence(plan: Dict[str, Any]) -> None:
        for entry in plan["credentials"]:
            if entry["id"] == "scheduler-registry":
                entry["evidence_ref"] = "controlled://sqr451/cred/bad\ncomponent"
        plan["public_writes"] = [
            {
                "id": "combined-release",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]

    for group, script, argv in COMBINED_BASELINES:
        foreign = FOREIGN_MUTATIONS[group]
        if foreign["card"] == GROUP_CARD[group]:
            raise AssertionError(f"{group}: the undeclared-card mutation targets its own card")
        cases.append(
            Case(
                "combined",
                f"missing-foreign-receipt-{group}-{argv[0].lstrip('-')}",
                script,
                argv,
                make_drop_foreign_receipt(group),
                3,
                ("R-RECEIPT-KEYS",),
            )
        )
        cases.append(
            Case(
                "combined",
                f"invalid-foreign-credential-{group}-{argv[0].lstrip('-')}",
                script,
                argv,
                make_invalidate_foreign_credential(group),
                3,
                ("R-CREDENTIAL-VALID",),
            )
        )
        cases.append(
            Case(
                "combined",
                f"undeclared-card-{group}-{argv[0].lstrip('-')}",
                script,
                argv,
                make_undeclare_card(group),
                3,
                ("R-RECEIPT-UNDECLARED-CARD", "R-PLAN-SECTION"),
            )
        )

    def c_undeclared_card(plan: Dict[str, Any]) -> None:
        plan["cards"] = [card for card in plan["cards"] if card != "SQR-451"]

    def c_foreign_credential(plan: Dict[str, Any]) -> None:
        for entry in plan["credentials"]:
            if entry["id"] == "scheduler-registry":
                entry["valid"] = False

    def c_public_write(plan: Dict[str, Any]) -> None:
        _drop_receipt(plan, f"sqr451:trigger:task-a:{PHASE}")
        plan["public_writes"] = [{"id": "combined-release", "kind": "release"}]

    cases.append(
        Case("combined", "receipt-for-an-undeclared-card", HUB, ["--receipts"], c_undeclared_card, 3, ("R-RECEIPT-UNDECLARED-CARD", "R-PLAN-SECTION"))
    )
    cases.append(Case("combined", "invalid-foreign-credential", HUB, ["--receipts"], c_foreign_credential, 3, ("R-CREDENTIAL-VALID",)))
    cases.append(
        Case(
            "combined",
            "public-write-without-receipt",
            HUB,
            ["--receipts"],
            c_public_write,
            3,
            (
                "R-RECEIPT-KEYS",
                "R-PUBLIC-WRITE-UNAUTHORIZED",
                "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
                "R-EXIT-WITH-INVALID-EVIDENCE",
            ),
        )
    )
    cases.append(
        Case(
            "combined",
            "public-write-with-invalid-foreign-credential-evidence",
            HUB,
            ["--receipts"],
            lambda plan: _compound_foreign_credential_evidence(plan),
            3,
            (
                "R-CREDENTIAL-EVIDENCE",
                "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
                "R-EXIT-WITH-INVALID-EVIDENCE",
            ),
            False,
            True,
            (("credentials_ok", False), ("receipts_ok", True)),
        )
    )
    cases.append(
        Case(
            "combined",
            "declared-card-section-is-null",
            HUB,
            ["--receipts"],
            lambda plan: plan.__setitem__("sqr460", None),
            3,
            ("R-PLAN-SECTION",),
        )
    )
    cases.append(
        Case(
            "combined",
            "locked-section-carries-an-undeclared-field",
            TESTS / "sqr245_upgrade.py",
            ["--locked"],
            lambda plan: plan["sqr245"]["locked"].__setitem__("shadow", True),
            3,
            ("R-PLAN-SECTION",),
        )
    )
    cases.append(
        Case(
            "combined",
            "locked-observation-records-are-null",
            HUB,
            ["--receipts"],
            lambda plan: plan["sqr245"]["locked"].__setitem__("records", None),
            3,
            ("R-PLAN-SECTION",),
            False,
            True,
        )
    )
    # Round 5: the shared structural contract must also establish the ELEMENT type
    # of every known observation-object list, so an absent (null) record can never
    # qualify a receipt that the dedicated locked evaluator rejects.
    cases.append(
        Case(
            "combined",
            "locked-observation-record-element-is-null",
            HUB,
            ["--receipts"],
            lambda plan: plan["sqr245"]["locked"]["records"].__setitem__(0, None),
            3,
            ("R-PLAN-SECTION",),
            False,
            True,
            (("receipts_ok", False), ("credentials_ok", True)),
        )
    )

    # Round 5: an invalid replay context, phase identity or provenance input must
    # invalidate the reported receipt status (and therefore emit both mandatory
    # zero-public-write diagnostics) while the credential status stays independent.
    def _authorized_public_write(plan: Dict[str, Any]) -> None:
        plan["public_writes"] = [
            {
                "id": "combined-release",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]

    for name, code, mutate in (
        ("evaluation-instant-is-null", "R-PLAN-AS-OF", lambda plan: plan.__setitem__("as_of", None)),
        (
            "phase-start-is-null",
            "R-PLAN-PHASE-START",
            lambda plan: plan.__setitem__("phase_started_at", None),
        ),
        ("synthetic-provenance-is-null", "R-PLAN-SYNTHETIC", lambda plan: plan.__setitem__("synthetic", None)),
        (
            "previous-phase-is-not-a-canonical-id",
            "R-PLAN-PREVIOUS-PHASE",
            lambda plan: plan.__setitem__("previous_phase", 42),
        ),
    ):
        def make(
            mutate: Callable[[Dict[str, Any]], None] = mutate,
        ) -> Callable[[Dict[str, Any]], None]:
            def apply(plan: Dict[str, Any]) -> None:
                mutate(plan)
                _authorized_public_write(plan)

            return apply

        cases.append(
            Case(
                "combined",
                f"invalid-replay-context-invalidates-the-receipt-status-{name}",
                HUB,
                ["--receipts"],
                make(),
                3,
                (
                    code,
                    "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
                    "R-EXIT-WITH-INVALID-EVIDENCE",
                ),
                False,
                True,
                (("receipts_ok", False), ("credentials_ok", True)),
            )
        )
    return cases


def _check(
    label: str,
    result: subprocess.CompletedProcess,
    expect: int,
    codes: Tuple[str, ...],
    json_metrics: Tuple[Tuple[str, Any], ...] = (),
) -> bool:
    output = result.stdout + result.stderr
    ok = result.returncode == expect and "Traceback" not in output
    missing = [code for code in codes if f"[{code}]" not in output]
    if missing:
        ok = False
        print(f"  missing rule code(s): {missing!r}")
    if json_metrics:
        try:
            payload = json.loads(result.stdout)
            problems = _metric_problems(payload["reports"][0]["metrics"], json_metrics)
        except (ValueError, KeyError, IndexError, TypeError) as exc:
            problems = [f"--json metrics are not readable: {exc!r}"]
        if problems:
            ok = False
            for problem in problems:
                print(f"  {problem}")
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
        ("window", HUB, ["--window"]),
        ("protocol-matrix", HUB, ["--protocol-matrix"]),
        ("receipts", HUB, ["--receipts"]),
        ("install", INSTALL, ["--manual"]),
        ("install", INSTALL, ["--active"]),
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
        result = (
            run_cli_json(case.script, case.argv, plan, live=case.live)
            if case.json_metrics
            else run_cli(case.script, case.argv, plan, live=case.live)
        )
        total += 1
        if not _check(
            f"group={case.group} case={case.name}", result, case.expect, case.codes, case.json_metrics
        ):
            failures += 1

    round2_base = round2_plan()
    for argv in (["--receipts"], ["--window"]):
        result = run_cli(HUB, argv, round2_base)
        total += 1
        if not _check(f"group=round-2 case=baseline-accepted argv={argv}", result, 0, ()):
            failures += 1
    for case in round2_case_list():
        plan = copy.deepcopy(round2_base)
        if case.mutate is not None:
            case.mutate(plan)
        if case.rebind:
            bind_plan(plan)
        result = (
            run_cli_json(case.script, case.argv, plan, live=case.live)
            if case.json_metrics
            else run_cli(case.script, case.argv, plan, live=case.live)
        )
        total += 1
        if not _check(
            f"group={case.group} case={case.name}", result, case.expect, case.codes, case.json_metrics
        ):
            failures += 1

    for name, script, argv, plan, expect in (
        ("no-mode-selected", HUB, [], base, 2),
        ("missing-plan", HUB, ["--window"], None, 2),
        ("unreadable-plan", HUB, ["--window", "--plan", "/nonexistent/sqr235-plan.json"], None, 4),
        ("bad-plan-schema", HUB, ["--window"], {"schema": "wrong/1"}, 4),
    ):
        result = run_cli(script, argv, plan)
        total += 1
        if not _check(f"group=cli case={name}", result, expect, ()):
            failures += 1

    for name, command, payload, expect, code in (
        ("empty-stdin-plan", ["--window", "--plan", "-"], b"", 4, "INPUT-JSON"),
        (
            "raw-duplicate-object-key",
            ["--window", "--plan", "-"],
            b'{"schema": "libra-sqr-trust-plan/1", "schema": "libra-sqr-trust-plan/1"}',
            4,
            "INPUT-DUPLICATE-KEY",
        ),
        (
            "raw-nonstandard-numeric-constant",
            ["--window", "--plan", "-"],
            b'{"schema": "libra-sqr-trust-plan/1", "as_of": NaN}',
            4,
            "INPUT-NONSTANDARD-CONSTANT",
        ),
        (
            "raw-invalid-utf8",
            ["--window", "--plan", "-"],
            b'{"schema": "libra-sqr-trust-plan/1", "plan_id": "\xff\xfe"}',
            4,
            "INPUT-UTF8",
        ),
        (
            "raw-deeply-nested-json",
            ["--window", "--plan", "-"],
            b'{"schema": "libra-sqr-trust-plan/1", "cards": ' + b"[" * 2000 + b"]" * 2000 + b"}",
            4,
            "INPUT-JSON",
        ),
    ):
        result = subprocess.run(
            [sys.executable, "-B", str(HUB), *command, "--offline-replay"],
            input=payload,
            capture_output=True,
        )
        total += 1
        if not _check_input_error(f"group=cli case={name}", result, expect, code):
            failures += 1

    import test_sqr458_mcp_http as card458

    deep_signoff = card458.signoff_nested_payload(card458.build_plan())
    for name, script, argv in (
        ("signoff-nested-array-inventory", card458.SCRIPT, ["--inventory"]),
        ("signoff-nested-array-receipts", HUB, ["--receipts"]),
    ):
        result = run_cli_raw(script, argv, deep_signoff)
        total += 1
        if not _check_input_error(f"group=cli case={name}", result, 4, "INPUT-JSON"):
            failures += 1

    malformed_offset = copy.deepcopy(base)
    malformed_offset["as_of"] = "2026-12-30T00:00:00+99:99"
    result = run_cli(HUB, ["--window"], malformed_offset)
    total += 1
    if not _check("group=cli case=malformed-timezone-offset", result, 3, ("R-PLAN-AS-OF",)):
        failures += 1

    malformed_install_offset = copy.deepcopy(base)
    malformed_install_offset["phase_started_at"] = "2026-12-27T00:00:00+75:00"
    result = run_cli(INSTALL, ["--manual"], malformed_install_offset)
    total += 1
    if not _check("group=cli case=malformed-install-timezone-offset", result, 3, ("R-PLAN-PHASE-START",)):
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
            [sys.executable, "-B", str(INSTALL), "--manual", "--offline-replay", "--plan", "-"],
            input=payload,
            capture_output=True,
        )
        total += 1
        if not _check_input_error(f"group=cli case=install-{name}", result, 4, code):
            failures += 1

    missing_acceptance = subprocess.run(
        [sys.executable, "-B", str(HUB), "--window", "--plan", "-"],
        input=json.dumps(base),
        capture_output=True,
        text=True,
    )
    total += 1
    if not _check("group=cli case=missing-acceptance-mode", missing_acceptance, 2, ()):
        failures += 1

    both_acceptance = subprocess.run(
        [sys.executable, "-B", str(HUB), "--window", "--offline-replay", "--live-acceptance", "--plan", "-"],
        input=json.dumps(base),
        capture_output=True,
        text=True,
    )
    total += 1
    if not _check("group=cli case=conflicting-acceptance-modes", both_acceptance, 2, ()):
        failures += 1

    combined = combined_plan()
    for group, script, argv in COMBINED_BASELINES:
        result = run_cli(script, argv, combined)
        total += 1
        if not _check(f"group=combined case=baseline-accepted argv={argv}", result, 0, ()):
            failures += 1

    for case in combined_case_list():
        plan = copy.deepcopy(combined)
        if case.mutate is not None:
            case.mutate(plan)
        if case.rebind:
            bind_plan(plan)
        result = (
            run_cli_json(case.script, case.argv, plan)
            if case.json_metrics
            else run_cli(case.script, case.argv, plan)
        )
        total += 1
        if not _check(
            f"group={case.group} case={case.name}", result, case.expect, case.codes, case.json_metrics
        ):
            failures += 1

    print(f"workflow-cases: {total - failures}/{total} passed")
    return 0 if failures == 0 else 1


# --------------------------------------------------------------------------- #
# Unit suite
# --------------------------------------------------------------------------- #


class BaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixtures = load_card_fixtures()
        self.fixture = self.fixtures["SQR-235"]
        self.plan = build_plan()

    def evaluate(self, mode: str, plan: Dict[str, Any], live: bool = False) -> Any:
        if mode in ("manual", "active"):
            return installer.evaluate_mode(mode, plan, self.fixtures, self.fixtures["SQR-235"], live)
        return hub.evaluate_mode(mode, plan, self.fixtures, self.fixtures["SQR-235"], live)

    def test_every_mode_accepts_the_valid_offline_plan(self) -> None:
        for mode in ("window", "protocol-matrix", "receipts", "manual", "active"):
            report = self.evaluate(mode, self.plan)
            self.assertEqual(report.findings, [], mode)

    def test_live_acceptance_fails_closed_on_the_synthetic_fixture(self) -> None:
        report = self.evaluate("receipts", self.plan, live=True)
        self.assertFalse(report.ok)
        self.assertIn("R-LIVE-SYNTHETIC-FIXTURE", report.codes)

    def test_live_acceptance_is_refused_without_a_provenance_verifier(self) -> None:
        """Metadata alone may never authorize live acceptance."""
        plan = copy.deepcopy(self.plan)
        plan["synthetic"] = False
        for receipt in plan["receipts"]:
            receipt["provenance"]["authenticated"] = True
            receipt["provenance"]["synthetic"] = False
            receipt["provenance"]["authority"] = "independent-release-audit"
            receipt["provenance"]["signer_id"] = "release-control-signer"
        for mode in ("window", "protocol-matrix", "receipts", "manual", "active"):
            report = self.evaluate(mode, plan, live=True)
            self.assertFalse(report.ok, mode)
            self.assertIn("R-LIVE-VERIFIER-NOT-WIRED", report.codes, mode)

    def test_recomputed_digests_follow_the_actual_content(self) -> None:
        plan = copy.deepcopy(self.plan)
        self.assertEqual(hub.plan_content_digest(plan), plan["bindings"]["plan_digest"])
        self.assertEqual(hub.artifact_content_digest(plan), plan["bindings"]["artifact_digest"])
        plan["sqr235"]["protocol_matrix"]["actual_manifest"]["entries"][0]["artifact_bytes"] += 1
        self.assertNotEqual(hub.artifact_content_digest(plan), plan["bindings"]["artifact_digest"])
        self.assertNotEqual(hub.plan_content_digest(plan), plan["bindings"]["plan_digest"])

    def test_observation_digest_is_not_derived_from_the_receipt_key_alone(self) -> None:
        key = f"sqr235:window:window-A:{PHASE}"
        before = hub.observation_content_digest(self.plan, key, "SQR-235", "window", "window-A", PHASE)
        plan = copy.deepcopy(self.plan)
        plan["sqr235"]["windows"]["rounds"][0]["events"][0]["at"] = "2026-12-28T01:00:00Z"
        after = hub.observation_content_digest(plan, key, "SQR-235", "window", "window-A", PHASE)
        self.assertNotEqual(before, after)

    def test_evidence_reference_schema(self) -> None:
        self.assertIsNone(hub.evidence_ref_problem("controlled://sqr235/window/window-a"))
        self.assertIsNone(hub.evidence_ref_problem(digest_of("x")))
        self.assertIsNotNone(hub.evidence_ref_problem("sha256:deadbeef"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://users/agent/window"))
        self.assertIsNotNone(hub.evidence_ref_problem("/Users/agent/host/settings.json"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235/window/window-A"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235/window/window-a\n"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235/window/win\x00dow-a"))
        self.assertIsNotNone(hub.evidence_ref_problem("sha256:" + "a" * 64 + "\n"))

    def test_strict_semver_rejects_leading_zeroes(self) -> None:
        self.assertEqual(hub.semver_tuple("0.30.0"), (0, 30, 0, 1, 0))
        self.assertIsNone(hub.semver_tuple("00.030.00"))
        self.assertIsNone(hub.semver_tuple("0.30.0\n"))
        self.assertIsNone(hub.semver_tuple(" 0.30.0"))

    def test_semver_key_preserves_prerelease_precedence(self) -> None:
        """A stable release must order strictly above every beta of the same release."""
        stable = hub.semver_tuple("0.30.0")
        beta1 = hub.semver_tuple("0.30.0-beta.1")
        beta2 = hub.semver_tuple("0.30.0-beta.2")
        self.assertEqual(stable, (0, 30, 0, 1, 0))
        self.assertEqual(beta1, (0, 30, 0, 0, 1))
        self.assertEqual(beta2, (0, 30, 0, 0, 2))
        self.assertLess(beta1, beta2)
        self.assertLess(beta2, stable)
        # The comparison key must never collapse a stable release and its betas.
        self.assertNotEqual(stable, beta1)
        self.assertNotEqual(stable, beta2)
        # A beta sequence number is compared numerically, not textually.
        self.assertLess(hub.semver_tuple("0.30.0-beta.2"), hub.semver_tuple("0.30.0-beta.10"))
        # The strict grammar is unchanged.
        self.assertIsNone(hub.semver_tuple("0.30.0-beta"))
        self.assertIsNone(hub.semver_tuple("0.30.0-beta."))
        self.assertIsNone(hub.semver_tuple("0.30.0-beta.01"))
        self.assertIsNone(hub.semver_tuple("0.30.0-rc.1"))

    def test_oversized_continuous_duration_is_a_controlled_rejection(self) -> None:
        plan = copy.deepcopy(self.plan)
        for event in plan["sqr235"]["windows"]["rounds"][0]["events"]:
            if event["kind"] == "continuous-full-window":
                event["duration_seconds"] = 1000000000000
        report = self.evaluate("window", bind_plan(plan))
        self.assertFalse(report.ok)
        self.assertIn("R-WINDOW-CONTINUOUS", report.codes)

    def test_receipt_keys_cover_every_frozen_subject_of_the_phase(self) -> None:
        keys = hub.expected_receipt_keys(self.fixture, PHASE)
        self.assertEqual(len(keys), len(set(keys)))
        self.assertIn(f"sqr235:window:window-A:{PHASE}", keys)
        self.assertNotIn(f"sqr235:window:window-B:{PHASE}", keys)

    def test_fixture_digest_is_deterministic(self) -> None:
        self.assertEqual(hub.fixture_digest(self.fixture), hub.fixture_digest(copy.deepcopy(self.fixture)))
        self.assertTrue(hub.digest_ok(hub.fixture_digest(self.fixture)))

    def test_evidence_reference_schema(self) -> None:
        self.assertIsNone(hub.evidence_ref_problem("controlled://sqr235/window/window-a"))
        self.assertIsNone(hub.evidence_ref_problem(digest_of("x")))
        self.assertIsNotNone(hub.evidence_ref_problem("sha256:deadbeef"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://users/agent/window"))
        self.assertIsNotNone(hub.evidence_ref_problem("/Users/agent/host/settings.json"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235/window/window-A"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235/window/window-a\n"))
        self.assertIsNotNone(hub.evidence_ref_problem("controlled://sqr235/window/win\x00dow-a"))
        self.assertIsNotNone(hub.evidence_ref_problem("sha256:" + "a" * 64 + "\n"))

    def test_canonical_path_and_containment(self) -> None:
        self.assertIsNotNone(hub.canonical_path("/opt/libra/bin/libra"))
        self.assertIsNotNone(hub.canonical_path("C:/Program Files/Libra/libra.cmd"))
        self.assertIsNone(hub.canonical_path("/opt/../etc/passwd"))
        self.assertIsNone(hub.canonical_path("opt/libra"))
        self.assertTrue(hub.path_within("C:/Program Files/Libra/libra.cmd", "C:/Program Files/Libra"))
        self.assertFalse(hub.path_within("C:/Program Files/LibraX/libra.cmd", "C:/Program Files/Libra"))

    def test_execution_combinations_are_derived_from_the_frozen_roster(self) -> None:
        combinations = hub.required_execution_combinations(self.fixture)
        self.assertEqual(len(combinations), 12)
        self.assertIn(("macos-arm64", "stable", "native", "gen-0.30-signed", None), combinations)
        self.assertIn(("windows-x86_64", "stable", "script", None, "install.ps1"), combinations)

    def test_signoff_nested_array_is_a_controlled_input_error(self) -> None:
        """986 nested arrays decode, then must still be a controlled input error."""
        nested = "[" * 986 + "]" * 986
        text = '{"schema":"libra-sqr-trust-plan/1","signoff_at":' + nested + "}"
        with self.assertRaises(hub.InputError) as caught:
            hub.load_json_text(text, "trust plan", "<test>")
        self.assertEqual(caught.exception.code, "INPUT-JSON")
        bounded = "[" * hub.MAX_JSON_NESTING_DEPTH + "]" * hub.MAX_JSON_NESTING_DEPTH
        self.assertIsInstance(hub.load_json_text(bounded, "value", "<test>"), list)


class RejectionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixtures = load_card_fixtures()
        self.fixture = self.fixtures["SQR-235"]
        self.plan = build_plan()

    def evaluate(self, mode: str, plan: Dict[str, Any], live: bool = False) -> Any:
        if mode in ("manual", "active"):
            return installer.evaluate_mode(mode, plan, self.fixtures, self.fixtures["SQR-235"], live)
        return hub.evaluate_mode(mode, plan, self.fixtures, self.fixtures["SQR-235"], live)

    def test_every_workflow_case_is_rejected_with_its_rule_code(self) -> None:
        for case in workflow_case_list():
            plan = copy.deepcopy(self.plan)
            if case.mutate is not None:
                case.mutate(plan)
            if case.rebind:
                bind_plan(plan)
            mode = case.argv[0].lstrip("-")
            report = self.evaluate(mode, plan, case.live)
            if case.expect == 0:
                self.assertTrue(report.ok, f"{case.group}/{case.name} was rejected")
                continue
            self.assertFalse(report.ok, f"{case.group}/{case.name} was accepted")
            for code in case.codes:
                self.assertIn(code, report.codes, f"{case.group}/{case.name} missed {code}")
            for problem in _metric_problems(report.metrics, case.json_metrics):
                self.fail(f"{case.group}/{case.name}: {problem}")

    def test_every_round2_case_is_rejected_with_its_rule_code(self) -> None:
        base = round2_plan()
        self.assertEqual(
            hub.evaluate_mode("receipts", base, self.fixtures, self.fixtures["SQR-235"], False).findings,
            [],
        )
        for case in round2_case_list():
            plan = copy.deepcopy(base)
            if case.mutate is not None:
                case.mutate(plan)
            if case.rebind:
                bind_plan(plan)
            report = self.evaluate(case.argv[0].lstrip("-"), plan)
            self.assertFalse(report.ok, f"{case.group}/{case.name} was accepted")
            for code in case.codes:
                self.assertIn(code, report.codes, f"{case.group}/{case.name} missed {code}")
            for problem in _metric_problems(report.metrics, case.json_metrics):
                self.fail(f"{case.group}/{case.name}: {problem}")

    def test_round2_requires_predecessor_revocations_and_recalibration(self) -> None:
        base = round2_plan()
        self.assertGreater(len(base["revocations"]), 0)
        plan = copy.deepcopy(base)
        plan["previous_phase"] = None
        plan["recalibration"] = None
        report = hub.evaluate_mode("receipts", plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertIn("R-PHASE-PREDECESSOR", report.codes)
        self.assertIn("R-RECALIBRATION", report.codes)

    def test_duplicate_source_roster_entries_are_rejected(self) -> None:
        for field, mode in (
            ("install_cases", "protocol-matrix"),
            ("generations", "protocol-matrix"),
            ("installers", "protocol-matrix"),
        ):
            broken = copy.deepcopy(self.fixture)
            broken[field] = broken[field] + [copy.deepcopy(broken[field][0])]
            report = hub.evaluate_mode(
                mode, self.plan, {"SQR-235": broken}, self.fixtures["SQR-235"], False
            )
            self.assertFalse(report.ok, field)
            self.assertIn("R-FIXTURE-CARD", report.codes, field)
        broken = copy.deepcopy(self.fixture)
        broken["install_cases"] = broken["install_cases"] + [
            copy.deepcopy(broken["install_cases"][0])
        ]
        report = installer.evaluate_mode(
            "manual", self.plan, {"SQR-235": broken}, self.fixtures["SQR-235"], False
        )
        self.assertFalse(report.ok)
        self.assertIn("R-FIXTURE-CARD", report.codes)
        broken = copy.deepcopy(self.fixture)
        broken["windows"]["definitions"] = broken["windows"]["definitions"] + [
            copy.deepcopy(broken["windows"]["definitions"][0])
        ]
        report = hub.evaluate_mode(
            "window", self.plan, {"SQR-235": broken}, self.fixtures["SQR-235"], False
        )
        self.assertFalse(report.ok)
        self.assertIn("R-FIXTURE-CARD", report.codes)

    def test_fixture_drift_is_rejected(self) -> None:
        broken = copy.deepcopy(self.fixture)
        broken["receipt_subjects"]["window"] = [{"id": "window-A:", "phases": ["round-1"]}]
        report = hub.evaluate_mode("window", self.plan, {"SQR-235": broken}, self.fixtures["SQR-235"], False)
        self.assertFalse(report.ok)

    def test_missing_as_of_fails_closed(self) -> None:
        plan = copy.deepcopy(self.plan)
        del plan["as_of"]
        report = self.evaluate("window", plan)
        self.assertFalse(report.ok)
        self.assertIn("R-PLAN-AS-OF", report.codes)

    def test_undeclared_card_fails_closed(self) -> None:
        plan = copy.deepcopy(self.plan)
        plan["cards"] = []
        self.assertFalse(self.evaluate("window", plan).ok)
        self.assertFalse(self.evaluate("manual", plan).ok)

    def test_manifest_reachability_detects_every_cap(self) -> None:
        generation = {
            "formats": ["manifest-v1"],
            "platforms": ["linux-x86_64"],
            "channels": ["stable"],
            "max_manifest_bytes": 10,
            "max_artifact_bytes": 10,
        }
        manifest = {
            "format": "manifest-v2",
            "bytes": 20,
            "channels": ["beta"],
            "entries": [{"platform": "windows-x86_64", "artifact_bytes": 20}],
        }
        reasons = hub._manifest_reachable(generation, manifest)
        self.assertEqual(len(reasons), 5)

    def test_rejection_applicability_policy_completeness_is_enforced(self) -> None:
        """A table that drops an applicable generation or reason is rejected."""
        broken = copy.deepcopy(self.fixture)
        broken["rejection_applicability"] = [
            row
            for row in broken["rejection_applicability"]
            if not (
                row["component"] == "original-generation-verifier"
                and row["generation"] == "gen-0.30-signed"
            )
        ]
        report = hub.evaluate_mode(
            "protocol-matrix", self.plan, {"SQR-235": broken}, self.fixtures["SQR-235"], False
        )
        self.assertIn("R-FIXTURE-CARD", report.codes)

        broken = copy.deepcopy(self.fixture)
        broken["rejection_applicability"] = [
            row
            for row in broken["rejection_applicability"]
            if not (
                row["component"] == "install.ps1" and row["rejection_case"] == "unknown-channel"
            )
        ]
        report = hub.evaluate_mode(
            "protocol-matrix", self.plan, {"SQR-235": broken}, self.fixtures["SQR-235"], False
        )
        self.assertIn("R-FIXTURE-CARD", report.codes)

    def test_rejection_applicability_policy_covers_every_native_generation(self) -> None:
        policy = self.fixture["rejection_applicability_policy"]
        derived = sorted(
            item["id"]
            for item in self.fixture["generations"]
            if item.get("native_applicable") is True and item.get("entered_stable") is True
        )
        self.assertEqual(sorted(policy["applicable_generations"]), derived)
        self.assertEqual(
            sorted(
                {item["generation"] for item in policy["excluded_generations"]}
                | set(policy["applicable_generations"])
            ),
            sorted(item["id"] for item in self.fixture["generations"]),
        )

    def test_mode_container_member_types_are_enforced(self) -> None:
        for (card, mode), members in hub.CARD_MODE_CONTAINER_MEMBER_TYPES.items():
            keys = hub.CARD_MODE_CONTAINER_KEYS[(card, mode)]
            self.assertEqual(sorted(members), sorted(keys), f"{card}/{mode}")
        plan = combined_plan()
        plan["sqr245"]["locked"]["records"] = None
        report = hub.evaluate_mode(
            "receipts", bind_plan(plan), self.fixtures, self.fixtures["SQR-235"], False
        )
        self.assertIn("R-PLAN-SECTION", report.codes)

    def test_strict_semver_rejects_non_ascii_digits(self) -> None:
        self.assertIsNone(hub.semver_tuple("0.3\uff10.0"))
        self.assertIsNone(hub.semver_tuple("0.30.\uff10"))
        self.assertEqual(hub.semver_tuple("0.30.0"), (0, 30, 0, 1, 0))
        self.assertEqual(hub.semver_tuple("0.30.0-beta.1"), (0, 30, 0, 0, 1))

    def test_mode_container_member_element_types_are_enforced(self) -> None:
        for (card, mode), members in hub.CARD_MODE_CONTAINER_MEMBER_ELEMENT_TYPES.items():
            keys = hub.CARD_MODE_CONTAINER_KEYS[(card, mode)]
            self.assertLessEqual(set(members), set(keys), f"{card}/{mode}")
            self.assertLessEqual(
                set(members), set(hub.CARD_MODE_CONTAINER_MEMBER_TYPES[(card, mode)]), f"{card}/{mode}"
            )
        plan = combined_plan()
        plan["sqr245"]["locked"]["records"][0] = None
        report = hub.evaluate_mode(
            "receipts", bind_plan(plan), self.fixtures, self.fixtures["SQR-235"], False
        )
        self.assertFalse(report.ok)
        self.assertIn("R-PLAN-SECTION", report.codes)
        self.assertIs(report.metrics["receipts_ok"], False)

    def test_receipt_status_is_invalidated_by_every_replay_context_stage(self) -> None:
        for name, mutate, code in (
            ("as_of", lambda plan: plan.__setitem__("as_of", None), "R-PLAN-AS-OF"),
            (
                "phase_started_at",
                lambda plan: plan.__setitem__("phase_started_at", None),
                "R-PLAN-PHASE-START",
            ),
            ("synthetic", lambda plan: plan.__setitem__("synthetic", None), "R-PLAN-SYNTHETIC"),
            ("previous_phase", lambda plan: plan.__setitem__("previous_phase", 42), "R-PLAN-PREVIOUS-PHASE"),
        ):
            plan = combined_plan()
            mutate(plan)
            plan["public_writes"] = [
                {
                    "id": "release-upload",
                    "step": "manual-swap",
                    "exit": "signed-package",
                    "kind": "release",
                }
            ]
            report = hub.evaluate_mode(
                "receipts", bind_plan(plan), self.fixtures, self.fixtures["SQR-235"], False
            )
            self.assertFalse(report.ok, name)
            self.assertIn(code, report.codes, name)
            self.assertIs(report.metrics["receipts_ok"], False, name)
            self.assertIs(report.metrics["credentials_ok"], True, name)
            self.assertIn("R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE", report.codes, name)
            self.assertIn("R-EXIT-WITH-INVALID-EVIDENCE", report.codes, name)

    def test_receipt_status_is_derived_from_every_receipt_rule(self) -> None:
        plan = copy.deepcopy(self.plan)
        plan["bindings"]["artifact_digest"] = digest_of("not-the-artifact")
        for receipt in plan["receipts"]:
            receipt["bindings"]["artifact_digest"] = digest_of("not-the-artifact")
        plan["public_writes"] = [
            {
                "id": "release-upload",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]
        report = self.evaluate("receipts", plan)
        self.assertFalse(report.ok)
        self.assertIs(report.metrics["receipts_ok"], False)
        self.assertIn("R-PLAN-BINDINGS", report.codes)
        self.assertIn("R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE", report.codes)
        self.assertIn("R-EXIT-WITH-INVALID-EVIDENCE", report.codes)

    def test_isolated_credential_failure_keeps_the_receipt_status(self) -> None:
        plan = copy.deepcopy(self.plan)
        plan["credentials"][0]["evidence_ref"] = "controlled://sqr235/cred/bad\ncomponent"
        plan["public_writes"] = [
            {
                "id": "release-upload",
                "step": "manual-swap",
                "exit": "signed-package",
                "kind": "release",
            }
        ]
        report = self.evaluate("receipts", bind_plan(plan))
        self.assertFalse(report.ok)
        self.assertIs(report.metrics["credentials_ok"], False)
        self.assertIs(report.metrics["receipts_ok"], True)
        self.assertNotIn("R-RECEIPT-BINDINGS", report.codes)
        self.assertIn("R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE", report.codes)

    def test_combined_plan_is_rejected_when_a_foreign_card_loses_a_receipt(self) -> None:
        plan = combined_plan()
        self.assertEqual(
            hub.evaluate_mode("receipts", plan, self.fixtures, self.fixtures["SQR-235"], False).findings,
            [],
        )
        plan["receipts"] = [
            entry for entry in plan["receipts"] if entry.get("key") != f"sqr460:restart:host-harness:{PHASE}"
        ]
        report = hub.evaluate_mode("receipts", plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertFalse(report.ok)
        self.assertIn("R-RECEIPT-KEYS", report.codes)

    def test_every_combined_case_is_rejected_with_its_rule_code(self) -> None:
        import sqr245_upgrade
        import sqr451_maintenance
        import sqr460_stdio_hosts

        modules = {
            HUB: hub,
            INSTALL: installer,
            TESTS / "sqr245_upgrade.py": sqr245_upgrade,
            TESTS / "sqr451_maintenance.py": sqr451_maintenance,
            TESTS / "sqr460_stdio_hosts.py": sqr460_stdio_hosts,
        }
        base = combined_plan()
        for case in combined_case_list():
            plan = copy.deepcopy(base)
            if case.mutate is not None:
                case.mutate(plan)
            if case.rebind:
                bind_plan(plan)
            report = modules[case.script].evaluate_mode(
                case.argv[0].lstrip("-"), plan, self.fixtures, self.fixtures["SQR-235"], case.live
            )
            if case.expect == 0:
                self.assertTrue(report.ok, f"{case.group}/{case.name} was rejected")
                continue
            self.assertFalse(report.ok, f"{case.group}/{case.name} was accepted")
            for code in case.codes:
                self.assertIn(code, report.codes, f"{case.group}/{case.name} missed {code}")
            for problem in _metric_problems(report.metrics, case.json_metrics):
                self.fail(f"{case.group}/{case.name}: {problem}")


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(prog="test_check_sqr235_trust.py", description="SQR-235 verifier tests")
    parser.add_argument("--workflow-cases", action="store_true", help="run the strict negative-control matrix through the real CLIs")
    args = parser.parse_args(argv)
    if args.workflow_cases:
        return workflow_cases()
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
