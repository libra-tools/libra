#!/usr/bin/env python3
"""SQR-245 external install swap / old-beta-to-stable / locked / restore tests.

Plan Verification spelling:

    python3 -B tests/test_sqr245_upgrade.py                    # unit suite (unittest, no pytest needed)
    python3 -B tests/test_sqr245_upgrade.py --workflow-cases   # strict negative controls through the real CLIs

``--workflow-cases`` drives ``tests/sqr245_upgrade.py`` (``--external``,
``--beta-stable``, ``--locked``, ``--restore``) and the cross-card receipt hub
``tests/check_sqr235_trust.py --receipts`` as subprocesses against synthetic,
in-memory trust plans piped on stdin (``--plan -``).  Nothing is written to
disk; every negative control must be rejected with exit 3 (fail closed), no
Python traceback, and the rule-specific finding code(s) the control targets
must be present in the output.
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
import sqr245_upgrade as upgrade  # noqa: E402
from test_check_sqr235_trust import (  # noqa: E402
    AS_OF,
    CARD_PREFIX,
    OBSERVER,
    PHASE,
    PHASE_STARTED_AT,
    bind_plan,
    digest_of,
    load_card_fixtures,
    make_receipt,
    scaffold,
)

SCRIPT = TESTS / "sqr245_upgrade.py"
HUB = TESTS / "check_sqr235_trust.py"
FIXTURE = TESTS / "fixtures" / "sqr245_upgrade.json"
CARD = "SQR-245"


def fixture() -> Dict[str, Any]:
    return json.loads(FIXTURE.read_text(encoding="utf-8"))


def build_external_record(case: Dict[str, Any], data: Dict[str, Any]) -> Dict[str, Any]:
    roster = {entry["id"]: entry for entry in data["source_roster"]}
    source = roster[case["source"]]
    eligible = source["native_eligible"]
    outcome = case["expected_outcome"]
    swapped = outcome == "swapped"
    hooks: List[Dict[str, Any]] = []
    for hook in case["expected_hooks"]:
        record: Dict[str, Any] = {
            "entry": hook["entry"],
            "action": hook["action"],
            "event_reverified": True,
        }
        if hook["action"] == "rebind-approved":
            record["approval_id"] = f"APR-HOOK-{hook['entry']}"
        hooks.append(record)
    annotations = {key: list(values) for key, values in case["handoffs"].items()}
    annotations["independently_signed"] = True
    record = {
        "case": case["id"],
        "source": case["source"],
        "native_eligible": eligible,
        "eligibility_proof": {
            "verified": True,
            "observer_id": OBSERVER,
            "evidence_ref": f"controlled://sqr245/source/{case['source']}",
        },
        "outcome": outcome,
        "replacement_category": data["outcome_categories"][outcome],
        "replacements": case["expected_replacements"],
        "native_manifest_requests": 1 if eligible else 0,
        "approved": swapped,
        "program_identity": "new" if swapped else "original",
        "originals_complete": True,
        "original_settings_unchanged": True,
        "original_repo_unchanged": True,
        "watermark_respected": True,
        "original_address": "/opt/libra/bin/libra",
        "self_reported_version": "0.30.1",
        "trusted_channel_watermark": "0.30.1",
        "invokes_official_script": case["invokes_official_script"],
        "handoff_annotations": annotations,
        "hooks": hooks,
    }
    if case["invokes_official_script"]:
        record["process_verification"] = {
            "verified_before_write": True,
            "old_override_values": {"LIBRA_CHANNEL": "stable"},
            "rejected_replay_zero_writes": True,
        }
    if case["requires_reinstall_verification"]:
        record["reinstall_verification"] = {
            "verified": True,
            "approval_id": f"APR-REINSTALL-{case['id']}",
            "evidence_ref": f"controlled://sqr245/reinstall/{case['id']}",
        }
    return record


def card_section(data: Dict[str, Any]) -> Dict[str, Any]:
    engines = list(data["restore"]["engines"])
    return {
        "external": {
            "self_reported_version_used_for_acceptance": False,
            "records": [build_external_record(case, data) for case in data["external_cases"]],
            "launch_entries": [
                {
                    "entry": entry["id"],
                    "observed_identity": entry["expected_identity"],
                    "observed_program": entry["approved_path"],
                    "producer": entry["producer"],
                    "template": entry["template"],
                    "group": entry["group"],
                }
                for entry in data["launch_entries"]
            ],
            "old_label_separation": {
                "source_conversion_executed_before_sqr74": True,
                "labels": [
                    {"label": label["label"], "treated_as_stable": bool(label["entered_stable"])}
                    for label in data["old_labels"]
                ],
            },
        },
        "beta_stable": {
            "records": [
                {
                    "case": case["id"],
                    "setting": case["setting"],
                    "beta_version": case["beta_version"],
                    "background_run": True,
                    "actually_executed": True,
                    "target_channel": data["beta_stable"]["required_channel"],
                    "target_storage": data["beta_stable"]["required_storage"],
                    "target_version": "0.30.1",
                    "preapproval_repo_writes": 0,
                    "postapproval_repo_writes": 0,
                    "original_repo_writes": 0,
                    "incompatible_phase_writes": 0,
                    "business_reapproved": False,
                    "original_repo_unchanged": True,
                    "checkpoints_observed": 3,
                    "checkpoints_sealed": 3,
                }
                for case in data["beta_stable"]["cases"]
            ]
        },
        "locked": {
            "records": [
                {
                    "case": case["id"],
                    "source": case["source"],
                    "observed_version": case["locked_version"],
                    "replacements": 0,
                    "replacement_category": "locked",
                    "originals_preserved": True,
                    "approved": False,
                }
                for case in data["locked_cases"]
            ]
        },
        "restore": {
            "records": [
                {
                    "case": case["id"],
                    "engine": case["engine"],
                    "engines_used": list(engines),
                    "engine_verifications": [
                        {
                            "engine": engine,
                            "verified": True,
                            "evidence_ref": f"controlled://sqr245/engine/{engine}",
                        }
                        for engine in engines
                    ],
                    "restore_method": case["restore_method"],
                    "originals_preserved": True,
                    "records": [
                        {"kind": kind, "digest": case["expected_record_digests"][kind]}
                        for kind in case["expected_records"]
                    ],
                    "hook_deltas": [
                        {
                            "entry": entry,
                            "before": case["expected_hook_delta"]["before"],
                            "after": case["expected_hook_delta"]["after"],
                        }
                        for entry in case["hooks"]
                    ],
                }
                for case in data["restore"]["cases"]
            ]
        },
    }


def build_plan() -> Dict[str, Any]:
    fixtures = load_card_fixtures()
    plan = scaffold([CARD], fixtures)
    plan["sqr245"] = card_section(fixtures[CARD])
    return bind_plan(plan)


def record(plan: Dict[str, Any], section: str, case_id: str) -> Dict[str, Any]:
    for entry in plan["sqr245"][section]["records"]:
        if entry.get("case") == case_id:
            return entry
    raise KeyError(case_id)


def launch_entry(plan: Dict[str, Any], entry_id: str) -> Dict[str, Any]:
    for entry in plan["sqr245"]["external"]["launch_entries"]:
        if entry.get("entry") == entry_id:
            return entry
    raise KeyError(entry_id)


def receipt_entry(plan: Dict[str, Any], key: str) -> Dict[str, Any]:
    for entry in plan["receipts"]:
        if entry.get("key") == key:
            return entry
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
        plan["receipts"] = [entry for entry in plan["receipts"] if entry.get("key") != key]

    # ---- --external ------------------------------------------------------- #
    def e_native_request(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-homebrew")["native_manifest_requests"] = 2

    def e_inapplicable_replacement(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-homebrew")["replacements"] = 1

    def e_unauthorized_swap(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["approved"] = False

    def e_no_proof(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-unknown-source")["eligibility_proof"]["verified"] = False

    def e_wrong_category(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-locked-version")["replacement_category"] = "native-skip"

    def e_process_missing(plan: Dict[str, Any]) -> None:
        del record(plan, "external", "ext-official-linux")["process_verification"]

    def e_no_old_overrides(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["process_verification"]["old_override_values"] = {}

    def e_replay_wrote(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-revoked-replay")["process_verification"]["rejected_replay_zero_writes"] = False

    def e_applicability_mismatch(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-homebrew")["invokes_official_script"] = True

    def e_unexpected_process_verification(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-homebrew")["process_verification"] = {
            "verified_before_write": True,
            "old_override_values": {"LIBRA_CHANNEL": "stable"},
            "rejected_replay_zero_writes": True,
        }

    def e_reinstall_missing(plan: Dict[str, Any]) -> None:
        del record(plan, "external", "ext-homebrew")["reinstall_verification"]

    def e_reinstall_unexpected(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["reinstall_verification"] = {
            "verified": True,
            "approval_id": "APR-REINSTALL-shadow",
            "evidence_ref": "controlled://sqr245/reinstall/shadow",
        }

    def e_identity(plan: Dict[str, Any]) -> None:
        launch_entry(plan, "entry-claude-hook")["observed_identity"] = "original"

    def e_identity_empty(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["launch_entries"] = []

    def e_identity_missing(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["launch_entries"] = [
            entry for entry in plan["sqr245"]["external"]["launch_entries"] if entry["entry"] != "entry-rejected"
        ]

    def e_identity_duplicate(plan: Dict[str, Any]) -> None:
        entries = plan["sqr245"]["external"]["launch_entries"]
        entries.append(copy.deepcopy(entries[0]))

    def e_template_substitution(plan: Dict[str, Any]) -> None:
        launch_entry(plan, "entry-opencode-native-v1")["template"] = "hook-v2"

    def e_group_substitution(plan: Dict[str, Any]) -> None:
        launch_entry(plan, "entry-opencode-native-v1")["group"] = "ordinary-v2"

    def e_producer_substitution(plan: Dict[str, Any]) -> None:
        launch_entry(plan, "entry-opencode-native-v1")["producer"] = "claude"

    def e_program_substitution(plan: Dict[str, Any]) -> None:
        launch_entry(plan, "entry-opencode-native-v1")["observed_program"] = "/opt/libra/bin/libra"

    def e_repo_changed(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["original_repo_unchanged"] = False

    def e_watermark(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["watermark_respected"] = False

    def e_originals_incomplete(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["originals_complete"] = False

    def e_self_reported(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["self_reported_version_used_for_acceptance"] = True

    def e_old_label(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["old_label_separation"]["labels"][0]["treated_as_stable"] = True

    def e_no_conversion(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["old_label_separation"]["source_conversion_executed_before_sqr74"] = False

    def e_hook_not_reverified(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["hooks"][0]["event_reverified"] = False

    def e_hook_assignment(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["hooks"] = record(
            plan, "external", "ext-official-linux"
        )["hooks"][:1]

    def e_hook_coverage(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-homebrew")["hooks"] = []

    def e_annotation_unsigned(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["handoff_annotations"]["independently_signed"] = False

    def e_annotation_mismatch(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["handoff_annotations"]["maintenance_tasks"] = ["task-a"]

    def e_annotation_key_missing(plan: Dict[str, Any]) -> None:
        del record(plan, "external", "ext-official-linux")["handoff_annotations"]["stdio_hosts"]

    def e_missing_receipt(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr245:external:ext-homebrew:{PHASE}")

    def e_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["records"] = [
            entry for entry in plan["sqr245"]["external"]["records"] if entry["case"] != "ext-revoked-replay"
        ]

    def e_missing_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"] = [entry for entry in plan["credentials"] if entry["id"] != "hook-handoff-approval"]

    def e_public_write(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr245:external:ext-official-linux:{PHASE}")
        plan["public_writes"] = [{"id": "release-upload", "kind": "release"}]

    def e_unknown_source(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-linux")["source"] = "src-not-in-roster"

    add("external", "native-inapplicable-issued-manifest-requests", SCRIPT, ["--external"], e_native_request, ("R-EXTERNAL-MANIFEST-REQUEST",))
    add("external", "native-inapplicable-performed-replacement", SCRIPT, ["--external"], e_inapplicable_replacement, ("R-EXTERNAL-REPLACEMENT",))
    add("external", "replacement-without-swap-authorization", SCRIPT, ["--external"], e_unauthorized_swap, ("R-EXTERNAL-APPROVAL",))
    add("external", "eligibility-proof-unverified", SCRIPT, ["--external"], e_no_proof, ("R-EXTERNAL-PROOF",))
    add("external", "replacement-category-not-itemised", SCRIPT, ["--external"], e_wrong_category, ("R-EXTERNAL-CATEGORY",))
    add("external", "process-verification-missing", SCRIPT, ["--external"], e_process_missing, ("R-EXTERNAL-PROCESS",))
    add("external", "replay-without-old-override-values", SCRIPT, ["--external"], e_no_old_overrides, ("R-EXTERNAL-PROCESS",))
    add("external", "rejected-replay-wrote", SCRIPT, ["--external"], e_replay_wrote, ("R-EXTERNAL-PROCESS",))
    add("external", "official-script-applicability-mismatch", SCRIPT, ["--external"], e_applicability_mismatch, ("R-EXTERNAL-PROCESS",))
    add("external", "process-verification-where-none-is-frozen", SCRIPT, ["--external"], e_unexpected_process_verification, ("R-EXTERNAL-PROCESS",))
    add("external", "reinstall-verification-missing", SCRIPT, ["--external"], e_reinstall_missing, ("R-EXTERNAL-REINSTALL",))
    add("external", "reinstall-verification-where-none-is-frozen", SCRIPT, ["--external"], e_reinstall_unexpected, ("R-EXTERNAL-REINSTALL",))
    add("external", "launch-entry-identity-wrong", SCRIPT, ["--external"], e_identity, ("R-LAUNCH-IDENTITY",))
    add("external", "launch-identity-table-empty", SCRIPT, ["--external"], e_identity_empty, ("R-LAUNCH-IDENTITY",))
    add("external", "launch-identity-entry-missing", SCRIPT, ["--external"], e_identity_missing, ("R-LAUNCH-IDENTITY",))
    add("external", "launch-identity-entry-duplicated", SCRIPT, ["--external"], e_identity_duplicate, ("R-LAUNCH-IDENTITY",))
    add("external", "v1-v2-template-substitution", SCRIPT, ["--external"], e_template_substitution, ("R-LAUNCH-IDENTITY",))
    add("external", "v1-v2-group-substitution", SCRIPT, ["--external"], e_group_substitution, ("R-LAUNCH-IDENTITY",))
    add("external", "launch-entry-producer-substitution", SCRIPT, ["--external"], e_producer_substitution, ("R-LAUNCH-IDENTITY",))
    add("external", "launch-entry-program-not-the-approved-path", SCRIPT, ["--external"], e_program_substitution, ("R-LAUNCH-IDENTITY",))
    add("external", "original-repo-changed", SCRIPT, ["--external"], e_repo_changed, ("R-EXTERNAL-PRESERVATION",))
    add("external", "watermark-violated", SCRIPT, ["--external"], e_watermark, ("R-EXTERNAL-PRESERVATION",))
    add("external", "originals-incomplete", SCRIPT, ["--external"], e_originals_incomplete, ("R-EXTERNAL-PRESERVATION",))
    add("external", "self-reported-version-used", SCRIPT, ["--external"], e_self_reported, ("R-EXTERNAL-SELF-REPORTED",))
    add("external", "unlisted-label-treated-as-stable", SCRIPT, ["--external"], e_old_label, ("R-LABEL-SEPARATION",))
    add("external", "source-conversion-not-executed", SCRIPT, ["--external"], e_no_conversion, ("R-LABEL-SEPARATION",))
    add("external", "hook-event-not-reverified", SCRIPT, ["--external"], e_hook_not_reverified, ("R-EXTERNAL-HOOK",))
    add("external", "per-install-hook-assignment-incomplete", SCRIPT, ["--external"], e_hook_assignment, ("R-EXTERNAL-HOOK-ASSIGNMENT",))
    add("external", "hook-handoff-coverage-incomplete", SCRIPT, ["--external"], e_hook_coverage, ("R-EXTERNAL-HOOK-COVERAGE",))
    add("external", "handoff-annotation-not-signed", SCRIPT, ["--external"], e_annotation_unsigned, ("R-EXTERNAL-HANDOFF",))
    add("external", "handoff-assignment-mismatch", SCRIPT, ["--external"], e_annotation_mismatch, ("R-EXTERNAL-HANDOFF",))
    add("external", "handoff-annotation-key-missing", SCRIPT, ["--external"], e_annotation_key_missing, ("R-EXTERNAL-HANDOFF",))
    add("external", "missing-external-receipt", SCRIPT, ["--external"], e_missing_receipt, ("R-RECEIPT-KEYS",))
    add("external", "external-case-coverage-incomplete", SCRIPT, ["--external"], e_coverage, ("R-EXTERNAL-COVERAGE",))
    add("external", "missing-required-credential", SCRIPT, ["--external"], e_missing_credential, ("R-CREDENTIAL-MISSING",))
    add(
        "external",
        "public-write-without-receipt",
        SCRIPT,
        ["--external"],
        e_public_write,
        (
            "R-RECEIPT-KEYS",
            "R-PUBLIC-WRITE-UNAUTHORIZED",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        ),
    )
    add("external", "source-not-in-independent-roster", SCRIPT, ["--external"], e_unknown_source, ("R-EXTERNAL-SOURCE",))

    def e_unassigned_stdio_host(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["records"] = [
            entry for entry in plan["sqr245"]["external"]["records"] if entry["case"] != "ext-official-macos"
        ]

    def e_duplicate_stdio_assignment(plan: Dict[str, Any]) -> None:
        record(plan, "external", "ext-official-windows")["handoff_annotations"][
            "stdio_hosts"
        ] = ["host-ide-main"]

    add(
        "external",
        "stdio-host-without-an-original-installation-assignment",
        SCRIPT,
        ["--external"],
        e_unassigned_stdio_host,
        ("R-CROSS-CARD-HANDOFF",),
    )
    add(
        "external",
        "stdio-host-assigned-to-more-than-one-installation",
        SCRIPT,
        ["--external"],
        e_duplicate_stdio_assignment,
        ("R-CROSS-CARD-HANDOFF",),
    )

    # ---- --beta-stable ---------------------------------------------------- #
    def b_not_background(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["background_run"] = False

    def b_storage(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["target_storage"] = "redb"

    def b_not_higher(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["target_version"] = "0.30.0"

    def b_prerelease(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["target_version"] = "0.31.0-beta.1"

    def b_preapproval_write(plan: Dict[str, Any]) -> None:
        entry = record(plan, "beta_stable", "beta-auto")
        entry["preapproval_repo_writes"] = 1
        entry["original_repo_writes"] = 1

    def b_incompatible(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-explicit-stable")["incompatible_phase_writes"] = 1

    def b_not_reconciled(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["original_repo_writes"] = 2

    def b_postapproval_without_reapproval(plan: Dict[str, Any]) -> None:
        entry = record(plan, "beta_stable", "beta-auto")
        entry["postapproval_repo_writes"] = 1
        entry["original_repo_writes"] = 1

    def b_reapproved_without_transition(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["business_reapproved"] = True

    def b_checkpoints(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["checkpoints_sealed"] = 2

    def b_zero_checkpoints(plan: Dict[str, Any]) -> None:
        entry = record(plan, "beta_stable", "beta-auto")
        entry["checkpoints_observed"] = 0
        entry["checkpoints_sealed"] = 0

    def b_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["beta_stable"]["records"] = [
            entry for entry in plan["sqr245"]["beta_stable"]["records"] if entry["case"] != "beta-explicit-stable"
        ]

    add("beta-stable", "not-a-background-run", SCRIPT, ["--beta-stable"], b_not_background, ("R-BETA-BACKGROUND",))
    add("beta-stable", "target-storage-not-pure-sqlite", SCRIPT, ["--beta-stable"], b_storage, ("R-BETA-STORAGE",))
    add("beta-stable", "target-version-not-higher", SCRIPT, ["--beta-stable"], b_not_higher, ("R-BETA-VERSION",))
    add("beta-stable", "target-version-is-a-prerelease", SCRIPT, ["--beta-stable"], b_prerelease, ("R-BETA-VERSION",))
    def b_eventual_approval_with_an_earlier_write(plan: Dict[str, Any]) -> None:
        entry = record(plan, "beta_stable", "beta-auto")
        entry["business_reapproved"] = True
        entry["reapproved_at"] = "2026-12-29T12:00:00Z"
        entry["preapproval_repo_writes"] = 1
        entry["original_repo_writes"] = 1

    add("beta-stable", "original-repo-written-before-reapproval", SCRIPT, ["--beta-stable"], b_preapproval_write, ("R-BETA-PREAPPROVAL-WRITE",))
    add(
        "beta-stable",
        "eventual-reapproval-obscuring-an-earlier-write",
        SCRIPT,
        ["--beta-stable"],
        b_eventual_approval_with_an_earlier_write,
        ("R-BETA-PREAPPROVAL-WRITE",),
    )
    add("beta-stable", "incompatible-phase-writes", SCRIPT, ["--beta-stable"], b_incompatible, ("R-BETA-INCOMPATIBLE-WRITE",))
    add("beta-stable", "write-counts-not-reconciled", SCRIPT, ["--beta-stable"], b_not_reconciled, ("R-BETA-WRITE-RECONCILIATION",))
    add("beta-stable", "postapproval-write-without-reapproval", SCRIPT, ["--beta-stable"], b_postapproval_without_reapproval, ("R-BETA-REAPPROVAL",))
    add("beta-stable", "reapproved-without-a-transition-instant", SCRIPT, ["--beta-stable"], b_reapproved_without_transition, ("R-BETA-REAPPROVAL",))
    add("beta-stable", "checkpoints-not-sealed-by-observation", SCRIPT, ["--beta-stable"], b_checkpoints, ("R-BETA-CHECKPOINT",))
    add("beta-stable", "zero-checkpoints-without-evidence", SCRIPT, ["--beta-stable"], b_zero_checkpoints, ("R-BETA-CHECKPOINT",))
    add("beta-stable", "beta-stable-coverage-incomplete", SCRIPT, ["--beta-stable"], b_coverage, ("R-BETA-COVERAGE",))

    def b_single_component_target(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["target_version"] = "1"

    def b_four_component_target(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["target_version"] = "0.30.1.0"

    def b_unicode_digit_target(plan: Dict[str, Any]) -> None:
        record(plan, "beta_stable", "beta-auto")["target_version"] = "0.30.\uff11"

    def e_label_undeclared_field(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["old_label_separation"]["labels"][0]["approved"] = False

    def e_separation_undeclared_field(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["external"]["old_label_separation"]["shadow"] = True

    add(
        "beta-stable",
        "target-version-has-a-single-component",
        SCRIPT,
        ["--beta-stable"],
        b_single_component_target,
        ("R-BETA-VERSION",),
        rebind=True,
    )
    add(
        "beta-stable",
        "target-version-has-four-components",
        SCRIPT,
        ["--beta-stable"],
        b_four_component_target,
        ("R-BETA-VERSION",),
        rebind=True,
    )
    add(
        "beta-stable",
        "target-version-carries-a-unicode-decimal-digit",
        SCRIPT,
        ["--beta-stable"],
        b_unicode_digit_target,
        ("R-BETA-VERSION",),
        rebind=True,
    )
    add(
        "external",
        "old-label-observation-carries-an-undeclared-field",
        SCRIPT,
        ["--external"],
        e_label_undeclared_field,
        ("R-LABEL-SEPARATION",),
        rebind=True,
    )
    add(
        "external",
        "old-label-separation-carries-an-undeclared-field",
        SCRIPT,
        ["--external"],
        e_separation_undeclared_field,
        ("R-LABEL-SEPARATION",),
        rebind=True,
    )

    # ---- --locked --------------------------------------------------------- #
    def l_version(plan: Dict[str, Any]) -> None:
        record(plan, "locked", "locked-official-linux")["observed_version"] = "0.30.1"

    def l_replacement(plan: Dict[str, Any]) -> None:
        record(plan, "locked", "locked-official-linux")["replacements"] = 1

    def l_category(plan: Dict[str, Any]) -> None:
        record(plan, "locked", "locked-official-linux")["replacement_category"] = "native-skip"

    def l_originals(plan: Dict[str, Any]) -> None:
        record(plan, "locked", "locked-official-linux")["originals_preserved"] = False

    def l_approved(plan: Dict[str, Any]) -> None:
        record(plan, "locked", "locked-official-linux")["approved"] = True

    def l_source(plan: Dict[str, Any]) -> None:
        record(plan, "locked", "locked-official-linux")["source"] = "src-homebrew"

    def l_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["locked"]["records"] = []

    add("locked", "locked-version-changed", SCRIPT, ["--locked"], l_version, ("R-LOCKED-VERSION",))
    add("locked", "locked-install-performed-replacement", SCRIPT, ["--locked"], l_replacement, ("R-LOCKED-REPLACEMENT",))
    add("locked", "locked-category-not-itemised", SCRIPT, ["--locked"], l_category, ("R-LOCKED-CATEGORY",))
    add("locked", "locked-originals-not-preserved", SCRIPT, ["--locked"], l_originals, ("R-LOCKED-PRESERVATION",))
    add("locked", "locked-install-approved-for-replacement", SCRIPT, ["--locked"], l_approved, ("R-LOCKED-APPROVAL",))
    add("locked", "locked-source-not-the-frozen-source", SCRIPT, ["--locked"], l_source, ("R-LOCKED-SOURCE",))
    add("locked", "locked-case-coverage-incomplete", SCRIPT, ["--locked"], l_coverage, ("R-LOCKED-COVERAGE",))

    # ---- --restore -------------------------------------------------------- #
    def r_single_engine(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-official-linux")["engines_used"] = ["signature-primary"]

    def r_extra_engine(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-official-linux")["engines_used"] = [
            "signature-primary",
            "signature-secondary",
            "signature-shadow",
        ]

    def r_engine_verification_missing(plan: Dict[str, Any]) -> None:
        entry = record(plan, "restore", "restore-official-linux")
        entry["engine_verifications"] = entry["engine_verifications"][:1]

    def r_generic(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-opencode-v1")["restore_method"] = "generic-reinstall"

    def r_record_digest(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-official-linux")["records"][0]["digest"] = digest_of("corrupted")

    def r_records(plan: Dict[str, Any]) -> None:
        entry = record(plan, "restore", "restore-official-linux")
        entry["records"] = [item for item in entry["records"] if item["kind"] != "objects"]

    def r_delta(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-official-linux")["hook_deltas"][0]["after"] = 0

    def r_hooks(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-opencode-v1")["hook_deltas"] = []

    def r_originals(plan: Dict[str, Any]) -> None:
        record(plan, "restore", "restore-official-linux")["originals_preserved"] = False

    def r_coverage(plan: Dict[str, Any]) -> None:
        plan["sqr245"]["restore"]["records"] = [
            entry for entry in plan["sqr245"]["restore"]["records"] if entry["case"] != "restore-opencode-v1"
        ]

    add("restore", "single-engine-restore", SCRIPT, ["--restore"], r_single_engine, ("R-RESTORE-ENGINE",))
    add("restore", "unauthorized-extra-engine", SCRIPT, ["--restore"], r_extra_engine, ("R-RESTORE-ENGINE",))
    add("restore", "engine-verification-coverage-incomplete", SCRIPT, ["--restore"], r_engine_verification_missing, ("R-RESTORE-ENGINE-EVIDENCE",))
    add("restore", "generic-reinstall-of-a-historical-v1-observer", SCRIPT, ["--restore"], r_generic, ("R-RESTORE-METHOD",))
    add("restore", "recovered-record-digest-differs", SCRIPT, ["--restore"], r_record_digest, ("R-RESTORE-RECORD-IDENTITY",))
    add("restore", "recovered-record-set-incomplete", SCRIPT, ["--restore"], r_records, ("R-RESTORE-RECORD-IDENTITY",))
    add("restore", "existing-callback-delta-mismatch", SCRIPT, ["--restore"], r_delta, ("R-RESTORE-CALLBACK",))
    add("restore", "existing-callback-coverage-incomplete", SCRIPT, ["--restore"], r_hooks, ("R-RESTORE-CALLBACK",))
    add("restore", "restore-originals-not-preserved", SCRIPT, ["--restore"], r_originals, ("R-RESTORE-PRESERVATION",))
    add("restore", "restore-case-coverage-incomplete", SCRIPT, ["--restore"], r_coverage, ("R-RESTORE-COVERAGE",))

    # ---- missing / malformed evaluation instant and phase (all four modes) - #
    for mode in ("--external", "--beta-stable", "--locked", "--restore"):
        add(
            "plan",
            f"missing-as-of{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.pop("as_of"),
            ("R-PLAN-AS-OF",),
        )
        add(
            "plan",
            f"malformed-as-of{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.__setitem__("as_of", "2026-12-30 00:00:00"),
            ("R-PLAN-AS-OF",),
        )
        add(
            "plan",
            f"missing-phase{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.pop("phase"),
            ("R-PLAN-PHASE",),
        )
        add(
            "plan",
            f"malformed-phase{mode}",
            SCRIPT,
            [mode],
            lambda plan: plan.__setitem__("phase", "round 9"),
            ("R-PLAN-PHASE",),
        )

    # ---- hub --receipts for this card ------------------------------------- #
    def h_missing(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr245:restore:restore-opencode-v1:{PHASE}")

    def h_stale(plan: Dict[str, Any]) -> None:
        entry = receipt_entry(plan, f"sqr245:locked:locked-official-linux:{PHASE}")
        entry["phase"] = "phase-0"
        entry["key"] = "sqr245:locked:locked-official-linux:phase-0"

    def h_self_signed(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr245:beta-stable:beta-auto:{PHASE}")["executor_id"] = OBSERVER

    def h_secret(plan: Dict[str, Any]) -> None:
        receipt_entry(plan, f"sqr245:beta-stable:beta-auto:{PHASE}")["session_body"] = "transcript"

    def h_credential(plan: Dict[str, Any]) -> None:
        plan["credentials"][0]["valid"] = False

    def h_public_write(plan: Dict[str, Any]) -> None:
        drop_receipt(plan, f"sqr245:locked:locked-official-linux:{PHASE}")
        plan["public_writes"] = [{"id": "release-upload", "kind": "release"}]

    add("receipts", "missing-required-receipt", HUB, ["--receipts"], h_missing, ("R-RECEIPT-KEYS",))
    add("receipts", "stale-phase-receipt", HUB, ["--receipts"], h_stale, ("R-RECEIPT-KEYS",))
    add("receipts", "observer-equals-executor", HUB, ["--receipts"], h_self_signed, ("R-RECEIPT-INDEPENDENCE",))
    add("receipts", "receipt-carries-session-body", HUB, ["--receipts"], h_secret, ("R-RECEIPT-SECRET",))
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
        ("external", SCRIPT, ["--external"]),
        ("beta-stable", SCRIPT, ["--beta-stable"]),
        ("locked", SCRIPT, ["--locked"]),
        ("restore", SCRIPT, ["--restore"]),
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
        ("missing-plan", ["--external"], None, 2),
        ("unreadable-plan", ["--external", "--plan", "/nonexistent/sqr245-plan.json"], None, 4),
        ("bad-plan-schema", ["--external"], {"schema": "wrong/1"}, 4),
        ("empty-stdin-plan", ["--external", "--plan", "-"], None, 4),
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
            b'{"schema": "libra-sqr-trust-plan/1", "as_of": Infinity}',
            "INPUT-NONSTANDARD-CONSTANT",
        ),
        (
            "raw-invalid-utf8",
            b'{"schema": "libra-sqr-trust-plan/1", "plan_id": "\xff\xfe"}',
            "INPUT-UTF8",
        ),
    ):
        result = subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--external", "--offline-replay", "--plan", "-"],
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
        for mode in ("external", "beta-stable", "locked", "restore"):
            report = upgrade.evaluate_mode(mode, self.plan, self.fixtures, self.fixtures["SQR-235"], False)
            self.assertEqual(report.findings, [], mode)

    def test_hub_receipts_accept_the_valid_plan(self) -> None:
        report = hub.evaluate_mode("receipts", self.plan, self.fixtures, self.fixtures["SQR-235"], False)
        self.assertEqual(report.findings, [])

    def test_receipt_keys_cover_every_frozen_subject(self) -> None:
        keys = hub.expected_receipt_keys(self.fixture, PHASE)
        self.assertEqual(len(keys), len(set(keys)))
        self.assertEqual(len(keys), 15)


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
                report = upgrade.evaluate_mode(
                    case.argv[0].lstrip("-"), plan, self.fixtures, self.fixtures["SQR-235"], case.live
                )
            self.assertFalse(report.ok, f"{case.group}/{case.name} was accepted")
            for code in case.codes:
                self.assertIn(code, report.codes, f"{case.group}/{case.name} missed {code}")

    def test_version_key_parses_release_and_prerelease(self) -> None:
        self.assertEqual(upgrade.version_key("0.30.1"), ((0, 30, 1), False))
        self.assertEqual(upgrade.version_key("0.30.0-beta.1"), ((0, 30, 0), True))
        self.assertIsNone(upgrade.version_key("not-a-version"))
        self.assertIsNone(upgrade.version_key("00.030.00"))
        self.assertIsNone(upgrade.version_key("0.30.1\n"))

    def test_version_key_requires_exactly_three_ascii_components(self) -> None:
        for rejected in (
            "1",
            "0.30",
            "0.30.1.0",
            "0.30.1+build",
            "0.30.1-alpha.1",
            "0.30.1-beta.1-extra",
            "0.30.\uff11",
            "0.3\uff10.1",
            "0.30.1-beta.\uff11",
        ):
            self.assertIsNone(upgrade.version_key(rejected), rejected)

    def test_strict_semver_rejects_non_ascii_digits(self) -> None:
        self.assertIsNone(upgrade.semver_tuple("0.3\uff10.0"))
        self.assertEqual(upgrade.semver_tuple("0.30.0"), (0, 30, 0, 1, 0))
        self.assertEqual(upgrade.semver_tuple("0.30.0-beta.1"), (0, 30, 0, 0, 1))
        self.assertLess(upgrade.semver_tuple("0.30.0-beta.1"), upgrade.semver_tuple("0.30.0-beta.2"))
        self.assertLess(upgrade.semver_tuple("0.30.0-beta.2"), upgrade.semver_tuple("0.30.0"))

    def test_duplicate_source_roster_entries_are_rejected(self) -> None:
        for field, mode in (
            ("source_roster", "external"),
            ("launch_entries", "external"),
            ("external_cases", "external"),
            ("locked_cases", "locked"),
            ("old_labels", "external"),
        ):
            broken = copy.deepcopy(self.fixture)
            broken[field] = broken[field] + [copy.deepcopy(broken[field][0])]
            report = upgrade.evaluate_mode(
                mode, self.plan, {CARD: broken}, self.fixtures["SQR-235"], False
            )
            self.assertFalse(report.ok, field)
            self.assertIn("R-FIXTURE-CARD", report.codes, field)
        broken = copy.deepcopy(self.fixture)
        broken["restore"]["cases"] = broken["restore"]["cases"] + [
            copy.deepcopy(broken["restore"]["cases"][0])
        ]
        report = upgrade.evaluate_mode(
            "restore", self.plan, {CARD: broken}, self.fixtures["SQR-235"], False
        )
        self.assertFalse(report.ok)
        self.assertIn("R-FIXTURE-CARD", report.codes)

    def test_cross_card_handoff_assignment_covers_the_dependent_rosters(self) -> None:
        dependents = upgrade.load_dependent_fixtures()
        self.assertIsNotNone(dependents["SQR-451"])
        self.assertIsNotNone(dependents["SQR-460"])
        plan = copy.deepcopy(self.plan)
        record(plan, "external", "ext-official-linux")["handoff_annotations"]["stdio_hosts"] = []
        report = upgrade.evaluate_mode(
            "external", plan, self.fixtures, self.fixtures["SQR-235"], False
        )
        self.assertIn("R-CROSS-CARD-HANDOFF", report.codes)

    def test_undeclared_card_fails_closed(self) -> None:
        plan = copy.deepcopy(self.plan)
        plan["cards"] = []
        self.assertFalse(
            upgrade.evaluate_mode("external", plan, self.fixtures, self.fixtures["SQR-235"], False).ok
        )

    def test_missing_as_of_is_preserved_for_every_mode(self) -> None:
        plan = copy.deepcopy(self.plan)
        del plan["as_of"]
        for mode in ("external", "beta-stable", "locked", "restore"):
            report = upgrade.evaluate_mode(mode, plan, self.fixtures, self.fixtures["SQR-235"], False)
            self.assertIn("R-PLAN-AS-OF", report.codes, mode)


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(prog="test_sqr245_upgrade.py", description="SQR-245 verifier tests")
    parser.add_argument("--workflow-cases", action="store_true", help="run the strict negative-control matrix through the real CLIs")
    args = parser.parse_args(argv)
    if args.workflow_cases:
        return workflow_cases()
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
