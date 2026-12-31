#!/usr/bin/env python3
"""Existing maintenance scheduled-task handoff verification (SQR-451).

This verifier is **read-only and offline**.  It never touches a scheduler, a
plist/cron fragment, a configuration file or a repository; it compares the
observed records in an independently produced trust plan against the frozen
per-phase bindings, states, trigger observation interval and interruption/retry
scenarios in ``tests/fixtures/sqr451_maintenance.json``.

Acceptance mode
---------------
Exactly one of ``--offline-replay`` or ``--live-acceptance`` is required.
``--live-acceptance`` is **unconditionally refused** (``R-LIVE-VERIFIER-NOT-WIRED``):
no independent live provenance verifier is wired into this offline tool, so the supplied
``authenticated``/``synthetic``/``authority``/``signer_id``/``signature_ref`` metadata can
never authorize live acceptance.  The synthetic-rejection findings are still emitted as
additional diagnostics.

Modes
-----
``--inventory``
    The multiset of actually scheduled bindings must equal the independent
    roster, preserving the same-repository / different-directory distinction and
    the file-not-loaded distinction.

``--quiesce``
    At stop-signoff the set of related old tasks that are still triggerable or
    still executing must be empty.

``--readonly``
    The read-only preflight period must show zero writes to the inspected
    repository, configuration and scheduler registry.

``--settings``
    Post-swap schedule definitions and configuration diffs must match the
    per-item approval exactly, including original value, target value and order.

``--trigger``
    Every enabled execution must fall inside the frozen observation interval,
    after quiescence and approved rebinding and at or before the evaluation
    instant; a task that must stay stopped may not carry any trigger evidence.

``--recover``
    Every originally registered task must end in the state of the independent
    recovery table, replayed by its original id, with the mandatory frozen
    interruption scenario, independent interruption and replay evidence and a
    retry count inside the frozen bounds.  The record must additionally be bound
    to the frozen ``registration_id`` and ``interrupted_attempt`` of its original
    registration, its interruption and replay evidence references must equal the
    frozen references for that registration/scenario/attempt sequence
    (``R-RECOVER-REGISTRATION``, ``R-RECOVER-ATTEMPT``,
    ``R-RECOVER-EVIDENCE-BINDING``), and the interruption must not precede the
    applicable handoff boundary taken from the independent quiescence signoff
    (``R-RECOVER-HANDOFF``).

``--trigger`` additionally joins each execution record to the **independent
quiescence signoff** and to the independently recorded settings approval by
original task identity: the approved stop boundary must precede quiescence,
rebinding and execution (``R-TRIGGER-QUIESCENCE``) and a task that must trigger
must carry an approved settings diff (``R-TRIGGER-SETTINGS-APPROVAL``).

Every mode additionally runs the complete-plan gate.

Every mode additionally runs the complete-plan gate, which now:
* recomputes the canonical plan digest, the approved-artifact-roster digest and every
  per-key observation digest over the **actual submitted content** and requires the plan
  bindings and every receipt binding to equal those recomputed values;
* derives the **mandatory predecessor round** from the authoritative frozen phase ordering,
  requires complete prior-round revocations for every later phase and requires a closed
  ``recalibration`` block (``R-PHASE-PREDECESSOR``, ``R-REVOCATION-COVERAGE``,
  ``R-RECALIBRATION``);
* binds ``phase_started_at`` and ``as_of`` to the independently frozen
  ``offline_replay_context`` (``R-REPLAY-CONTEXT``);
* validates that every declared card section is an object holding exactly its frozen mode
  containers with closed nested schemas (``R-PLAN-SECTION``);
* derives ``credentials_ok`` from **all** credential findings, so schema and evidence-ref
  failures also activate ``R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE`` and
  ``R-EXIT-WITH-INVALID-EVIDENCE``;
* validates the original roster lists (object type, canonical id, duplicates) **before**
  indexing them.

Exit codes: 0 = every requested mode passed, 2 = usage error, 3 = fail-closed
rejection, 4 = unreadable/invalid input (fixture or plan file).  Exit 4 always prints a
pinned classification on stderr as ``INPUT ERROR [<CODE>] ...`` with one of
``INPUT-MISSING``, ``INPUT-UNREADABLE``, ``INPUT-UTF8``, ``INPUT-JSON``,
``INPUT-DUPLICATE-KEY``, ``INPUT-NONSTANDARD-CONSTANT`` or ``INPUT-SCHEMA``.
Round 4 contract changes
------------------------
* ``--trigger`` joins each required execution strictly to the task's frozen
  ``program`` rebinding approval (task, ``field == "program"``, ``from``, ``to``
  and the frozen ``approval_id``).  An unrelated approved settings diff for the
  same task can no longer authorize the trigger check
  (``R-TRIGGER-SETTINGS-APPROVAL``).
* ``--settings`` requires the submitted ``approval_id`` to equal the frozen
  approval identity for that task and field (``R-SETTINGS-UNAPPROVED``).
* ``--trigger`` and ``--recover`` consume **one** shared validated quiescence
  index: unique canonical original-task identity, a usable in-phase
  ``signoff_at``, ``still_running: false`` and ``still_triggerable: false``
  (``R-TRIGGER-QUIESCENCE`` / ``R-RECOVER-HANDOFF``).
* The shared structural gate enforces the required member type of every member
  of every known mode container (``R-PLAN-SECTION``).
* The reported ``receipts_ok`` metric is derived from every receipt-evidence
  outcome and feeds the public-write and public-exit diagnostics.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

EXIT_OK, EXIT_USAGE, EXIT_REJECTED, EXIT_INPUT = 0, 2, 3, 4
PLAN_SCHEMA = "libra-sqr-trust-plan/1"
CARD = "SQR-451"
FIXTURE_SCHEMA = "libra-sqr451-maintenance/1"
CARD_MODES: Tuple[str, ...] = ("inventory", "quiesce", "readonly", "recover", "settings", "trigger")
TESTS_DIR = Path(__file__).resolve().parent
DEFAULT_FIXTURE = TESTS_DIR / "fixtures" / "sqr451_maintenance.json"
POLICY_FIXTURE_PATH = TESTS_DIR / "fixtures" / "sqr235_trust.json"
POLICY_FIXTURE_SCHEMA = "libra-sqr235-trust/1"
CARD_FIXTURES: Dict[str, Tuple[str, Path]] = {
    "SQR-235": ("libra-sqr235-trust/1", TESTS_DIR / "fixtures" / "sqr235_trust.json"),
    "SQR-245": ("libra-sqr245-upgrade/1", TESTS_DIR / "fixtures" / "sqr245_upgrade.json"),
    "SQR-451": ("libra-sqr451-maintenance/1", TESTS_DIR / "fixtures" / "sqr451_maintenance.json"),
    "SQR-460": ("libra-sqr460-stdio-hosts/1", TESTS_DIR / "fixtures" / "sqr460_stdio_hosts.json"),
}
CARD_SECTION_KEYS: Dict[str, str] = {
    "SQR-235": "sqr235",
    "SQR-245": "sqr245",
    "SQR-451": "sqr451",
    "SQR-460": "sqr460",
}
# Frozen mode -> plan container mapping and the closed key set of every container.
CARD_MODE_CONTAINERS: Dict[str, Dict[str, str]] = {
    "SQR-235": {"install": "install", "protocol-matrix": "protocol_matrix", "window": "windows"},
    "SQR-245": {"external": "external", "beta-stable": "beta_stable", "locked": "locked", "restore": "restore"},
    "SQR-451": {
        "inventory": "inventory",
        "quiesce": "quiesce",
        "readonly": "readonly",
        "settings": "settings",
        "trigger": "trigger",
        "recover": "recover",
    },
    "SQR-460": {
        "launch": "launch",
        "drain": "drain",
        "negotiate": "negotiate",
        "read": "read",
        "write": "write",
        "restart": "restart",
    },
}
CARD_MODE_CONTAINER_KEYS: Dict[Tuple[str, str], Tuple[str, ...]] = {
    ("SQR-235", "install"): ("attempts", "original_generation_verifications"),
    ("SQR-235", "protocol-matrix"): (
        "self_reported_version_used_for_acceptance",
        "visa",
        "actual_manifest",
        "execution_observations",
        "group_denominators",
        "old_label_separation",
    ),
    ("SQR-235", "window"): ("rounds",),
    ("SQR-245", "external"): (
        "self_reported_version_used_for_acceptance",
        "records",
        "launch_entries",
        "old_label_separation",
    ),
    ("SQR-245", "beta-stable"): ("records",),
    ("SQR-245", "locked"): ("records",),
    ("SQR-245", "restore"): ("records",),
    ("SQR-451", "inventory"): ("bindings",),
    ("SQR-451", "quiesce"): ("records",),
    ("SQR-451", "readonly"): ("inspected", "period", "writes"),
    ("SQR-451", "settings"): ("diffs",),
    ("SQR-451", "trigger"): ("observation_start", "executions"),
    ("SQR-451", "recover"): ("records",),
    ("SQR-460", "launch"): ("bindings",),
    ("SQR-460", "drain"): ("records",),
    ("SQR-460", "negotiate"): ("records",),
    ("SQR-460", "read"): ("records",),
    ("SQR-460", "write"): ("records",),
    ("SQR-460", "restart"): ("records",),
}
# The required observation type of every member of a known mode container.  A
# container that declares the right key with the wrong type (for example a null
# record list) is structurally incomplete and must fail closed before any
# individual mode evaluator runs.
CARD_MODE_CONTAINER_MEMBER_TYPES: Dict[Tuple[str, str], Dict[str, type]] = {
    ("SQR-235", "install"): {"attempts": list, "original_generation_verifications": list},
    ("SQR-235", "protocol-matrix"): {
        "self_reported_version_used_for_acceptance": bool,
        "visa": list,
        "actual_manifest": dict,
        "execution_observations": list,
        "group_denominators": dict,
        "old_label_separation": dict,
    },
    ("SQR-235", "window"): {"rounds": list},
    ("SQR-245", "external"): {
        "self_reported_version_used_for_acceptance": bool,
        "records": list,
        "launch_entries": list,
        "old_label_separation": dict,
    },
    ("SQR-245", "beta-stable"): {"records": list},
    ("SQR-245", "locked"): {"records": list},
    ("SQR-245", "restore"): {"records": list},
    ("SQR-451", "inventory"): {"bindings": list},
    ("SQR-451", "quiesce"): {"records": list},
    ("SQR-451", "readonly"): {"inspected": list, "period": dict, "writes": list},
    ("SQR-451", "settings"): {"diffs": list},
    ("SQR-451", "trigger"): {"observation_start": str, "executions": list},
    ("SQR-451", "recover"): {"records": list},
    ("SQR-460", "launch"): {"bindings": list},
    ("SQR-460", "drain"): {"records": list},
    ("SQR-460", "negotiate"): {"records": list},
    ("SQR-460", "read"): {"records": list},
    ("SQR-460", "write"): {"records": list},
    ("SQR-460", "restart"): {"records": list},
}

# The required element type of every known observation-object list member.  A
# collection that declares the right outer type may still carry an absent (null)
# or non-object element; such a record is structurally incomplete and must fail
# closed in the shared gate exactly as it does in the dedicated mode evaluator,
# so a receipt can never qualify an observation list that contains no record.
CARD_MODE_CONTAINER_MEMBER_ELEMENT_TYPES: Dict[Tuple[str, str], Dict[str, type]] = {
    ("SQR-235", "install"): {"attempts": dict, "original_generation_verifications": dict},
    ("SQR-235", "protocol-matrix"): {"visa": dict, "execution_observations": dict},
    ("SQR-235", "window"): {"rounds": dict},
    ("SQR-245", "external"): {"records": dict, "launch_entries": dict},
    ("SQR-245", "beta-stable"): {"records": dict},
    ("SQR-245", "locked"): {"records": dict},
    ("SQR-245", "restore"): {"records": dict},
    ("SQR-451", "inventory"): {"bindings": dict},
    ("SQR-451", "quiesce"): {"records": dict},
    ("SQR-451", "readonly"): {"inspected": str, "writes": dict},
    ("SQR-451", "settings"): {"diffs": dict},
    ("SQR-451", "trigger"): {"executions": dict},
    ("SQR-451", "recover"): {"records": dict},
    ("SQR-460", "launch"): {"bindings": dict},
    ("SQR-460", "drain"): {"records": dict},
    ("SQR-460", "negotiate"): {"records": dict},
    ("SQR-460", "read"): {"records": dict},
    ("SQR-460", "write"): {"records": dict},
    ("SQR-460", "restart"): {"records": dict},
}

# Every grammar below is applied with ``fullmatch`` so a trailing newline (or any
# other control character) can never slip through an end anchor.
ISO_RE = re.compile(
    r"([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9]{2})(\.[0-9]{1,6})?"
    r"(Z|[+-][0-9]{2}:[0-9]{2})"
)
CANONICAL_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}")
DIGEST_RE = re.compile(r"sha256:[0-9a-f]{64}")
PATH_RE = re.compile(r"(/|[A-Za-z]:/)")
# Strict ASCII release version: exactly three numeric components, no leading
# zeroes, and only the supported `-beta.<N>` prerelease suffix.  Every numeric
# component is spelled `[0-9]` (never `\d`, which is Unicode-aware in Python), so a
# non-ASCII decimal digit can never satisfy the grammar and then be converted by
# `int()`.  The same grammar backs every strict version validator in this file, so
# no two consumers can disagree about a release identity.
_NUMERIC_COMPONENT = r"(?:0|[1-9][0-9]*)"
SEMVER_RE = re.compile(
    rf"({_NUMERIC_COMPONENT})\.({_NUMERIC_COMPONENT})\.({_NUMERIC_COMPONENT})"
    rf"(?:-beta\.({_NUMERIC_COMPONENT}))?"
)
# Evidence-reference components are lowercase identifiers only.
EVIDENCE_COMPONENT_RE = re.compile(r"[a-z0-9][a-z0-9._-]{0,63}")
CONTROL_CHARACTER_RE = re.compile(r"[\x00-\x1f\x7f]")
APPROVED_EVIDENCE_SCHEMES = ("controlled", "ledger")
FORBIDDEN_EVIDENCE_COMPONENTS = frozenset(
    {
        "appdata",
        "authorization",
        "bearer",
        "cookie",
        "credential",
        "credentials",
        "home",
        "host",
        "hosts",
        "key",
        "keys",
        "password",
        "private",
        "secret",
        "secrets",
        "session",
        "sessions",
        "temp",
        "tmp",
        "token",
        "tokens",
        "transcript",
        "user",
        "users",
    }
)
SECRET_FIELD_NAMES = frozenset(
    {
        "token",
        "tokens",
        "secret",
        "secrets",
        "password",
        "passwd",
        "credential",
        "credentials",
        "api_key",
        "apikey",
        "access_token",
        "refresh_token",
        "private_key",
        "session_body",
        "session_text",
        "transcript",
        "conversation",
        "private_settings",
        "host_settings",
        "authorization",
        "cookie",
    }
)
SECRET_VALUE_RE = re.compile(
    r"(-----BEGIN [A-Z ]*PRIVATE KEY-----|Bearer\s+[A-Za-z0-9._\-]{8,}"
    r"|gh[pousr]_[A-Za-z0-9]{16,}|sk-[A-Za-z0-9]{16,}|AKIA[0-9A-Z]{12,})"
)

PLAN_REQUIRED_KEYS: Tuple[str, ...] = (
    "schema",
    "plan_id",
    "as_of",
    "phase",
    "phase_started_at",
    "synthetic",
    "previous_phase",
    "recalibration",
    "cards",
    "credentials",
    "public_writes",
    "exit_table",
    "observed_exits",
    "receipts",
    "bindings",
    "revocations",
)
PLAN_PERMITTED_KEYS: Tuple[str, ...] = PLAN_REQUIRED_KEYS + (
    "sqr235",
    "sqr245",
    "sqr451",
    "sqr460",
)
# The receipt-evidence rule family, retained for cross-reference.  It is NOT the
# source of truth for the reported receipt status: `complete_plan_gate` derives
# `receipts_ok` from the explicit outcome of every receipt-evidence validation
# stage (replay context, phase identity, provenance, structure, predecessor,
# recalibration, revocations, recomputed bindings and per-receipt checks), so a
# newly added receipt-evidence rule can never be silently omitted from it.
RECEIPT_EVIDENCE_CODES: Tuple[str, ...] = (
    "R-PHASE-PREDECESSOR",
    "R-RECALIBRATION",
    "R-REPLAY-CONTEXT",
    "R-REVOCATION-SCHEMA",
    "R-REVOCATION-COVERAGE",
    "R-REVOCATION-WINDOW",
    "R-PLAN-BINDINGS",
    "R-PLAN-OBSERVATION-DIGESTS",
    "R-RECEIPT-BINDINGS",
    "R-RECEIPT-SCHEMA",
    "R-RECEIPT-KEY",
    "R-RECEIPT-KEYS",
    "R-RECEIPT-UNEXPECTED-KEY",
    "R-RECEIPT-REVOKED",
    "R-RECEIPT-UNDECLARED-CARD",
    "R-RECEIPT-FIELDS",
    "R-RECEIPT-PHASE",
    "R-RECEIPT-PREFIX",
    "R-RECEIPT-IDENTITY",
    "R-RECEIPT-INDEPENDENCE",
    "R-RECEIPT-APPROVAL",
    "R-RECEIPT-FRESHNESS",
    "R-RECEIPT-EXPIRY",
    "R-RECEIPT-EVIDENCE",
    "R-RECEIPT-PROVENANCE",
    "R-RECEIPT-SECRET",
)
RECEIPT_EVIDENCE_CODE_SET = frozenset(RECEIPT_EVIDENCE_CODES)
RECEIPT_REQUIRED_KEYS: Tuple[str, ...] = (
    "key",
    "card",
    "mode",
    "subject",
    "phase",
    "observer_id",
    "executor_id",
    "independent",
    "approved",
    "signed_at",
    "expires_at",
    "evidence_ref",
    "bindings",
    "provenance",
)
RECEIPT_PERMITTED_KEYS: Tuple[str, ...] = RECEIPT_REQUIRED_KEYS + ("zero_write",)
BINDINGS_KEYS: Tuple[str, ...] = (
    "plan_id",
    "plan_digest",
    "artifact_digest",
    "observation_digest",
    "policy_digest",
)
PROVENANCE_KEYS: Tuple[str, ...] = (
    "authenticated",
    "authority",
    "signer_id",
    "signature_ref",
    "synthetic",
)
CREDENTIAL_KEYS: Tuple[str, ...] = ("id", "valid", "evidence_ref")
REVOCATION_KEYS: Tuple[str, ...] = ("key", "revoked_at", "reason", "authority_ref")
EXIT_TABLE_KEYS: Tuple[str, ...] = ("authorization", "steps")
EXIT_AUTHORIZATION_KEYS: Tuple[str, ...] = ("authority_id", "approval_id", "policy_digest")
EXIT_STEP_KEYS: Tuple[str, ...] = ("step", "allowed_exits")
OBSERVED_EXIT_KEYS: Tuple[str, ...] = ("step", "exit")
PUBLIC_WRITE_KEYS: Tuple[str, ...] = ("id", "step", "exit", "kind")
PLAN_BINDINGS_KEYS: Tuple[str, ...] = ("plan_digest", "artifact_digest", "observation_digests")
RECALIBRATION_KEYS: Tuple[str, ...] = ("previous_phase", "recalibrated", "completed_before", "approval_id")


class InputError(Exception):
    """A required input is missing, unreadable or of the wrong schema (exit 4)."""

    def __init__(self, message: str, code: str = "INPUT-ERROR") -> None:
        super().__init__(message)
        self.code = code


class _JsonReject(ValueError):
    """A JSON decoding rejection carrying a stable input-error classification."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


# --------------------------------------------------------------------------- #
# Value helpers
# --------------------------------------------------------------------------- #


def parse_iso(value: Any) -> Optional[datetime]:
    """Parse a strict ISO-8601 timestamp with an explicit, in-range UTC offset."""
    if not isinstance(value, str):
        return None
    if CONTROL_CHARACTER_RE.search(value):
        return None
    match = ISO_RE.fullmatch(value.strip())
    if not match:
        return None
    try:
        year, month, day, hour, minute, second = (int(match.group(index)) for index in range(1, 7))
        fraction = match.group(7)
        micro = int(round(float(fraction) * 1_000_000)) if fraction else 0
        offset = match.group(8)
        if offset == "Z":
            tzinfo = timezone.utc
        else:
            sign = 1 if offset[0] == "+" else -1
            offset_hours = int(offset[1:3])
            offset_minutes = int(offset[4:6])
            if offset_hours > 23 or offset_minutes > 59:
                return None
            tzinfo = timezone(sign * timedelta(hours=offset_hours, minutes=offset_minutes))
        return datetime(year, month, day, hour, minute, second, micro, tzinfo=tzinfo)
    except (ValueError, OverflowError):
        return None


def canonical_id(value: Any) -> Optional[str]:
    """A canonical identifier: no surrounding whitespace, no normalization needed."""
    if not isinstance(value, str) or not value or value != value.strip():
        return None
    if CONTROL_CHARACTER_RE.search(value):
        return None
    if not CANONICAL_ID_RE.fullmatch(value):
        return None
    return value


def canonical_path(value: Any) -> Optional[str]:
    """A canonical absolute path: no empty, `.` or `..` components, no backslashes."""
    if not isinstance(value, str) or not value or value != value.strip():
        return None
    if "\\" in value or "//" in value or not PATH_RE.match(value):
        return None
    if CONTROL_CHARACTER_RE.search(value):
        return None
    if value.endswith("/"):
        return None
    body = value[2:] if re.match(r"^[A-Za-z]:/", value) else value
    components = [item for item in body.split("/") if item != ""]
    if not components:
        return None
    for component in components:
        if component in (".", ".."):
            return None
    return value


def path_within(child: Any, parent: Any) -> bool:
    """Component-aware containment (never a textual prefix comparison)."""
    resolved_child = canonical_path(child)
    resolved_parent = canonical_path(parent)
    if resolved_child is None or resolved_parent is None:
        return False
    child_parts = resolved_child.split("/")
    parent_parts = resolved_parent.split("/")
    return len(child_parts) > len(parent_parts) and child_parts[: len(parent_parts)] == parent_parts


def digest_ok(value: Any) -> bool:
    """A whole-string sha256 digest reference; control characters never pass."""
    if not isinstance(value, str) or CONTROL_CHARACTER_RE.search(value):
        return False
    return bool(DIGEST_RE.fullmatch(value))


def semver_tuple(value: Any) -> Optional[Tuple[int, int, int, int, int]]:
    """A strict ASCII release comparison key that preserves prerelease precedence.

    The returned key is ``(major, minor, patch, release_rank, beta_number)``:

    * a stable release returns ``(major, minor, patch, 1, 0)``;
    * a ``-beta.<N>`` prerelease returns ``(major, minor, patch, 0, N)``.

    The fourth component orders a stable release strictly above **every**
    prerelease of the same numeric release, and the fifth component compares
    beta sequence numbers numerically, so
    ``0.30.0-beta.1 < 0.30.0-beta.2 < 0.30.0`` holds.  Discarding the prerelease
    suffix (the previous three-component key) made a stable-to-beta regression
    indistinguishable from a non-decreasing watermark.

    Rejects leading zeroes, surrounding whitespace, control characters, any
    non-ASCII decimal digit and every component count other than exactly three.
    """
    if not isinstance(value, str) or CONTROL_CHARACTER_RE.search(value):
        return None
    if value != value.strip():
        return None
    match = SEMVER_RE.fullmatch(value)
    if not match:
        return None
    major, minor, patch = int(match.group(1)), int(match.group(2)), int(match.group(3))
    beta = match.group(4)
    if beta is None:
        return major, minor, patch, 1, 0
    return major, minor, patch, 0, int(beta)


def evidence_ref_problem(value: Any) -> Optional[str]:
    """Why a reference is not an approved redacted reference (never echoes the value)."""
    if not isinstance(value, str):
        return "must be a string"
    if CONTROL_CHARACTER_RE.search(value):
        return "must not carry control characters"
    if not value or value != value.strip():
        return "must be a non-empty string without surrounding whitespace"
    if len(value) > 200:
        return "is longer than the 200 character limit"
    if DIGEST_RE.fullmatch(value):
        return None
    if "://" not in value:
        return "must use an approved scheme (controlled://, ledger://) or a sha256 digest"
    scheme, _, remainder = value.partition("://")
    if scheme not in APPROVED_EVIDENCE_SCHEMES:
        return "uses a scheme that is not approved"
    if not remainder:
        return "carries no reference components"
    components = remainder.split("/")
    if not 2 <= len(components) <= 4:
        return "must carry between 2 and 4 reference components"
    for component in components:
        if not EVIDENCE_COMPONENT_RE.fullmatch(component):
            return "carries a component that is not an approved lowercase identifier"
        if component in FORBIDDEN_EVIDENCE_COMPONENTS:
            return "carries a component that may expose private host material"
    return None


def fixture_digest(fixture: Dict[str, Any]) -> str:
    canonical = json.dumps(fixture, sort_keys=True, separators=(",", ":"), ensure_ascii=True)
    return "sha256:" + hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def canonical_content_digest(value: Any) -> str:
    """Deterministic canonical content digest (never derived from a label alone)."""
    canonical = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True)
    return "sha256:" + hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def plan_body(plan: Dict[str, Any]) -> Dict[str, Any]:
    """The plan's substantive content, without the self-referential binding blocks."""
    body = {key: value for key, value in plan.items() if key != "bindings"}
    receipts = body.get("receipts")
    if isinstance(receipts, list):
        body["receipts"] = [
            {key: value for key, value in item.items() if key != "bindings"} if isinstance(item, dict) else item
            for item in receipts
        ]
    return body


def plan_content_digest(plan: Dict[str, Any]) -> str:
    """Recomputed digest over the actual plan content (never the plan's own claim)."""
    return canonical_content_digest(plan_body(plan))


ARTIFACT_FIELD_NAMES: Tuple[str, ...] = (
    "actual_manifest",
    "approved_path",
    "artifact_bytes",
    "candidate_dirs",
    "entries",
    "evidence_ref",
    "expected_files",
    "format",
    "forwarding",
    "observed_program",
    "program",
    "resolved_dir",
    "transitional_artifact",
    "writes",
)


def artifact_roster(plan: Dict[str, Any]) -> List[Tuple[str, Any]]:
    """Deterministic ``(json path, value)`` roster of every declared artifact identity."""
    leaves: List[Tuple[str, Any]] = []

    def walk(node: Any, path: str, in_artifact: bool) -> None:
        if isinstance(node, dict):
            for key in sorted(node):
                walk(node[key], f"{path}/{key}", in_artifact or key in ARTIFACT_FIELD_NAMES)
        elif isinstance(node, list):
            for index, item in enumerate(node):
                walk(item, f"{path}/{index}", in_artifact)
        elif in_artifact:
            leaves.append((path, node))

    walk(plan_body(plan), "", False)
    leaves.sort(key=lambda item: item[0])
    return leaves


def artifact_content_digest(plan: Dict[str, Any]) -> str:
    """Recomputed digest over the approved artifact roster derived from the plan."""
    return canonical_content_digest(artifact_roster(plan))


def observation_content_digest(
    plan: Dict[str, Any],
    key: str,
    card: str,
    mode: str,
    subject: str,
    phase: str,
) -> Optional[str]:
    """Recomputed digest over the actual submitted observation behind one receipt key."""
    section_key = CARD_SECTION_KEYS.get(card)
    container_key = CARD_MODE_CONTAINERS.get(card, {}).get(mode)
    if section_key is None or container_key is None:
        return None
    section = plan.get(section_key)
    if not isinstance(section, dict):
        return None
    return canonical_content_digest(
        {
            "key": key,
            "card": card,
            "mode": mode,
            "subject": subject,
            "phase": phase,
            "content": section.get(container_key),
        }
    )


# --------------------------------------------------------------------------- #
# Input loading (strict JSON, controlled encoding failures)
# --------------------------------------------------------------------------- #


def read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError as exc:
        raise InputError(f"missing file: {path}", "INPUT-MISSING") from exc
    except UnicodeDecodeError as exc:
        raise InputError(f"file is not valid UTF-8: {path}", "INPUT-UTF8") from exc
    except OSError as exc:
        raise InputError(f"unreadable file: {path}: {exc}", "INPUT-UNREADABLE") from exc


def read_stdin_text() -> str:
    try:
        data = sys.stdin.buffer.read()
    except (OSError, ValueError) as exc:
        raise InputError(f"stdin is unreadable: {exc}", "INPUT-UNREADABLE") from exc
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise InputError("stdin is not valid UTF-8", "INPUT-UTF8") from exc


def _reject_duplicate_keys(pairs: Sequence[Tuple[str, Any]]) -> Dict[str, Any]:
    result: Dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise _JsonReject("INPUT-DUPLICATE-KEY", f"duplicate object key {key!r}")
        result[key] = value
    return result


def _reject_constant(name: str) -> Any:
    raise _JsonReject("INPUT-NONSTANDARD-CONSTANT", f"nonstandard numeric constant {name!r} is not allowed")


def load_json_text(text: str, what: str, source: str) -> Any:
    try:
        return json.loads(
            text,
            object_pairs_hook=_reject_duplicate_keys,
            parse_constant=_reject_constant,
        )
    except _JsonReject as exc:
        raise InputError(f"{what} is not valid JSON ({source}): {exc}", exc.code) from exc
    except ValueError as exc:
        raise InputError(f"{what} is not valid JSON ({source}): {exc}", "INPUT-JSON") from exc


def load_json_file(path: Path, what: str) -> Any:
    return load_json_text(read_text(path), what, str(path))


def load_fixture(path: Path, schema: str, what: str = "fixture") -> Dict[str, Any]:
    data = load_json_file(path, what)
    if not isinstance(data, dict) or data.get("schema") != schema:
        raise InputError(f"{what} schema must be {schema!r}: {path}", "INPUT-SCHEMA")
    return data


def load_plan(argument: str) -> Dict[str, Any]:
    """Load the trust plan from a path or from stdin (``-``)."""
    if argument == "-":
        text = read_stdin_text()
        source = "<stdin>"
    else:
        path = Path(argument)
        text = read_text(path)
        source = str(path)
    data = load_json_text(text, "trust plan", source)
    if not isinstance(data, dict) or data.get("schema") != PLAN_SCHEMA:
        raise InputError(f"trust plan schema must be {PLAN_SCHEMA!r}: {source}", "INPUT-SCHEMA")
    return data


def scan_secrets(value: Any, path: str, findings: List[str], code: str) -> None:
    """Reject private host data (credentials, session bodies, transcripts)."""
    if isinstance(value, dict):
        for key, item in value.items():
            if isinstance(key, str) and key.strip().lower() in SECRET_FIELD_NAMES:
                findings.append(f"[{code}] {path}.{key}: carries a forbidden private field name")
            scan_secrets(item, f"{path}.{key}", findings, code)
    elif isinstance(value, list):
        for index, item in enumerate(value):
            scan_secrets(item, f"{path}[{index}]", findings, code)
    elif isinstance(value, str) and SECRET_VALUE_RE.search(value):
        findings.append(f"[{code}] {path}: value looks like a credential")


# --------------------------------------------------------------------------- #
# Report
# --------------------------------------------------------------------------- #


class Report:
    """Accumulates fail-closed, rule-coded findings for one (card, mode) evaluation."""

    def __init__(self, card: str, mode: str) -> None:
        self.card = card
        self.mode = mode
        self.findings: List[str] = []
        self.metrics: Dict[str, Any] = {}

    @property
    def ok(self) -> bool:
        return not self.findings

    @property
    def codes(self) -> List[str]:
        return [finding.split("]", 1)[0].lstrip("[") for finding in self.findings]

    def add(self, message: str, code: str = "UNCLASSIFIED") -> None:
        self.findings.append(f"[{code}] {message}")

    def extend(self, findings: Sequence[str]) -> None:
        self.findings.extend(findings)

    def mapping(self, value: Any, ctx: str, code: str = "SCHEMA-OBJECT") -> Dict[str, Any]:
        if not isinstance(value, dict):
            self.add(f"{ctx}: expected an object, got {type(value).__name__}", code)
            return {}
        return value

    def sequence(self, value: Any, ctx: str, code: str = "SCHEMA-LIST") -> List[Any]:
        if not isinstance(value, list):
            self.add(f"{ctx}: expected a list, got {type(value).__name__}", code)
            return []
        return value

    def string(self, obj: Any, field: str, ctx: str, code: str = "SCHEMA-STRING") -> str:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return ""
        value = obj.get(field)
        if not isinstance(value, str) or not value.strip():
            self.add(f"{ctx}: `{field}` must be a non-empty string", code)
            return ""
        return value

    def canonical(self, obj: Any, field: str, ctx: str, code: str) -> str:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return ""
        value = canonical_id(obj.get(field))
        if value is None:
            self.add(f"{ctx}: `{field}` must be a canonical identifier", code)
            return ""
        return value

    def flag(self, obj: Any, field: str, expected: bool, ctx: str, code: str = "SCHEMA-BOOLEAN") -> bool:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return not expected
        value = obj.get(field)
        if not isinstance(value, bool):
            self.add(f"{ctx}: `{field}` must be a boolean (missing or non-boolean fails closed)", code)
            return not expected
        if value is not expected:
            self.add(f"{ctx}: `{field}` must be exactly {str(expected).lower()}", code)
            return not expected
        return value

    def integer(
        self,
        obj: Any,
        field: str,
        ctx: str,
        minimum: Optional[int] = None,
        maximum: Optional[int] = None,
        code: str = "SCHEMA-INTEGER",
    ) -> int:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return -1
        value = obj.get(field)
        if isinstance(value, bool) or not isinstance(value, int):
            self.add(f"{ctx}: `{field}` must be an integer", code)
            return -1
        if minimum is not None and value < minimum:
            self.add(f"{ctx}: `{field}` must be >= {minimum} (got {value})", code)
        if maximum is not None and value > maximum:
            self.add(f"{ctx}: `{field}` must be <= {maximum} (got {value})", code)
        return value

    def string_list(
        self,
        obj: Any,
        field: str,
        ctx: str,
        allow_empty: bool = False,
        code: str = "SCHEMA-STRING-LIST",
    ) -> List[str]:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return []
        value = obj.get(field)
        if not isinstance(value, list):
            self.add(f"{ctx}: `{field}` must be a list of strings", code)
            return []
        if not all(isinstance(item, str) and item.strip() for item in value):
            self.add(f"{ctx}: `{field}` must contain only non-empty strings", code)
            return []
        if not value and not allow_empty:
            self.add(f"{ctx}: `{field}` must not be empty", code)
        return list(value)

    def timestamp(self, obj: Any, field: str, ctx: str, code: str = "SCHEMA-TIMESTAMP") -> Optional[datetime]:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return None
        parsed = parse_iso(obj.get(field))
        if parsed is None:
            self.add(
                f"{ctx}: `{field}` must be an ISO-8601 timestamp with an explicit in-range UTC offset",
                code,
            )
        return parsed

    def evidence(self, obj: Any, field: str, ctx: str, code: str) -> str:
        if not isinstance(obj, dict):
            self.add(f"{ctx}: expected an object holding `{field}`", code)
            return ""
        problem = evidence_ref_problem(obj.get(field))
        if problem is not None:
            self.add(f"{ctx}: `{field}` {problem}", code)
            return ""
        return str(obj.get(field))

    def closed(
        self,
        value: Any,
        ctx: str,
        required: Sequence[str],
        permitted: Sequence[str],
        code: str,
    ) -> Dict[str, Any]:
        if not isinstance(value, dict):
            self.add(f"{ctx}: expected an object, got {type(value).__name__}", code)
            return {}
        missing = sorted(set(required) - set(value))
        extra = sorted(set(value) - set(permitted))
        if missing:
            self.add(f"{ctx}: missing required field(s) {missing!r}", code)
        if extra:
            self.add(f"{ctx}: undeclared field(s) {extra!r}", code)
        return value

    def as_dict(self) -> Dict[str, Any]:
        return {
            "card": self.card,
            "mode": self.mode,
            "ok": self.ok,
            "codes": self.codes,
            "findings": list(self.findings),
            "metrics": dict(self.metrics),
        }


def add_problems(
    report: Report,
    problems: Sequence[str],
    default_code: str,
    prefix: str = "",
) -> None:
    """Add fixture problems, honouring an inline ``[CODE] `` prefix when present."""
    for problem in problems:
        code = default_code
        message = problem
        if message.startswith("["):
            head, separator, rest = message[1:].partition("] ")
            if separator and rest:
                code, message = head, rest
        report.add(f"{prefix}{message}", code)


def compare_multiset(
    report: Report,
    expected: Sequence[Any],
    observed: Sequence[Any],
    what: str,
    code: str,
    echo: bool = True,
) -> bool:
    """Multiset (not set) equality; duplicates on either side are reported."""
    want = collections.Counter(expected)
    have = collections.Counter(observed)
    if want == have:
        return True
    if echo:
        missing = sorted((want - have).elements(), key=repr)
        extra = sorted((have - want).elements(), key=repr)
        parts = []
        if missing:
            parts.append(f"missing {missing!r}")
        if extra:
            parts.append(f"unexpected {extra!r}")
        detail = f" ({'; '.join(parts)})"
    else:
        detail = f" (missing {sum((want - have).values())}, unexpected {sum((have - want).values())})"
    report.add(f"{what}: multiset mismatch{detail}", code)
    return False


def index_roster(
    value: Any,
    ctx: str,
    code: str,
    id_field: str = "id",
) -> Tuple[Dict[str, Dict[str, Any]], List[str]]:
    """Validate the ORIGINAL roster list (type, canonical id, duplicates) before indexing it.

    Indexing first would let a duplicated or conflicting roster entry collapse into a
    single expected entry and silently reduce independently required coverage.
    """
    problems: List[str] = []
    index: Dict[str, Dict[str, Any]] = {}
    if not isinstance(value, list) or not value:
        problems.append(f"[{code}] {ctx}: must be a non-empty list of objects")
        return index, problems
    seen: List[str] = []
    for position, item in enumerate(value):
        item_ctx = f"{ctx}[{position}]"
        if not isinstance(item, dict):
            problems.append(f"[{code}] {item_ctx}: must be an object")
            continue
        identifier = canonical_id(item.get(id_field))
        if identifier is None:
            problems.append(f"[{code}] {item_ctx}: `{id_field}` must be a canonical identifier")
            continue
        if identifier in seen:
            problems.append(f"[{code}] {item_ctx}: duplicated roster id {identifier!r}")
            continue
        seen.append(identifier)
        index[identifier] = item
    return index, problems


# --------------------------------------------------------------------------- #
# Receipt-key derivation (identical in the hub and in every standalone verifier)
# --------------------------------------------------------------------------- #


def parse_receipt_key(key: Any) -> Optional[Tuple[str, str, str, str]]:
    if not isinstance(key, str):
        return None
    parts = key.split(":")
    if len(parts) != 4 or not all(parts):
        return None
    return parts[0], parts[1], parts[2], parts[3]


def fixture_subject_entries(fixture: Dict[str, Any], mode: str) -> List[Tuple[str, Tuple[str, ...]]]:
    """``[(subject id, applicable phases)]`` declared by a fixture for ``mode``."""
    subjects = fixture.get("receipt_subjects")
    if not isinstance(subjects, dict):
        return []
    items = subjects.get(mode)
    if not isinstance(items, list):
        return []
    entries: List[Tuple[str, Tuple[str, ...]]] = []
    for item in items:
        if not isinstance(item, dict):
            continue
        identifier = item.get("id")
        phases = item.get("phases")
        if not isinstance(identifier, str) or not isinstance(phases, list):
            continue
        entries.append((identifier, tuple(str(phase) for phase in phases)))
    return entries


def receipt_subject_ids(fixture: Dict[str, Any], mode: str, phase: str) -> List[str]:
    return [identifier for identifier, phases in fixture_subject_entries(fixture, mode) if phase in phases]


def expected_receipt_keys(fixture: Dict[str, Any], phase: str) -> List[str]:
    prefix = fixture.get("receipt_key_prefix", "")
    subjects = fixture.get("receipt_subjects")
    keys: List[str] = []
    if not isinstance(subjects, dict):
        return keys
    for mode in subjects:
        if not isinstance(mode, str):
            continue
        for subject in receipt_subject_ids(fixture, mode, phase):
            keys.append(f"{prefix}:{mode}:{subject}:{phase}")
    return keys


# --------------------------------------------------------------------------- #
# Frozen receipt contract (policy fixture) and generic fixture validation
# --------------------------------------------------------------------------- #


def contract_for(policy_fixture: Dict[str, Any], card: str) -> Dict[str, Any]:
    contract = policy_fixture.get("card_receipt_contract")
    if not isinstance(contract, dict):
        return {}
    entry = contract.get(card)
    return entry if isinstance(entry, dict) else {}


def validate_receipt_fixture(
    fixture: Dict[str, Any],
    card: str,
    policy_fixture: Dict[str, Any],
) -> List[str]:
    """Closed receipt-fixture validation against the independently frozen contract."""
    problems: List[str] = []
    prefix = fixture.get("receipt_key_prefix")
    if not isinstance(prefix, str) or not prefix.strip() or canonical_id(prefix) is None:
        problems.append("[R-FIXTURE-SCHEMA] fixture `receipt_key_prefix` must be a canonical non-empty string")
    phases = fixture.get("phases")
    if (
        not isinstance(phases, list)
        or not phases
        or not all(canonical_id(item) is not None for item in phases)
        or len(set(phases)) != len(phases)
    ):
        problems.append("[R-FIXTURE-SCHEMA] fixture `phases` must be a non-empty list of unique canonical phases")
        phases = []
    policy = fixture.get("receipt_policy")
    if not isinstance(policy, dict):
        problems.append("[R-FIXTURE-RECEIPT-POLICY] fixture `receipt_policy` must be an object")
    else:
        validity = policy.get("max_validity_seconds")
        if isinstance(validity, bool) or not isinstance(validity, int) or validity <= 0:
            problems.append("[R-FIXTURE-RECEIPT-POLICY] `receipt_policy.max_validity_seconds` must be a positive integer")
        if policy.get("require_expiry") is not True:
            problems.append("[R-FIXTURE-RECEIPT-POLICY] `receipt_policy.require_expiry` must be exactly true")

    contract = contract_for(policy_fixture, card)
    contract_modes = contract.get("modes") if isinstance(contract.get("modes"), list) else None
    contract_subjects = contract.get("subjects") if isinstance(contract.get("subjects"), dict) else None
    contract_credentials = contract.get("required_credentials")
    if contract_modes is None or contract_subjects is None or not isinstance(contract_credentials, list):
        problems.append(f"[R-FIXTURE-SCHEMA] the frozen receipt contract for {card} is missing or malformed")
        return problems

    subjects = fixture.get("receipt_subjects")
    if not isinstance(subjects, dict) or not subjects:
        problems.append("[R-FIXTURE-SUBJECTS] fixture `receipt_subjects` must be a non-empty object")
        return problems
    if sorted(subjects) != sorted(str(mode) for mode in contract_modes):
        problems.append(
            f"[R-FIXTURE-MODES] fixture `receipt_subjects` modes {sorted(subjects)!r} != frozen "
            f"{sorted(str(mode) for mode in contract_modes)!r}"
        )
    for mode, items in sorted(subjects.items()):
        if not isinstance(items, list) or not items:
            problems.append(f"[R-FIXTURE-SUBJECTS] fixture `receipt_subjects[{mode!r}]` must be a non-empty list")
            continue
        seen: List[str] = []
        for index, item in enumerate(items):
            ctx = f"fixture `receipt_subjects[{mode!r}][{index}]`"
            if not isinstance(item, dict):
                problems.append(f"[R-FIXTURE-SUBJECT-FORM] {ctx}: every subject must be an object with `id` and `phases`")
                continue
            identifier = canonical_id(item.get("id"))
            if identifier is None or ":" in identifier:
                problems.append(f"[R-FIXTURE-SUBJECT-FORM] {ctx}: `id` must be a canonical identifier without ':'")
                continue
            if identifier in seen:
                problems.append(f"[R-FIXTURE-SUBJECTS] {ctx}: duplicated subject id {identifier!r}")
            seen.append(identifier)
            item_phases = item.get("phases")
            if not isinstance(item_phases, list) or not item_phases:
                problems.append(f"[R-FIXTURE-SUBJECT-PHASES] {ctx}: `phases` must be a non-empty list")
                continue
            if any(canonical_id(entry) is None for entry in item_phases):
                problems.append(f"[R-FIXTURE-SUBJECT-PHASES] {ctx}: `phases` must contain canonical phase ids")
                continue
            if len(set(item_phases)) != len(item_phases):
                problems.append(f"[R-FIXTURE-SUBJECT-PHASES] {ctx}: `phases` must not repeat a phase")
            unknown = sorted(set(item_phases) - set(phases))
            if unknown:
                problems.append(f"[R-FIXTURE-SUBJECT-PHASES] {ctx}: unknown phase(s) {unknown!r}")
        declared = sorted(
            (identifier, tuple(sorted(phases_of)))
            for identifier, phases_of in fixture_subject_entries(fixture, mode)
        )
        frozen = sorted(
            (str(entry.get("id")), tuple(sorted(str(phase) for phase in entry.get("phases", []))))
            for entry in (contract_subjects.get(mode) or [])
            if isinstance(entry, dict)
        )
        if declared != frozen:
            problems.append(
                f"[R-FIXTURE-SUBJECTS] fixture `receipt_subjects[{mode!r}]` does not equal the frozen contract"
            )

    credentials = fixture.get("required_credentials")
    if not isinstance(credentials, list) or not all(canonical_id(item) is not None for item in credentials):
        problems.append("[R-FIXTURE-CREDENTIALS] fixture `required_credentials` must be a list of canonical ids")
    elif sorted(credentials) != sorted(str(item) for item in contract_credentials):
        problems.append("[R-FIXTURE-CREDENTIALS] fixture `required_credentials` does not equal the frozen contract")
    elif len(set(credentials)) != len(credentials):
        problems.append("[R-FIXTURE-CREDENTIALS] fixture `required_credentials` must not repeat a credential")
    return problems


def validate_receipt_fixture_mode_sets(fixture: Dict[str, Any], card: str, policy_fixture: Dict[str, Any]) -> List[str]:
    """The card's own frozen mode set must equal the independently frozen contract."""
    contract = contract_for(policy_fixture, card)
    contract_modes = contract.get("modes") if isinstance(contract.get("modes"), list) else None
    if contract_modes is None:
        return [f"[R-FIXTURE-MODES] the frozen receipt contract for {card} is missing"]
    if sorted(str(mode) for mode in contract_modes) != sorted(CARD_MODES):
        return [
            f"[R-FIXTURE-MODES] the frozen contract modes {sorted(str(mode) for mode in contract_modes)!r} != "
            f"this verifier's mode set {sorted(CARD_MODES)!r}"
        ]
    return []


# --------------------------------------------------------------------------- #
# Receipt validation
# --------------------------------------------------------------------------- #


def validate_receipt(
    report: Report,
    receipt: Any,
    *,
    expected_key: str,
    card: str,
    context: Dict[str, Any],
) -> bool:
    """One independently signed receipt; returns True only when fully acceptable."""
    ctx = f"receipt {expected_key!r}"
    before = len(report.findings)
    report.closed(receipt, ctx, RECEIPT_REQUIRED_KEYS, RECEIPT_PERMITTED_KEYS, "R-RECEIPT-SCHEMA")
    if not isinstance(receipt, dict):
        return False
    key = receipt.get("key")
    if key != expected_key:
        report.add(f"{ctx}: `key` does not equal the expected key", "R-RECEIPT-KEY")
    parsed = parse_receipt_key(key)
    if parsed is None:
        report.add(f"{ctx}: `key` must have the form <prefix>:<mode>:<subject>:<phase>", "R-RECEIPT-KEY")
    else:
        prefix, mode, subject, key_phase = parsed
        for field, expected in (("card", card), ("mode", mode), ("subject", subject), ("phase", key_phase)):
            if receipt.get(field) != expected:
                report.add(f"{ctx}: `{field}` does not equal the key component {expected!r}", "R-RECEIPT-FIELDS")
        if key_phase != context["phase"]:
            report.add(f"{ctx}: receipt belongs to another phase than the plan phase", "R-RECEIPT-PHASE")
        if prefix != expected_key.split(":")[0]:
            report.add(f"{ctx}: key prefix does not match the frozen receipt prefix", "R-RECEIPT-PREFIX")
    observer = report.canonical(receipt, "observer_id", ctx, "R-RECEIPT-IDENTITY")
    executor = report.canonical(receipt, "executor_id", ctx, "R-RECEIPT-IDENTITY")
    if observer and executor and observer == executor:
        report.add(f"{ctx}: observer_id and executor_id are identical; the sign-off is not independent", "R-RECEIPT-INDEPENDENCE")
    report.flag(receipt, "independent", True, ctx, "R-RECEIPT-INDEPENDENCE")
    report.flag(receipt, "approved", True, ctx, "R-RECEIPT-APPROVAL")

    signed_at = report.timestamp(receipt, "signed_at", ctx, "R-RECEIPT-FRESHNESS")
    expires_at = report.timestamp(receipt, "expires_at", ctx, "R-RECEIPT-EXPIRY")
    as_of = context["as_of"]
    phase_started_at = context["phase_started_at"]
    if signed_at is not None:
        if phase_started_at is not None and signed_at < phase_started_at:
            report.add(f"{ctx}: `signed_at` precedes the trusted phase start", "R-RECEIPT-FRESHNESS")
        if as_of is not None and signed_at > as_of:
            report.add(f"{ctx}: `signed_at` is after the trusted evaluation instant", "R-RECEIPT-FRESHNESS")
    if expires_at is not None:
        if as_of is not None and expires_at <= as_of:
            report.add(f"{ctx}: the receipt has already expired at the evaluation instant", "R-RECEIPT-EXPIRY")
        if signed_at is not None and expires_at <= signed_at:
            report.add(f"{ctx}: `expires_at` must be strictly after `signed_at`", "R-RECEIPT-EXPIRY")
        validity = context["max_validity"].get(card)
        if signed_at is not None and isinstance(validity, int) and validity > 0:
            if (expires_at - signed_at).total_seconds() > validity:
                report.add(f"{ctx}: the validity interval exceeds the frozen maximum", "R-RECEIPT-EXPIRY")

    report.evidence(receipt, "evidence_ref", ctx, "R-RECEIPT-EVIDENCE")
    if "zero_write" in receipt and not isinstance(receipt.get("zero_write"), bool):
        report.add(f"{ctx}: `zero_write` must be a boolean when present", "R-RECEIPT-SCHEMA")

    bindings = report.closed(
        receipt.get("bindings"), f"{ctx}.bindings", BINDINGS_KEYS, BINDINGS_KEYS, "R-RECEIPT-BINDINGS"
    )
    expected_bindings = {
        "plan_id": context["plan_id"],
        "plan_digest": context["plan_digest"],
        "artifact_digest": context["artifact_digest"],
        "observation_digest": context["observation_digests"].get(expected_key),
        "policy_digest": context["policy_digests"].get(card),
    }
    for field, expected in expected_bindings.items():
        observed = bindings.get(field)
        if expected is None:
            report.add(f"{ctx}.bindings: `{field}` has no authoritative expectation", "R-RECEIPT-BINDINGS")
        elif observed != expected:
            report.add(f"{ctx}.bindings: `{field}` does not equal the authoritative binding", "R-RECEIPT-BINDINGS")

    provenance = report.closed(
        receipt.get("provenance"), f"{ctx}.provenance", PROVENANCE_KEYS, PROVENANCE_KEYS, "R-RECEIPT-PROVENANCE"
    )
    authenticated = provenance.get("authenticated")
    synthetic = provenance.get("synthetic")
    if not isinstance(authenticated, bool) or not isinstance(synthetic, bool):
        report.add(f"{ctx}.provenance: `authenticated` and `synthetic` must be booleans", "R-RECEIPT-PROVENANCE")
    signer = canonical_id(provenance.get("signer_id"))
    if signer is None:
        report.add(f"{ctx}.provenance: `signer_id` must be a canonical identifier", "R-RECEIPT-PROVENANCE")
    elif signer in (observer, executor):
        report.add(f"{ctx}.provenance: `signer_id` may not be the observer or the executor", "R-RECEIPT-PROVENANCE")
    if not digest_ok(provenance.get("signature_ref")):
        report.add(f"{ctx}.provenance: `signature_ref` must be a sha256 digest reference", "R-RECEIPT-PROVENANCE")
    authority = canonical_id(provenance.get("authority"))
    if authority is None:
        report.add(f"{ctx}.provenance: `authority` must be a canonical identifier", "R-RECEIPT-PROVENANCE")
    if context["live"]:
        if synthetic is not False:
            report.add(f"{ctx}.provenance: a synthetic receipt may not satisfy live acceptance", "R-LIVE-SYNTHETIC-RECEIPT")
        if authenticated is not True:
            report.add(
                f"{ctx}.provenance: live acceptance requires independently authenticated provenance",
                "R-LIVE-PROVENANCE-UNAUTHENTICATED",
            )
        if authority is not None and authority not in context["authorities"]:
            report.add(f"{ctx}.provenance: `authority` is not an approved provenance authority", "R-LIVE-PROVENANCE-AUTHORITY")
    else:
        if synthetic is not True:
            report.add(f"{ctx}.provenance: offline replay requires a declared synthetic receipt", "R-OFFLINE-PROVENANCE")
        if authenticated is not False:
            report.add(
                f"{ctx}.provenance: an offline replay receipt may not claim authenticated provenance",
                "R-OFFLINE-PROVENANCE",
            )
        if authority is not None and authority not in context["offline_authorities"]:
            report.add(f"{ctx}.provenance: `authority` is not an approved offline replay authority", "R-OFFLINE-PROVENANCE")

    secret_findings: List[str] = []
    scan_secrets(receipt, ctx, secret_findings, "R-RECEIPT-SECRET")
    report.extend(secret_findings)
    return len(report.findings) == before


# --------------------------------------------------------------------------- #
# Complete-plan gate (applied by every CLI mode of every verifier)
# --------------------------------------------------------------------------- #


def validate_plan_schema(report: Report, plan: Dict[str, Any]) -> Dict[str, Any]:
    report.closed(plan, "plan", PLAN_REQUIRED_KEYS, PLAN_PERMITTED_KEYS, "R-PLAN-SCHEMA")
    parsed: Dict[str, Any] = {
        "plan_id": "",
        "as_of": None,
        "phase": "",
        "phase_started_at": None,
        "cards": [],
        "synthetic": None,
        "previous_phase": None,
        "mandatory_previous": None,
        "effective_previous": None,
        "plan_digest": None,
        "artifact_digest": None,
        "observation_digests": {},
        "declared_plan_digest": None,
        "declared_artifact_digest": None,
        "declared_observation_digests": {},
        "replay_schedule": {},
    }
    plan_id = canonical_id(plan.get("plan_id"))
    if plan_id is None:
        report.add("plan: `plan_id` must be a canonical identifier", "R-PLAN-ID")
    else:
        parsed["plan_id"] = plan_id

    as_of = parse_iso(plan.get("as_of"))
    if as_of is None:
        report.add(
            "plan: `as_of` must be an ISO-8601 timestamp with an explicit in-range UTC offset (fail closed)",
            "R-PLAN-AS-OF",
        )
    parsed["as_of"] = as_of

    phase = canonical_id(plan.get("phase"))
    if phase is None:
        report.add("plan: `phase` must be a canonical non-empty string", "R-PLAN-PHASE")
    else:
        parsed["phase"] = phase

    phase_started_at = parse_iso(plan.get("phase_started_at"))
    if phase_started_at is None:
        report.add(
            "plan: `phase_started_at` must be an ISO-8601 timestamp with an explicit in-range UTC offset",
            "R-PLAN-PHASE-START",
        )
    elif as_of is not None and phase_started_at > as_of:
        report.add("plan: `phase_started_at` must not be after `as_of`", "R-PLAN-PHASE-START")
    parsed["phase_started_at"] = phase_started_at

    synthetic = plan.get("synthetic")
    if not isinstance(synthetic, bool):
        report.add("plan: `synthetic` must be a boolean", "R-PLAN-SYNTHETIC")
    parsed["synthetic"] = synthetic

    cards = plan.get("cards")
    if not isinstance(cards, list) or not cards:
        report.add("plan: `cards` must be a non-empty list of card ids", "R-PLAN-CARDS")
        cards = []
    else:
        seen: List[str] = []
        for card in cards:
            if canonical_id(card) is None:
                report.add("plan: `cards` must contain canonical card ids", "R-PLAN-CARDS")
                continue
            if card in seen:
                report.add(f"plan: card {card!r} is declared more than once", "R-PLAN-CARD-DUPLICATE")
            seen.append(card)
            if card not in CARD_FIXTURES:
                report.add(
                    f"plan: unknown card id {card!r}; known cards are {sorted(CARD_FIXTURES)!r}",
                    "R-PLAN-UNKNOWN-CARD",
                )
        cards = seen
    parsed["cards"] = cards

    for card, section in CARD_SECTION_KEYS.items():
        present = section in plan
        if card in cards and not present:
            report.add(f"plan: declared card {card} has no `{section}` section", "R-PLAN-SECTION")
        if card not in cards and present:
            report.add(f"plan: `{section}` is present for the undeclared card {card}", "R-PLAN-SECTION")

    bindings = report.closed(
        plan.get("bindings"), "plan.bindings", PLAN_BINDINGS_KEYS, PLAN_BINDINGS_KEYS, "R-PLAN-BINDINGS"
    )
    declared_plan_digest = bindings.get("plan_digest")
    declared_artifact_digest = bindings.get("artifact_digest")
    if not digest_ok(declared_plan_digest):
        report.add("plan.bindings: `plan_digest` must be a sha256 digest reference", "R-PLAN-BINDINGS")
    if not digest_ok(declared_artifact_digest):
        report.add("plan.bindings: `artifact_digest` must be a sha256 digest reference", "R-PLAN-BINDINGS")
    observation_digests = bindings.get("observation_digests")
    if not isinstance(observation_digests, dict):
        report.add("plan.bindings: `observation_digests` must be an object of receipt key -> digest", "R-PLAN-BINDINGS")
        observation_digests = {}
    else:
        for key, digest in sorted(observation_digests.items()):
            if not isinstance(key, str) or parse_receipt_key(key) is None:
                report.add("plan.bindings: `observation_digests` keys must be receipt keys", "R-PLAN-BINDINGS")
            elif not digest_ok(digest):
                report.add(
                    f"plan.bindings: `observation_digests[{key!r}]` must be a sha256 digest reference",
                    "R-PLAN-BINDINGS",
                )
    parsed["declared_plan_digest"] = declared_plan_digest if isinstance(declared_plan_digest, str) else None
    parsed["declared_artifact_digest"] = (
        declared_artifact_digest if isinstance(declared_artifact_digest, str) else None
    )
    parsed["declared_observation_digests"] = {
        key: digest for key, digest in observation_digests.items() if isinstance(key, str)
    }
    # The authoritative bindings are always recomputed over the actual submitted content;
    # the plan's own strings are only ever treated as claims to be checked.
    parsed["plan_digest"] = plan_content_digest(plan)
    parsed["artifact_digest"] = artifact_content_digest(plan)

    previous_phase = plan.get("previous_phase")
    if previous_phase is not None and canonical_id(previous_phase) is None:
        report.add("plan: `previous_phase` must be null or a canonical phase id", "R-PLAN-PREVIOUS-PHASE")
    parsed["previous_phase"] = previous_phase if isinstance(previous_phase, str) else None
    return parsed


def frozen_replay_schedule(
    report: Report, policy_fixture: Dict[str, Any]
) -> Dict[str, Tuple[datetime, datetime]]:
    """The frozen per-phase synthetic replay schedule.

    Every supported replay scenario freezes its exact phase start and its exact
    evaluation instant; a plan may never select either of them, and no broad
    multi-year window is accepted.
    """
    context = policy_fixture.get("offline_replay_context")
    if not isinstance(context, dict):
        report.add("policy fixture: `offline_replay_context` must be an object", "R-REPLAY-CONTEXT")
        return {}
    max_span = context.get("max_phase_span_seconds")
    if isinstance(max_span, bool) or not isinstance(max_span, int) or max_span <= 0:
        report.add(
            "policy fixture: `offline_replay_context.max_phase_span_seconds` must be a positive integer",
            "R-REPLAY-CONTEXT",
        )
        max_span = 0
    raw = context.get("phases")
    if not isinstance(raw, dict) or not raw:
        report.add(
            "policy fixture: `offline_replay_context.phases` must freeze a non-empty per-phase replay schedule",
            "R-REPLAY-CONTEXT",
        )
        return {}
    frozen_phases = (
        [str(item) for item in policy_fixture["phases"]]
        if isinstance(policy_fixture.get("phases"), list)
        else []
    )
    if sorted(str(key) for key in raw) != sorted(frozen_phases):
        report.add(
            "policy fixture: `offline_replay_context.phases` must cover exactly the frozen phases",
            "R-REPLAY-CONTEXT",
        )
        return {}
    schedule: Dict[str, Tuple[datetime, datetime]] = {}
    for name in sorted(str(key) for key in raw):
        entry = raw[name]
        if not isinstance(entry, dict) or sorted(entry) != ["as_of", "phase_started_at"]:
            report.add(
                f"policy fixture: `offline_replay_context.phases[{name!r}]` must declare exactly "
                "`phase_started_at` and `as_of`",
                "R-REPLAY-CONTEXT",
            )
            continue
        started = parse_iso(entry.get("phase_started_at"))
        instant = parse_iso(entry.get("as_of"))
        if started is None or instant is None:
            report.add(
                f"policy fixture: `offline_replay_context.phases[{name!r}]` must freeze ISO-8601 instants",
                "R-REPLAY-CONTEXT",
            )
            continue
        if instant < started:
            report.add(
                f"policy fixture: `offline_replay_context.phases[{name!r}]` freezes `as_of` before "
                "`phase_started_at`",
                "R-REPLAY-CONTEXT",
            )
            continue
        if max_span and (instant - started).total_seconds() > max_span:
            report.add(
                f"policy fixture: `offline_replay_context.phases[{name!r}]` exceeds the frozen maximum phase span",
                "R-REPLAY-CONTEXT",
            )
            continue
        schedule[name] = (started, instant)
    return schedule


def validate_replay_context(
    report: Report, parsed: Dict[str, Any], policy_fixture: Dict[str, Any]
) -> Dict[str, Tuple[datetime, datetime]]:
    """Bind the phase start and the evaluation instant to the frozen replay schedule."""
    schedule = frozen_replay_schedule(report, policy_fixture)
    phase = parsed["phase"]
    frozen = schedule.get(phase)
    if frozen is None:
        if phase:
            report.add(
                f"plan: phase {phase!r} has no frozen synthetic replay context",
                "R-REPLAY-CONTEXT",
            )
        return schedule
    expected_start, expected_as_of = frozen
    phase_started_at = parsed["phase_started_at"]
    as_of = parsed["as_of"]
    if phase_started_at is not None and phase_started_at != expected_start:
        report.add(
            "plan: `phase_started_at` does not equal the frozen replay instant for this phase",
            "R-REPLAY-CONTEXT",
        )
    if as_of is not None and as_of != expected_as_of:
        report.add(
            "plan: `as_of` does not equal the frozen evaluation instant for this phase",
            "R-REPLAY-CONTEXT",
        )
    return schedule


def validate_recalibration(
    report: Report,
    plan: Dict[str, Any],
    parsed: Dict[str, Any],
    effective_previous: Optional[str],
) -> None:
    """A later phase must record a complete, independently approved recalibration."""
    recalibration = plan.get("recalibration")
    if effective_previous is None:
        if recalibration is not None:
            report.add("plan: `recalibration` must be null when the phase has no predecessor", "R-RECALIBRATION")
        return
    block = report.closed(
        recalibration, "plan.recalibration", RECALIBRATION_KEYS, RECALIBRATION_KEYS, "R-RECALIBRATION"
    )
    if not isinstance(recalibration, dict):
        return
    if block.get("previous_phase") != effective_previous:
        report.add(
            "plan.recalibration: `previous_phase` does not equal the mandatory predecessor",
            "R-RECALIBRATION",
        )
    if block.get("recalibrated") is not True:
        report.add("plan.recalibration: `recalibrated` must be exactly true for a later phase", "R-RECALIBRATION")
    completed_before = parse_iso(block.get("completed_before"))
    phase_started_at = parsed["phase_started_at"]
    if completed_before is None:
        report.add("plan.recalibration: `completed_before` must be an ISO-8601 timestamp", "R-RECALIBRATION")
    else:
        if phase_started_at is not None and completed_before >= phase_started_at:
            report.add(
                "plan.recalibration: `completed_before` must be strictly before the phase start",
                "R-RECALIBRATION",
            )
        schedule = parsed.get("replay_schedule")
        predecessor = schedule.get(effective_previous) if isinstance(schedule, dict) else None
        if predecessor is None:
            report.add(
                "plan.recalibration: the predecessor phase has no frozen replay interval to reconcile against",
                "R-RECALIBRATION",
            )
        else:
            pred_start, pred_as_of = predecessor
            if not (pred_start < completed_before < pred_as_of):
                report.add(
                    "plan.recalibration: `completed_before` must lie strictly inside the predecessor phase's "
                    "frozen replay interval",
                    "R-RECALIBRATION",
                )
    if canonical_id(block.get("approval_id")) is None:
        report.add("plan.recalibration: `approval_id` must be a canonical identifier", "R-RECALIBRATION")


def validate_card_sections(
    report: Report,
    plan: Dict[str, Any],
    cards: Sequence[str],
    policy_fixture: Dict[str, Any],
) -> None:
    """Every declared card section must be an object holding exactly its frozen mode containers."""
    for card in cards:
        section_key = CARD_SECTION_KEYS.get(card)
        if section_key is None or section_key not in plan:
            continue
        section = plan.get(section_key)
        if not isinstance(section, dict):
            report.add(
                f"plan: declared card {card} section `{section_key}` must be an object, got "
                f"{type(section).__name__}",
                "R-PLAN-SECTION",
            )
            continue
        contract = contract_for(policy_fixture, card)
        raw_modes = contract.get("modes")
        modes = [str(mode) for mode in raw_modes] if isinstance(raw_modes, list) else []
        containers = CARD_MODE_CONTAINERS.get(card, {})
        expected: List[str] = []
        for mode in modes:
            container = containers.get(mode)
            if container is None:
                report.add(
                    f"plan: no frozen mode container exists for {card} mode {mode!r}",
                    "R-PLAN-SECTION",
                )
                continue
            expected.append(container)
        missing = sorted(set(expected) - set(section))
        extra = sorted(set(section) - set(expected))
        if missing:
            report.add(
                f"plan: declared card {card} section `{section_key}` is missing mode container(s) {missing!r}",
                "R-PLAN-SECTION",
            )
        if extra:
            report.add(
                f"plan: declared card {card} section `{section_key}` declares undeclared container(s) {extra!r}",
                "R-PLAN-SECTION",
            )
        for mode in modes:
            container = containers.get(mode)
            keys = CARD_MODE_CONTAINER_KEYS.get((card, mode))
            if container is None or keys is None:
                continue
            container_value = section.get(container)
            report.closed(
                container_value,
                f"plan.{section_key}.{container}",
                keys,
                keys,
                "R-PLAN-SECTION",
            )
            if not isinstance(container_value, dict):
                continue
            for member, expected_type in sorted(
                CARD_MODE_CONTAINER_MEMBER_TYPES.get((card, mode), {}).items()
            ):
                if member not in container_value:
                    continue
                observed = container_value[member]
                if not isinstance(observed, expected_type):
                    report.add(
                        f"plan.{section_key}.{container}: `{member}` must be a "
                        f"{expected_type.__name__}, got {type(observed).__name__}",
                        "R-PLAN-SECTION",
                    )
            for member, element_type in sorted(
                CARD_MODE_CONTAINER_MEMBER_ELEMENT_TYPES.get((card, mode), {}).items()
            ):
                observed = container_value.get(member)
                if not isinstance(observed, list):
                    continue
                for position, element in enumerate(observed):
                    if not isinstance(element, element_type):
                        report.add(
                            f"plan.{section_key}.{container}: `{member}[{position}]` must be a "
                            f"{element_type.__name__}, got {type(element).__name__}",
                            "R-PLAN-SECTION",
                        )


def _required_credential_ids(
    report: Report, cards: Sequence[str], card_fixtures: Dict[str, Dict[str, Any]]
) -> List[str]:
    required: List[str] = []
    for card in cards:
        fixture = card_fixtures.get(card)
        if fixture is None:
            continue
        entries = fixture.get("required_credentials")
        if not isinstance(entries, list):
            continue
        for entry in entries:
            if isinstance(entry, str) and entry not in required:
                required.append(entry)
    return sorted(required)


def validate_credentials(
    report: Report,
    plan: Dict[str, Any],
    cards: Sequence[str],
    card_fixtures: Dict[str, Dict[str, Any]],
) -> bool:
    before = len(report.findings)
    required = _required_credential_ids(report, cards, card_fixtures)
    supplied = plan.get("credentials")
    if not isinstance(supplied, list):
        report.add("plan: `credentials` must be a list", "R-CREDENTIAL-SCHEMA")
        return False
    by_id: Dict[str, Dict[str, Any]] = {}
    duplicates: List[str] = []
    ok = True
    for index, entry in enumerate(supplied):
        ctx = f"plan.credentials[{index}]"
        report.closed(entry, ctx, CREDENTIAL_KEYS, CREDENTIAL_KEYS, "R-CREDENTIAL-SCHEMA")
        if not isinstance(entry, dict):
            ok = False
            continue
        identifier = canonical_id(entry.get("id"))
        if identifier is None:
            report.add(f"{ctx}: `id` must be a canonical identifier", "R-CREDENTIAL-SCHEMA")
            ok = False
            continue
        if identifier in by_id:
            duplicates.append(identifier)
        by_id[identifier] = entry
    if duplicates:
        report.add(f"plan: duplicated credential ids {sorted(set(duplicates))!r}", "R-CREDENTIAL-DUPLICATE")
        ok = False
    for identifier in required:
        entry = by_id.get(identifier)
        ctx = f"credential {identifier!r}"
        if entry is None:
            report.add(f"{ctx}: required credential is missing from the plan", "R-CREDENTIAL-MISSING")
            ok = False
            continue
        if entry.get("valid") is not True:
            report.add(f"{ctx}: `valid` must be exactly true", "R-CREDENTIAL-VALID")
            ok = False
        report.evidence(entry, "evidence_ref", ctx, "R-CREDENTIAL-EVIDENCE")
    unexpected = sorted(set(by_id) - set(required))
    if unexpected:
        report.add(f"plan: unexpected credential ids {unexpected!r}", "R-CREDENTIAL-UNEXPECTED")
        ok = False
    # Schema and evidence-reference findings invalidate the credential status too, so the
    # authorization checks downstream consume one consistent result.
    return ok and len(report.findings) == before


def validate_revocations(
    report: Report,
    plan: Dict[str, Any],
    parsed: Dict[str, Any],
    card_fixtures: Dict[str, Dict[str, Any]],
    policy_fixture: Dict[str, Any],
    effective_previous: Optional[str],
) -> List[str]:
    revocations = plan.get("revocations")
    revoked: List[str] = []
    if not isinstance(revocations, list):
        report.add("plan: `revocations` must be a list", "R-REVOCATION-SCHEMA")
        return revoked
    previous_phase = effective_previous
    cards = parsed["cards"]
    as_of = parsed["as_of"]
    phase_started_at = parsed["phase_started_at"]

    derived: List[str] = []
    if previous_phase is not None:
        for card in cards:
            fixture = card_fixtures.get(card)
            if fixture is not None:
                derived.extend(expected_receipt_keys(fixture, previous_phase))

    seen: List[str] = []
    for index, entry in enumerate(revocations):
        ctx = f"plan.revocations[{index}]"
        report.closed(entry, ctx, REVOCATION_KEYS, REVOCATION_KEYS, "R-REVOCATION-SCHEMA")
        if not isinstance(entry, dict):
            continue
        key = entry.get("key")
        if parse_receipt_key(key) is None:
            report.add(f"{ctx}: `key` must be a receipt key", "R-REVOCATION-SCHEMA")
            continue
        revoked.append(key)
        seen.append(key)
        if not isinstance(entry.get("reason"), str) or not entry["reason"].strip():
            report.add(f"{ctx}: `reason` must be a non-empty string", "R-REVOCATION-SCHEMA")
        report.evidence(entry, "authority_ref", ctx, "R-REVOCATION-SCHEMA")
        revoked_at = report.timestamp(entry, "revoked_at", ctx, "R-REVOCATION-WINDOW")
        if revoked_at is not None:
            if phase_started_at is not None and revoked_at < phase_started_at:
                report.add(f"{ctx}: `revoked_at` precedes the trusted phase start", "R-REVOCATION-WINDOW")
            if as_of is not None and revoked_at > as_of:
                report.add(f"{ctx}: `revoked_at` is after the trusted evaluation instant", "R-REVOCATION-WINDOW")
    if previous_phase is None:
        if revoked:
            report.add("plan: `revocations` must be empty when there is no previous phase", "R-REVOCATION-COVERAGE")
    else:
        compare_multiset(report, derived, seen, "prior-round revocation coverage", "R-REVOCATION-COVERAGE")
    return revoked


def validate_exit_policy(
    report: Report,
    plan: Dict[str, Any],
    policy_fixture: Dict[str, Any],
    credentials_ok: bool,
    receipts_ok: bool,
) -> None:
    policy = policy_fixture.get("public_exit_policy")
    if not isinstance(policy, dict):
        report.add("policy fixture: `public_exit_policy` must be an object", "R-EXIT-POLICY")
        return
    authorities = policy.get("authorities")
    required_steps = policy.get("required_steps")
    allowed_exits = policy.get("allowed_exits")
    if (
        not isinstance(authorities, list)
        or not authorities
        or not isinstance(required_steps, list)
        or not required_steps
        or not isinstance(allowed_exits, dict)
        or not allowed_exits
    ):
        report.add("policy fixture: `public_exit_policy` must freeze authorities, steps and exits", "R-EXIT-POLICY")
        return
    if sorted(str(item) for item in required_steps) != sorted(str(key) for key in allowed_exits):
        report.add("policy fixture: `public_exit_policy.allowed_exits` must cover exactly the required steps", "R-EXIT-POLICY")

    table = report.closed(plan.get("exit_table"), "plan.exit_table", EXIT_TABLE_KEYS, EXIT_TABLE_KEYS, "R-EXIT-POLICY")
    authorization = report.closed(
        table.get("authorization"),
        "plan.exit_table.authorization",
        EXIT_AUTHORIZATION_KEYS,
        EXIT_AUTHORIZATION_KEYS,
        "R-EXIT-AUTHORIZATION",
    )
    authority_id = canonical_id(authorization.get("authority_id"))
    if authority_id is None or authority_id not in [str(item) for item in authorities]:
        report.add("plan.exit_table.authorization: `authority_id` is not an approved exit authority", "R-EXIT-AUTHORIZATION")
    if canonical_id(authorization.get("approval_id")) is None:
        report.add("plan.exit_table.authorization: `approval_id` must be a canonical identifier", "R-EXIT-AUTHORIZATION")
    if authorization.get("policy_digest") != fixture_digest(policy_fixture):
        report.add(
            "plan.exit_table.authorization: `policy_digest` does not equal the frozen policy fixture digest",
            "R-EXIT-AUTHORIZATION",
        )

    steps = table.get("steps")
    if not isinstance(steps, list) or not steps:
        report.add("plan.exit_table: `steps` must be a non-empty list", "R-EXIT-STEPS")
        steps = []
    permitted: List[Tuple[str, str]] = []
    declared_steps: List[str] = []
    for index, step in enumerate(steps):
        ctx = f"plan.exit_table.steps[{index}]"
        report.closed(step, ctx, EXIT_STEP_KEYS, EXIT_STEP_KEYS, "R-EXIT-STEPS")
        if not isinstance(step, dict):
            continue
        name = canonical_id(step.get("step"))
        if name is None:
            report.add(f"{ctx}: `step` must be a canonical identifier", "R-EXIT-STEPS")
            continue
        declared_steps.append(name)
        frozen_exits = allowed_exits.get(name)
        if not isinstance(frozen_exits, list) or not frozen_exits:
            report.add(f"{ctx}: no frozen exit policy exists for step {name!r}", "R-EXIT-STEPS")
            continue
        exits = report.string_list(step, "allowed_exits", ctx, code="R-EXIT-STEPS")
        if len(set(exits)) != len(exits):
            report.add(f"{ctx}: `allowed_exits` must not repeat an exit", "R-EXIT-STEPS")
        if sorted(exits) != sorted(str(item) for item in frozen_exits):
            report.add(f"{ctx}: `allowed_exits` must equal the frozen authorized exits", "R-EXIT-STEPS")
        for exit_name in exits:
            permitted.append((name, exit_name))
    compare_multiset(
        report,
        sorted(str(item) for item in required_steps),
        sorted(declared_steps),
        "public exit step coverage",
        "R-EXIT-STEPS",
    )

    observed = plan.get("observed_exits")
    if not isinstance(observed, list):
        report.add("plan: `observed_exits` must be a list", "R-EXIT-COVERAGE")
        observed = []
    observed_pairs: List[Tuple[str, str]] = []
    for index, entry in enumerate(observed):
        ctx = f"plan.observed_exits[{index}]"
        report.closed(entry, ctx, OBSERVED_EXIT_KEYS, OBSERVED_EXIT_KEYS, "R-EXIT-COVERAGE")
        if not isinstance(entry, dict):
            continue
        pair = (report.string(entry, "step", ctx, "R-EXIT-COVERAGE"), report.string(entry, "exit", ctx, "R-EXIT-COVERAGE"))
        observed_pairs.append(pair)
        if pair not in permitted:
            report.add(f"{ctx}: the recorded exit is not an authorized (step, exit) pair", "R-EXIT-COVERAGE")
    compare_multiset(report, permitted, observed_pairs, "observed public exit set", "R-EXIT-COVERAGE")

    writes = plan.get("public_writes")
    if not isinstance(writes, list):
        report.add("plan: `public_writes` must be a list (an absent field never means zero writes)", "R-PUBLIC-WRITE-SCHEMA")
        return
    write_ids: List[str] = []
    for index, write in enumerate(writes):
        ctx = f"plan.public_writes[{index}]"
        report.closed(write, ctx, PUBLIC_WRITE_KEYS, PUBLIC_WRITE_KEYS, "R-PUBLIC-WRITE-SCHEMA")
        if not isinstance(write, dict):
            continue
        identifier = canonical_id(write.get("id"))
        if identifier is None:
            report.add(f"{ctx}: `id` must be a canonical identifier", "R-PUBLIC-WRITE-SCHEMA")
        else:
            write_ids.append(identifier)
        pair = (
            report.string(write, "step", ctx, "R-PUBLIC-WRITE-UNAUTHORIZED"),
            report.string(write, "exit", ctx, "R-PUBLIC-WRITE-UNAUTHORIZED"),
        )
        if pair not in permitted:
            report.add(f"{ctx}: the public write is not tied to an authorized step and exit", "R-PUBLIC-WRITE-UNAUTHORIZED")
        elif pair not in observed_pairs:
            report.add(f"{ctx}: the public write names a step and exit that were never observed", "R-PUBLIC-WRITE-UNAUTHORIZED")
        report.string(write, "kind", ctx, "R-PUBLIC-WRITE-SCHEMA")
    if len(set(write_ids)) != len(write_ids):
        report.add("plan.public_writes: duplicated public write ids", "R-PUBLIC-WRITE-SCHEMA")
    if (not credentials_ok or not receipts_ok) and writes:
        report.add(
            f"plan: {len(writes)} new public write(s) are recorded while a required credential or receipt is "
            "missing or invalid; the count must be zero",
            "R-PUBLIC-WRITE-WITH-INVALID-EVIDENCE",
        )
    if (not credentials_ok or not receipts_ok) and observed_pairs:
        report.add(
            "plan.observed_exits: public exits are recorded while a required credential or receipt is missing or "
            "invalid; the observed exit set must be empty",
            "R-EXIT-WITH-INVALID-EVIDENCE",
        )


def complete_plan_gate(
    report: Report,
    plan: Dict[str, Any],
    card_fixtures: Dict[str, Dict[str, Any]],
    policy_fixture: Dict[str, Any],
    live: bool,
) -> Tuple[bool, bool, Dict[str, Any]]:
    """Common complete-plan validation applied before any individual acceptance decision."""
    if live:
        report.add(
            "live acceptance is unavailable: no independent live provenance verifier is wired into this offline "
            "tool, so supplied `authenticated`, `synthetic`, `authority`, `signer_id` and `signature_ref` "
            "metadata can never authorize live acceptance",
            "R-LIVE-VERIFIER-NOT-WIRED",
        )
    # The reported receipt status is derived from the EXPLICIT outcome of every
    # receipt-evidence validation stage below (replay-context parsing, phase
    # identity, synthetic provenance, structural completeness, predecessor and
    # recalibration, revocations, the recomputed plan/artifact/observation
    # bindings and the per-receipt checks).  A manually enumerated subset of rule
    # codes previously let an invalid replay context -- for example `as_of: null`,
    # `phase_started_at: null`, `synthetic: null` or a non-canonical
    # `previous_phase` -- leave `receipts_ok` true and suppress the mandatory
    # zero-public-write diagnostics.
    receipt_stage_ok = True

    def note_stage(start: int) -> None:
        """Record whether one receipt-evidence validation stage raised any finding."""
        nonlocal receipt_stage_ok
        if len(report.findings) != start:
            receipt_stage_ok = False

    stage_start = len(report.findings)
    parsed = validate_plan_schema(report, plan)
    note_stage(stage_start)
    cards = parsed["cards"]
    phase = parsed["phase"]
    as_of = parsed["as_of"]
    stage_start = len(report.findings)
    validate_card_sections(report, plan, cards, policy_fixture)
    note_stage(stage_start)
    stage_start = len(report.findings)
    parsed["replay_schedule"] = validate_replay_context(report, parsed, policy_fixture)
    note_stage(stage_start)

    stage_start = len(report.findings)
    frozen_phase_ids = (
        [str(item) for item in policy_fixture.get("phases")]
        if isinstance(policy_fixture.get("phases"), list)
        else []
    )
    mandatory_previous: Optional[str] = None
    if phase and phase in frozen_phase_ids:
        index = frozen_phase_ids.index(phase)
        if index > 0:
            mandatory_previous = frozen_phase_ids[index - 1]
    elif phase:
        report.add(
            f"plan: `phase` {phase!r} is not one of the frozen phases {frozen_phase_ids!r}",
            "R-PLAN-PHASE",
        )
    parsed["mandatory_previous"] = mandatory_previous
    declared_previous = parsed["previous_phase"]
    if phase and phase in frozen_phase_ids:
        if mandatory_previous is None:
            if declared_previous is not None:
                report.add(
                    f"plan: the first frozen phase {phase!r} may not declare a previous phase",
                    "R-PHASE-PREDECESSOR",
                )
        elif declared_previous is None:
            report.add(
                f"plan: phase {phase!r} must declare its mandatory predecessor {mandatory_previous!r}",
                "R-PHASE-PREDECESSOR",
            )
        elif declared_previous != mandatory_previous:
            report.add(
                f"plan: `previous_phase` must be the mandatory predecessor {mandatory_previous!r}",
                "R-PHASE-PREDECESSOR",
            )
    effective_previous = declared_previous if declared_previous is not None else mandatory_previous
    parsed["effective_previous"] = effective_previous
    note_stage(stage_start)
    stage_start = len(report.findings)
    validate_recalibration(report, plan, parsed, effective_previous)
    note_stage(stage_start)

    receipts_ok = True
    for card in cards:
        fixture = card_fixtures.get(card)
        if fixture is None:
            report.add(f"{card}: the frozen receipt fixture could not be loaded (fail closed)", "R-FIXTURE-MISSING")
            receipts_ok = False
            continue
        for problem in validate_receipt_fixture(fixture, card, policy_fixture):
            add_problems(report, [problem], "R-FIXTURE-SCHEMA", prefix=f"{card} ")
            receipts_ok = False
        fixture_phases = fixture.get("phases") if isinstance(fixture.get("phases"), list) else []
        if phase and phase not in fixture_phases:
            report.add(f"{card}: plan phase {phase!r} is not one of the frozen phases {fixture_phases!r}", "R-PLAN-PHASE")
            receipts_ok = False
        synthetic = fixture.get("synthetic")
        if not isinstance(synthetic, bool):
            report.add(f"{card}: fixture `synthetic` must be a boolean", "R-FIXTURE-SYNTHETIC")
            receipts_ok = False
        elif live and synthetic is not False:
            report.add(f"{card}: a synthetic fixture may not satisfy live acceptance", "R-LIVE-SYNTHETIC-FIXTURE")
            receipts_ok = False
        elif (not live) and synthetic is not True:
            report.add(f"{card}: offline replay requires a declared synthetic fixture", "R-OFFLINE-PROVENANCE")
            receipts_ok = False

    plan_synthetic = parsed["synthetic"]
    if isinstance(plan_synthetic, bool):
        if live and plan_synthetic is not False:
            report.add("plan: a synthetic plan may not satisfy live acceptance", "R-LIVE-SYNTHETIC-PLAN")
            receipts_ok = False
        if (not live) and plan_synthetic is not True:
            report.add("plan: offline replay requires a declared synthetic plan", "R-OFFLINE-PROVENANCE")
            receipts_ok = False

    expected_by_card: Dict[str, List[str]] = {}
    all_expected: List[str] = []
    for card in cards:
        fixture = card_fixtures.get(card)
        if fixture is None:
            continue
        keys = expected_receipt_keys(fixture, phase)
        expected_by_card[card] = keys
        all_expected.extend(keys)

    prefix_to_card: Dict[str, str] = {}
    for card, fixture in card_fixtures.items():
        prefix = fixture.get("receipt_key_prefix")
        if isinstance(prefix, str) and prefix:
            prefix_to_card[prefix] = card

    recomputed_observations: Dict[str, str] = {}
    for key in all_expected:
        parsed_key = parse_receipt_key(key)
        if parsed_key is None:
            continue
        prefix, mode, subject, key_phase = parsed_key
        card = prefix_to_card.get(prefix)
        if card is None:
            continue
        digest = observation_content_digest(plan, key, card, mode, subject, key_phase)
        if digest is not None:
            recomputed_observations[key] = digest
    parsed["observation_digests"] = recomputed_observations

    stage_start = len(report.findings)
    compare_multiset(
        report,
        sorted(all_expected),
        sorted(parsed["declared_observation_digests"]),
        "plan observation-digest coverage",
        "R-PLAN-OBSERVATION-DIGESTS",
    )
    for key in sorted(all_expected):
        declared = parsed["declared_observation_digests"].get(key)
        expected_digest = recomputed_observations.get(key)
        if expected_digest is None:
            report.add(
                f"plan.bindings: `observation_digests[{key!r}]` has no recomputed observation content",
                "R-PLAN-OBSERVATION-DIGESTS",
            )
        elif declared != expected_digest:
            report.add(
                f"plan.bindings: `observation_digests[{key!r}]` does not equal the digest recomputed over the "
                "actual submitted observation",
                "R-PLAN-OBSERVATION-DIGESTS",
            )
    if parsed["declared_plan_digest"] != parsed["plan_digest"]:
        report.add(
            "plan.bindings: `plan_digest` does not equal the digest recomputed over the actual plan content",
            "R-PLAN-BINDINGS",
        )
    if parsed["declared_artifact_digest"] != parsed["artifact_digest"]:
        report.add(
            "plan.bindings: `artifact_digest` does not equal the digest recomputed over the approved artifact "
            "roster",
            "R-PLAN-BINDINGS",
        )
    note_stage(stage_start)

    policy_digests = {card: fixture_digest(fixture) for card, fixture in card_fixtures.items()}
    max_validity: Dict[str, Any] = {}
    for card, fixture in card_fixtures.items():
        policy = fixture.get("receipt_policy")
        if isinstance(policy, dict):
            max_validity[card] = policy.get("max_validity_seconds")
    authorities = policy_fixture.get("approved_provenance_authorities")
    offline_authorities = policy_fixture.get("offline_replay_authorities")
    context: Dict[str, Any] = {
        "plan_id": parsed["plan_id"],
        "plan_digest": parsed["plan_digest"],
        "artifact_digest": parsed["artifact_digest"],
        "observation_digests": parsed["observation_digests"],
        "policy_digests": policy_digests,
        "phase": phase,
        "as_of": as_of,
        "phase_started_at": parsed["phase_started_at"],
        "live": live,
        "max_validity": max_validity,
        "authorities": [str(item) for item in authorities] if isinstance(authorities, list) else [],
        "offline_authorities": [str(item) for item in offline_authorities] if isinstance(offline_authorities, list) else [],
    }

    stage_start = len(report.findings)
    revoked = validate_revocations(
        report, plan, parsed, card_fixtures, policy_fixture, effective_previous
    )
    note_stage(stage_start)

    receipts = plan.get("receipts")
    if not isinstance(receipts, list):
        report.add("plan: `receipts` must be a list", "R-RECEIPT-SCHEMA")
        receipts = []
    by_card: Dict[str, List[Any]] = collections.defaultdict(list)
    for index, receipt in enumerate(receipts):
        ctx = f"plan.receipts[{index}]"
        if not isinstance(receipt, dict):
            report.add(f"{ctx}: must be an object", "R-RECEIPT-SCHEMA")
            receipts_ok = False
            continue
        card = receipt.get("card")
        if not isinstance(card, str) or card not in cards:
            report.add(f"{ctx}: receipt card is not declared in plan `cards`", "R-RECEIPT-UNDECLARED-CARD")
            receipts_ok = False
            continue
        by_card[card].append(receipt)
        key = receipt.get("key")
        if isinstance(key, str) and key in revoked:
            report.add(f"{ctx}: receipt key was revoked by the prior-round revocation record", "R-RECEIPT-REVOKED")
            receipts_ok = False

    for card in cards:
        expected = expected_by_card.get(card)
        if expected is None:
            continue
        observed_keys: List[str] = []
        for receipt in by_card.get(card, []):
            key = receipt.get("key")
            observed_keys.append(key if isinstance(key, str) else "<non-string key>")
        if not compare_multiset(report, expected, observed_keys, f"{card} receipt keys", "R-RECEIPT-KEYS"):
            receipts_ok = False
        expected_set = set(expected)
        for receipt in by_card.get(card, []):
            key = receipt.get("key")
            if not isinstance(key, str) or key not in expected_set:
                report.add(f"{card}: a receipt key is not part of the expected per-phase receipt set", "R-RECEIPT-UNEXPECTED-KEY")
                receipts_ok = False
                continue
            if not validate_receipt(report, receipt, expected_key=key, card=card, context=context):
                receipts_ok = False

    # The credential status stays an independent calculation: a credential
    # failure alone never invalidates a structurally complete receipt set.
    credentials_ok = validate_credentials(report, plan, cards, card_fixtures)
    # Combine the per-receipt result with the explicit outcome of every
    # receipt-evidence validation stage so the public-write and public-exit
    # diagnostics below consume one consistent result.
    receipts_ok = receipts_ok and receipt_stage_ok
    validate_exit_policy(report, plan, policy_fixture, credentials_ok, receipts_ok)
    return receipts_ok, credentials_ok, parsed


# --------------------------------------------------------------------------- #
# CLI plumbing
# --------------------------------------------------------------------------- #


def acceptance_mode(args: argparse.Namespace) -> Optional[bool]:
    """``True`` for live acceptance, ``False`` for offline replay, ``None`` on a usage error."""
    offline = bool(getattr(args, "offline_replay", False))
    live = bool(getattr(args, "live_acceptance", False))
    if offline == live:
        return None
    return live


def load_inputs(args: argparse.Namespace) -> Tuple[Dict[str, Any], Dict[str, Dict[str, Any]], Dict[str, Any]]:
    plan = load_plan(args.plan)
    policy_fixture = load_fixture(POLICY_FIXTURE_PATH, POLICY_FIXTURE_SCHEMA, "policy fixture")
    declared = plan.get("cards") if isinstance(plan.get("cards"), list) else []
    card_fixtures: Dict[str, Dict[str, Any]] = {}
    for card in declared:
        if not isinstance(card, str) or card not in CARD_FIXTURES:
            continue
        schema, path = CARD_FIXTURES[card]
        if card == CARD and getattr(args, "fixture", None):
            path = Path(args.fixture)
        card_fixtures[card] = load_fixture(path, schema, f"{card} fixture")
    return plan, card_fixtures, policy_fixture


def emit(reports: Sequence[Report], as_json: bool, live: bool) -> int:
    ok = all(report.ok for report in reports)
    acceptance = "live-acceptance" if live else "offline-replay"
    if as_json:
        print(
            json.dumps(
                {"ok": ok, "acceptance": acceptance, "reports": [report.as_dict() for report in reports]},
                sort_keys=True,
            )
        )
    else:
        if not live:
            print("OFFLINE REPLAY (synthetic evidence) - NOT a release acceptance verdict")
        else:
            print("LIVE ACCEPTANCE REFUSED - no independent live provenance verifier is wired")
        for report in reports:
            print(f"{'PASS' if report.ok else 'FAIL'} card={report.card} mode={report.mode} acceptance={acceptance}")
            for finding in report.findings:
                print(f"  - {finding}")
            for key, value in sorted(report.metrics.items()):
                print(f"  {key}: {value}")
    return EXIT_OK if ok else EXIT_REJECTED


# --------------------------------------------------------------------------- #
# Card-specific fixture validation and subject derivation (SQR-451)
# --------------------------------------------------------------------------- #

INVENTORY_BINDING_KEYS: Tuple[str, ...] = (
    "task",
    "account",
    "repo",
    "directory",
    "scheduler",
    "program",
    "file_loaded",
)
QUIESCE_RECORD_KEYS: Tuple[str, ...] = ("task", "still_triggerable", "still_running", "signoff_at")
READONLY_KEYS: Tuple[str, ...] = ("inspected", "period", "writes")
PERIOD_KEYS: Tuple[str, ...] = ("start", "end")
WRITE_KEYS: Tuple[str, ...] = ("target", "kind")
SETTINGS_DIFF_KEYS: Tuple[str, ...] = ("task", "field", "from", "to", "order", "approved", "approval_id")
TRIGGER_KEYS: Tuple[str, ...] = ("observation_start", "executions")
EXECUTION_KEYS: Tuple[str, ...] = (
    "task",
    "invocations",
    "program",
    "scheduler_started",
    "execution_id",
    "quiesced_at",
    "rebound_at",
    "triggered_at",
)
RECOVER_RECORD_KEYS: Tuple[str, ...] = (
    "task",
    "original_task_id",
    "registration_id",
    "final_state",
    "retries",
    "replayed_by_original_id",
    "interrupt_kind",
    "interrupted_attempt",
    "interrupt_evidence",
    "replay_evidence",
    "interrupted_at",
)


def own_card_declared(report: Report, plan: Dict[str, Any]) -> bool:
    cards = plan.get("cards")
    if not isinstance(cards, list) or CARD not in cards:
        report.add(
            f"plan: card {CARD} is not declared in `cards`; this mode may not run against it",
            "R-PLAN-CARDS",
        )
        return False
    return True


def task_map(fixture: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    index, _problems = index_roster(
        fixture.get("tasks") if isinstance(fixture.get("tasks"), list) else [],
        "fixture `tasks`",
        "R-FIXTURE-CARD",
    )
    return index


def derive_mode_subjects(fixture: Dict[str, Any], mode: str) -> List[Tuple[str, Tuple[str, ...]]]:
    phases = fixture.get("phases") if isinstance(fixture.get("phases"), list) else []
    all_phases = tuple(str(phase) for phase in phases)
    tasks = task_map(fixture)
    if mode == "settings":
        return [
            (str(task_id), all_phases)
            for task_id, task in sorted(tasks.items())
            if task.get("file_loaded") is True
        ]
    if mode in ("inventory", "quiesce", "readonly", "trigger", "recover"):
        return [(str(task_id), all_phases) for task_id in sorted(tasks)]
    return []


def validate_card_fixture(fixture: Dict[str, Any]) -> List[str]:
    problems: List[str] = []
    tasks, task_problems = index_roster(
        fixture.get("tasks") if isinstance(fixture.get("tasks"), list) else [],
        "fixture `tasks`",
        "R-FIXTURE-CARD",
    )
    problems.extend(task_problems)
    if not tasks:
        problems.append("[R-FIXTURE-CARD] fixture `tasks` must be a non-empty list of objects with string ids")
    seen: List[str] = []
    for task_id in tasks:
        if task_id in seen:
            problems.append(f"[R-FIXTURE-CARD] fixture task {task_id!r} is duplicated")
        seen.append(task_id)
        task = tasks[task_id]
        for field in ("account", "repo", "directory", "scheduler", "expected_program", "state_before", "state_after"):
            if not isinstance(task.get(field), str) or not task.get(field):
                problems.append(f"[R-FIXTURE-CARD] task {task_id!r} must declare a string `{field}`")
        if not isinstance(task.get("should_trigger"), bool) or not isinstance(task.get("file_loaded"), bool):
            problems.append(f"[R-FIXTURE-CARD] task {task_id!r} must declare boolean trigger/file_loaded flags")
        if task.get("should_trigger") is True and not task.get("new_program"):
            problems.append(f"[R-FIXTURE-CARD] task {task_id!r} must declare `new_program` when it must trigger")
        if task.get("should_trigger") is not True and task.get("new_program") is not None:
            problems.append(f"[R-FIXTURE-CARD] task {task_id!r} must not declare `new_program` when it stays stopped")

    approvals = fixture.get("settings_approvals")
    if not isinstance(approvals, list) or not approvals:
        problems.append("[R-FIXTURE-CARD] fixture `settings_approvals` must be a non-empty list")
        approvals = []
    orders: List[int] = []
    approval_ids: List[str] = []
    approval_identities: List[Tuple[str, str]] = []
    for approval in approvals:
        if not isinstance(approval, dict):
            problems.append("[R-FIXTURE-CARD] fixture `settings_approvals` entries must be objects")
            continue
        task_id = approval.get("task")
        if task_id not in tasks:
            problems.append(f"[R-FIXTURE-CARD] settings approval names unknown task {task_id!r}")
        elif tasks[task_id].get("file_loaded") is not True:
            problems.append(f"[R-FIXTURE-CARD] settings approval targets unloaded task {task_id!r}")
        order = approval.get("order")
        if isinstance(order, bool) or not isinstance(order, int) or order < 0:
            problems.append("[R-FIXTURE-CARD] settings approval `order` must be a non-negative integer")
        else:
            orders.append(order)
        approval_id = canonical_id(approval.get("approval_id"))
        if approval_id is None:
            problems.append(
                "[R-FIXTURE-CARD] every frozen settings approval must carry a canonical `approval_id`"
            )
        else:
            approval_ids.append(approval_id)
        field = canonical_id(approval.get("field"))
        if field is None:
            problems.append("[R-FIXTURE-CARD] every frozen settings approval must carry a canonical `field`")
        elif isinstance(task_id, str):
            approval_identities.append((task_id, field))
        for bound in ("from", "to"):
            if not isinstance(approval.get(bound), str) or not approval[bound]:
                problems.append(f"[R-FIXTURE-CARD] settings approval `{bound}` must be a non-empty string")
    if len(set(orders)) != len(orders):
        problems.append("[R-FIXTURE-CARD] fixture `settings_approvals` orders must be unique")
    if len(set(approval_ids)) != len(approval_ids):
        problems.append("[R-FIXTURE-CARD] fixture `settings_approvals` approval ids must be unique")
    if len(set(approval_identities)) != len(approval_identities):
        problems.append("[R-FIXTURE-CARD] fixture `settings_approvals` (task, field) pairs must be unique")
    for task_id, task in tasks.items():
        if task.get("should_trigger") is True and (task_id, "program") not in approval_identities:
            problems.append(
                f"[R-FIXTURE-CARD] task {task_id!r} must trigger but has no frozen `program` rebinding approval"
            )

    recovery = fixture.get("recovery_table")
    if not isinstance(recovery, dict) or not recovery:
        problems.append("[R-FIXTURE-CARD] fixture `recovery_table` must be a non-empty object")
    else:
        for task_id in tasks:
            if task_id not in recovery:
                problems.append(f"[R-FIXTURE-CARD] fixture `recovery_table` has no entry for task {task_id!r}")

    scenarios = fixture.get("recovery_scenarios")
    if not isinstance(scenarios, dict) or not scenarios:
        problems.append("[R-FIXTURE-CARD] fixture `recovery_scenarios` must be a non-empty object")
    else:
        for task_id in tasks:
            scenario = scenarios.get(task_id)
            if not isinstance(scenario, dict):
                problems.append(f"[R-FIXTURE-CARD] fixture `recovery_scenarios` has no entry for task {task_id!r}")
                continue
            if canonical_id(scenario.get("interrupt_kind")) is None:
                problems.append(f"[R-FIXTURE-CARD] recovery scenario for {task_id!r} must freeze `interrupt_kind`")
            if canonical_id(scenario.get("registration_id")) is None:
                problems.append(f"[R-FIXTURE-CARD] recovery scenario for {task_id!r} must freeze `registration_id`")
            interrupted_attempt = scenario.get("interrupted_attempt")
            if isinstance(interrupted_attempt, bool) or not isinstance(interrupted_attempt, int) or interrupted_attempt < 1:
                problems.append(
                    f"[R-FIXTURE-CARD] recovery scenario for {task_id!r} must freeze a positive `interrupted_attempt`"
                )
            for field in ("expected_interrupt_evidence", "expected_replay_evidence"):
                if evidence_ref_problem(scenario.get(field)) is not None:
                    problems.append(
                        f"[R-FIXTURE-CARD] recovery scenario for {task_id!r} must freeze an approved `{field}`"
                    )
            minimum = scenario.get("min_retries")
            maximum = scenario.get("max_retries")
            if (
                isinstance(minimum, bool)
                or not isinstance(minimum, int)
                or minimum < 1
                or isinstance(maximum, bool)
                or not isinstance(maximum, int)
                or maximum < minimum
            ):
                problems.append(
                    f"[R-FIXTURE-CARD] recovery scenario for {task_id!r} must freeze a mandatory retry bound"
                )

    observation = fixture.get("trigger_observation")
    if not isinstance(observation, dict):
        problems.append("[R-FIXTURE-CARD] fixture `trigger_observation` must be an object")
    else:
        if parse_iso(observation.get("start")) is None:
            problems.append("[R-FIXTURE-CARD] `trigger_observation.start` must be an ISO-8601 timestamp")
        if observation.get("require_after_rebind") is not True:
            problems.append("[R-FIXTURE-CARD] `trigger_observation.require_after_rebind` must be exactly true")

    targets = fixture.get("readonly_targets")
    if not isinstance(targets, list) or not targets or not all(canonical_id(item) for item in targets):
        problems.append("[R-FIXTURE-CARD] fixture `readonly_targets` must be a non-empty canonical list")

    for mode in CARD_MODES:
        declared = sorted(fixture_subject_entries(fixture, mode))
        derived = sorted(derive_mode_subjects(fixture, mode))
        if declared != derived:
            problems.append(
                f"[R-FIXTURE-SUBJECTS] fixture `receipt_subjects[{mode!r}]` does not equal the roster-derived coverage"
            )
    return problems


# --------------------------------------------------------------------------- #
# modes
# --------------------------------------------------------------------------- #


def evaluate_inventory(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    tasks = task_map(fixture)
    section = report.mapping(plan.get("sqr451"), "plan.sqr451", "R-PLAN-SECTION")
    inventory = report.mapping(section.get("inventory"), "plan.sqr451.inventory", "R-PLAN-SECTION")
    bindings = report.sequence(inventory.get("bindings"), "plan.sqr451.inventory.bindings", "R-INVENTORY-COVERAGE")

    expected: List[Tuple[str, str, str, str, str, str, bool]] = []
    for task_id in sorted(tasks):
        task = tasks[task_id]
        expected.append(
            (
                task_id,
                str(task.get("account")),
                str(task.get("repo")),
                str(task.get("directory")),
                str(task.get("scheduler")),
                str(task.get("expected_program")),
                task.get("file_loaded") is True,
            )
        )
    observed: List[Tuple[str, str, str, str, str, str, bool]] = []
    for index, binding in enumerate(bindings):
        ctx = f"plan.sqr451.inventory.bindings[{index}]"
        report.closed(binding, ctx, INVENTORY_BINDING_KEYS, INVENTORY_BINDING_KEYS, "R-INVENTORY-SCHEMA")
        if not isinstance(binding, dict):
            continue
        task_id = report.canonical(binding, "task", ctx, "R-INVENTORY-SCHEMA")
        if task_id and task_id not in tasks:
            report.add(f"{ctx}: the task is not a frozen maintenance task", "R-INVENTORY-ROSTER")
        loaded = binding.get("file_loaded")
        if not isinstance(loaded, bool):
            report.add(f"{ctx}: `file_loaded` must be a boolean", "R-INVENTORY-FILE-LOADED")
            loaded = not loaded
        observed.append(
            (
                task_id,
                report.string(binding, "account", ctx, "R-INVENTORY-SCHEMA"),
                report.string(binding, "repo", ctx, "R-INVENTORY-SCHEMA"),
                report.string(binding, "directory", ctx, "R-INVENTORY-SCHEMA"),
                report.string(binding, "scheduler", ctx, "R-INVENTORY-SCHEMA"),
                report.string(binding, "program", ctx, "R-INVENTORY-SCHEMA"),
                loaded,
            )
        )
    compare_multiset(report, expected, observed, "scheduled binding roster", "R-INVENTORY-ROSTER")
    report.metrics["bindings"] = len(bindings)


def evaluate_quiesce(
    report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]
) -> None:
    tasks = task_map(fixture)
    section = report.mapping(plan.get("sqr451"), "plan.sqr451", "R-PLAN-SECTION")
    quiesce = report.mapping(section.get("quiesce"), "plan.sqr451.quiesce", "R-PLAN-SECTION")
    records = report.sequence(quiesce.get("records"), "plan.sqr451.quiesce.records", "R-QUIESCE-COVERAGE")
    as_of = parsed["as_of"]
    phase_started_at = parsed["phase_started_at"]

    observed: List[str] = []
    for index, record in enumerate(records):
        ctx = f"plan.sqr451.quiesce.records[{index}]"
        report.closed(record, ctx, QUIESCE_RECORD_KEYS, QUIESCE_RECORD_KEYS, "R-QUIESCE-SCHEMA")
        if not isinstance(record, dict):
            continue
        task_id = report.canonical(record, "task", ctx, "R-QUIESCE-SCHEMA")
        if task_id and task_id not in tasks:
            report.add(f"{ctx}: the task is not a frozen maintenance task", "R-QUIESCE-ROSTER")
        observed.append(task_id)
        report.flag(record, "still_triggerable", False, ctx, "R-QUIESCE-TRIGGERABLE")
        report.flag(record, "still_running", False, ctx, "R-QUIESCE-RUNNING")
        signoff = report.timestamp(record, "signoff_at", ctx, "R-QUIESCE-SIGNOFF")
        if signoff is not None:
            if as_of is not None and signoff > as_of:
                report.add(f"{ctx}: `signoff_at` is after the evaluation instant", "R-QUIESCE-SIGNOFF")
            if phase_started_at is not None and signoff < phase_started_at:
                report.add(f"{ctx}: `signoff_at` precedes the trusted phase start", "R-QUIESCE-SIGNOFF")
    compare_multiset(report, sorted(tasks), sorted(observed), "quiesce coverage", "R-QUIESCE-COVERAGE")
    report.metrics["records"] = len(records)


def evaluate_readonly(
    report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]
) -> None:
    targets = fixture.get("readonly_targets") if isinstance(fixture.get("readonly_targets"), list) else []
    section = report.mapping(plan.get("sqr451"), "plan.sqr451", "R-PLAN-SECTION")
    readonly = report.closed(
        section.get("readonly"), "plan.sqr451.readonly", READONLY_KEYS, READONLY_KEYS, "R-READONLY-SCHEMA"
    )
    inspected = report.string_list(readonly, "inspected", "plan.sqr451.readonly", code="R-READONLY-TARGETS")
    compare_multiset(
        report,
        sorted(str(item) for item in targets),
        sorted(inspected),
        "read-only inspection targets",
        "R-READONLY-TARGETS",
    )

    period = report.closed(
        readonly.get("period"), "plan.sqr451.readonly.period", PERIOD_KEYS, PERIOD_KEYS, "R-READONLY-PERIOD"
    )
    start = report.timestamp(period, "start", "plan.sqr451.readonly.period", "R-READONLY-PERIOD")
    end = report.timestamp(period, "end", "plan.sqr451.readonly.period", "R-READONLY-PERIOD")
    if start is not None and end is not None and end < start:
        report.add("plan.sqr451.readonly.period: `end` must not be before `start`", "R-READONLY-PERIOD")
    if end is not None and parsed["as_of"] is not None and end > parsed["as_of"]:
        report.add("plan.sqr451.readonly.period: `end` must not be after the evaluation instant", "R-READONLY-PERIOD")
    if start is not None and parsed["phase_started_at"] is not None and start < parsed["phase_started_at"]:
        report.add("plan.sqr451.readonly.period: `start` precedes the trusted phase start", "R-READONLY-PERIOD")

    writes = report.sequence(readonly.get("writes"), "plan.sqr451.readonly.writes", "R-READONLY-WRITE")
    for index, write in enumerate(writes):
        ctx = f"plan.sqr451.readonly.writes[{index}]"
        report.closed(write, ctx, WRITE_KEYS, WRITE_KEYS, "R-READONLY-WRITE")
        if not isinstance(write, dict):
            continue
        report.string(write, "target", ctx, "R-READONLY-WRITE")
        report.string(write, "kind", ctx, "R-READONLY-WRITE")
    if writes:
        report.add(
            f"plan.sqr451.readonly: {len(writes)} write(s) recorded during the read-only preflight period; "
            "the count must be zero",
            "R-READONLY-WRITE",
        )
    report.metrics["writes"] = len(writes)


def frozen_settings_approvals(fixture: Dict[str, Any]) -> Dict[Tuple[str, str], Dict[str, Any]]:
    """The frozen ``(task, field)`` settings approvals, including their approval identity."""
    index: Dict[Tuple[str, str], Dict[str, Any]] = {}
    for approval in fixture.get("settings_approvals") or []:
        if not isinstance(approval, dict):
            continue
        task_id = approval.get("task")
        field = approval.get("field")
        if isinstance(task_id, str) and isinstance(field, str):
            index[(task_id, field)] = approval
    return index


def evaluate_settings(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    tasks = task_map(fixture)
    approvals = [item for item in (fixture.get("settings_approvals") or []) if isinstance(item, dict)]
    frozen_approvals = frozen_settings_approvals(fixture)
    section = report.mapping(plan.get("sqr451"), "plan.sqr451", "R-PLAN-SECTION")
    settings = report.mapping(section.get("settings"), "plan.sqr451.settings", "R-PLAN-SECTION")
    diffs = report.sequence(settings.get("diffs"), "plan.sqr451.settings.diffs", "R-SETTINGS-COVERAGE")

    expected: List[Tuple[str, str, str, str]] = []
    expected_order: Dict[Tuple[str, str], int] = {}
    for approval in approvals:
        key = (str(approval.get("task")), str(approval.get("field")))
        expected.append((key[0], key[1], str(approval.get("from")), str(approval.get("to"))))
        order = approval.get("order")
        if isinstance(order, int) and not isinstance(order, bool):
            expected_order[key] = order

    observed: List[Tuple[str, str, str, str]] = []
    orders: List[int] = []
    for index, diff in enumerate(diffs):
        ctx = f"plan.sqr451.settings.diffs[{index}]"
        report.closed(diff, ctx, SETTINGS_DIFF_KEYS, SETTINGS_DIFF_KEYS, "R-SETTINGS-SCHEMA")
        if not isinstance(diff, dict):
            continue
        task_id = report.canonical(diff, "task", ctx, "R-SETTINGS-SCHEMA")
        field = report.canonical(diff, "field", ctx, "R-SETTINGS-SCHEMA")
        observed.append(
            (
                task_id,
                field,
                report.string(diff, "from", ctx, "R-SETTINGS-SCHEMA"),
                report.string(diff, "to", ctx, "R-SETTINGS-SCHEMA"),
            )
        )
        task = tasks.get(task_id)
        if task is not None and task.get("file_loaded") is not True:
            report.add(
                f"{ctx}: the task has no loaded schedule file and may not receive a settings diff",
                "R-SETTINGS-UNLOADED",
            )
        order = report.integer(diff, "order", ctx, minimum=0, code="R-SETTINGS-ORDER")
        orders.append(order)
        expected_value = expected_order.get((task_id, field))
        if expected_value is None:
            report.add(f"{ctx}: no frozen approval exists for this task and field", "R-SETTINGS-UNAPPROVED")
        elif order != expected_value:
            report.add(f"{ctx}: the order does not equal the frozen approval order", "R-SETTINGS-ORDER")
        report.flag(diff, "approved", True, ctx, "R-SETTINGS-UNAPPROVED")
        observed_approval_id = report.canonical(diff, "approval_id", ctx, "R-SETTINGS-UNAPPROVED")
        frozen_approval = frozen_approvals.get((task_id, field))
        if (
            frozen_approval is not None
            and observed_approval_id
            and observed_approval_id != frozen_approval.get("approval_id")
        ):
            report.add(
                f"{ctx}: `approval_id` does not equal the frozen approval identity for this task and field",
                "R-SETTINGS-UNAPPROVED",
            )
    compare_multiset(report, expected, observed, "approved schedule/config diff set", "R-SETTINGS-COVERAGE")
    if orders and sorted(orders) != orders:
        report.add("plan.sqr451.settings.diffs: the applied order is not the approved sequence", "R-SETTINGS-ORDER")
    if len(set(orders)) != len(orders):
        report.add("plan.sqr451.settings.diffs: duplicated order values", "R-SETTINGS-ORDER")
    report.metrics["diffs"] = len(diffs)


def evaluate_trigger(
    report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]
) -> None:
    tasks = task_map(fixture)
    observation = fixture.get("trigger_observation") if isinstance(fixture.get("trigger_observation"), dict) else {}
    frozen_start = parse_iso(observation.get("start"))
    as_of = parsed["as_of"]
    phase_started_at = parsed["phase_started_at"]
    section = report.mapping(plan.get("sqr451"), "plan.sqr451", "R-PLAN-SECTION")
    trigger = report.closed(
        section.get("trigger"), "plan.sqr451.trigger", TRIGGER_KEYS, TRIGGER_KEYS, "R-TRIGGER-SCHEMA"
    )
    declared_start = report.timestamp(trigger, "observation_start", "plan.sqr451.trigger", "R-TRIGGER-INTERVAL")
    if frozen_start is None:
        report.add("fixture: `trigger_observation.start` is unusable", "R-FIXTURE-CARD")
    elif declared_start is not None and declared_start != frozen_start:
        report.add(
            "plan.sqr451.trigger: `observation_start` does not equal the frozen observation interval start",
            "R-TRIGGER-INTERVAL",
        )
    executions = report.sequence(trigger.get("executions"), "plan.sqr451.trigger.executions", "R-TRIGGER-COVERAGE")

    # Join the independent quiescence signoff and the frozen `program` rebinding
    # approval by original task identity.  One shared validated quiescence index
    # serves both --trigger and --recover.
    quiescence_by_task = validated_quiescence_index(
        report, section, parsed, tasks, "R-TRIGGER-QUIESCENCE"
    )

    frozen_program_approvals = {
        task_id: approval
        for (task_id, field), approval in frozen_settings_approvals(fixture).items()
        if field == "program"
    }
    settings_section = report.mapping(section.get("settings"), "plan.sqr451.settings", "R-PLAN-SECTION")
    settings_diffs = report.sequence(
        settings_section.get("diffs"), "plan.sqr451.settings.diffs", "R-TRIGGER-SETTINGS-APPROVAL"
    )
    program_approvals: Dict[str, Dict[str, Any]] = {}
    for index, diff in enumerate(settings_diffs):
        diff_ctx = f"plan.sqr451.settings.diffs[{index}]"
        if not isinstance(diff, dict):
            report.add(f"{diff_ctx}: must be an object", "R-TRIGGER-SETTINGS-APPROVAL")
            continue
        # The trigger gate consumes the program rebinding approvals, so it must
        # enforce the SAME closed schema (including the required frozen `order`)
        # that the dedicated --settings evaluator enforces.
        report.closed(diff, diff_ctx, SETTINGS_DIFF_KEYS, SETTINGS_DIFF_KEYS, "R-TRIGGER-SETTINGS-APPROVAL")
        order = report.integer(
            diff, "order", diff_ctx, minimum=0, code="R-TRIGGER-SETTINGS-APPROVAL"
        )
        task_id = diff.get("task")
        if not isinstance(task_id, str) or not task_id:
            continue
        if diff.get("field") != "program":
            # An unrelated approved settings diff for the same task may never
            # authorize execution of the new program.
            continue
        if diff.get("approved") is not True:
            report.add(
                f"{diff_ctx}: the `program` rebinding diff for {task_id!r} is not independently approved",
                "R-TRIGGER-SETTINGS-APPROVAL",
            )
            continue
        approval_id = canonical_id(diff.get("approval_id"))
        if approval_id is None:
            report.add(
                f"{diff_ctx}: the `program` rebinding diff for {task_id!r} carries no canonical approval id",
                "R-TRIGGER-SETTINGS-APPROVAL",
            )
            continue
        frozen = frozen_program_approvals.get(task_id)
        if frozen is None:
            report.add(
                f"{diff_ctx}: no frozen `program` rebinding approval exists for {task_id!r}",
                "R-TRIGGER-SETTINGS-APPROVAL",
            )
            continue
        if (
            diff.get("from") != frozen.get("from")
            or diff.get("to") != frozen.get("to")
            or approval_id != frozen.get("approval_id")
            or order != frozen.get("order")
        ):
            report.add(
                f"{diff_ctx}: the `program` rebinding diff for {task_id!r} does not equal the frozen approval "
                "(task, field, from, to, approval id, order)",
                "R-TRIGGER-SETTINGS-APPROVAL",
            )
            continue
        if task_id in program_approvals:
            report.add(
                f"{diff_ctx}: duplicated `program` rebinding approval for {task_id!r}",
                "R-TRIGGER-SETTINGS-APPROVAL",
            )
            continue
        program_approvals[task_id] = diff

    observed: List[str] = []
    execution_ids: List[str] = []
    for index, record in enumerate(executions):
        ctx = f"plan.sqr451.trigger.executions[{index}]"
        report.closed(record, ctx, EXECUTION_KEYS, EXECUTION_KEYS, "R-TRIGGER-SCHEMA")
        if not isinstance(record, dict):
            continue
        task_id = report.canonical(record, "task", ctx, "R-TRIGGER-SCHEMA")
        task = tasks.get(task_id)
        if task is None:
            report.add(f"{ctx}: the task is not a frozen maintenance task", "R-TRIGGER-ROSTER")
            continue
        observed.append(task_id)
        invocations = report.integer(record, "invocations", ctx, minimum=0, code="R-TRIGGER-INVOCATIONS")
        expected_invocations = task.get("expected_invocations")
        if invocations != expected_invocations:
            report.add(
                f"{ctx}: invocations do not equal the frozen expectation "
                "(retired tasks must be invoked zero times, opening tasks exactly once)",
                "R-TRIGGER-INVOCATIONS",
            )
        if task.get("should_trigger") is True:
            program = report.string(record, "program", ctx, "R-TRIGGER-PROGRAM")
            if program and program != task.get("new_program"):
                report.add(f"{ctx}: the executed program is not the approved program", "R-TRIGGER-PROGRAM")
            report.flag(record, "scheduler_started", True, ctx, "R-TRIGGER-SCHEDULER")
            execution_id = report.canonical(record, "execution_id", ctx, "R-TRIGGER-EXECUTION-ID")
            if execution_id:
                execution_ids.append(execution_id)
            quiesced_at = report.timestamp(record, "quiesced_at", ctx, "R-TRIGGER-INTERVAL")
            rebound_at = report.timestamp(record, "rebound_at", ctx, "R-TRIGGER-INTERVAL")
            triggered_at = report.timestamp(record, "triggered_at", ctx, "R-TRIGGER-INTERVAL")
            if None not in (quiesced_at, rebound_at, triggered_at):
                if frozen_start is not None and quiesced_at < frozen_start:
                    report.add(
                        f"{ctx}: the execution interval starts before the frozen observation interval",
                        "R-TRIGGER-INTERVAL",
                    )
                if quiesced_at > rebound_at:
                    report.add(f"{ctx}: `rebound_at` precedes `quiesced_at`", "R-TRIGGER-INTERVAL")
                if rebound_at > triggered_at:
                    report.add(f"{ctx}: the execution precedes the approved rebinding", "R-TRIGGER-INTERVAL")
                if as_of is not None and triggered_at > as_of:
                    report.add(f"{ctx}: `triggered_at` is after the evaluation instant", "R-TRIGGER-INTERVAL")
                if phase_started_at is not None and quiesced_at < phase_started_at:
                    report.add(f"{ctx}: the execution precedes the trusted phase start", "R-TRIGGER-INTERVAL")
                # The independently recorded stop-handoff boundary must precede rebinding
                # and execution.
                signoff = quiescence_by_task.get(task_id)
                if signoff is None:
                    report.add(
                        f"{ctx}: no independent quiescence signoff exists for this original task",
                        "R-TRIGGER-QUIESCENCE",
                    )
                else:
                    if quiesced_at < signoff:
                        report.add(
                            f"{ctx}: the recorded quiescence precedes the independent stop-handoff signoff",
                            "R-TRIGGER-QUIESCENCE",
                        )
                    if rebound_at < signoff:
                        report.add(
                            f"{ctx}: the rebinding precedes the independent stop-handoff signoff",
                            "R-TRIGGER-QUIESCENCE",
                        )
                    if triggered_at < signoff:
                        report.add(
                            f"{ctx}: the scheduled execution precedes the independent stop-handoff signoff",
                            "R-TRIGGER-QUIESCENCE",
                        )
                if task_id not in program_approvals:
                    report.add(
                        f"{ctx}: no independently recorded `program` rebinding approval exists for this task",
                        "R-TRIGGER-SETTINGS-APPROVAL",
                    )
        else:
            if record.get("execution_id") is not None:
                report.add(f"{ctx}: a task that must stay stopped may not record an execution id", "R-TRIGGER-STOPPED")
            if record.get("program") is not None:
                report.add(f"{ctx}: a task that must stay stopped may not record an executed program", "R-TRIGGER-STOPPED")
            if record.get("triggered_at") is not None:
                report.add(f"{ctx}: a task that must stay stopped may not record a trigger timestamp", "R-TRIGGER-STOPPED")
            if record.get("quiesced_at") is not None or record.get("rebound_at") is not None:
                report.add(
                    f"{ctx}: a task that must stay stopped may not record quiescence or rebinding timestamps",
                    "R-TRIGGER-STOPPED",
                )
            report.flag(record, "scheduler_started", False, ctx, "R-TRIGGER-SCHEDULER")
    compare_multiset(report, sorted(tasks), sorted(observed), "trigger coverage", "R-TRIGGER-COVERAGE")
    if len(set(execution_ids)) != len(execution_ids):
        report.add("plan.sqr451.trigger.executions: execution ids are not unique", "R-TRIGGER-EXECUTION-ID")
    report.metrics["executions"] = len(executions)


def evaluate_recover(
    report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]
) -> None:
    tasks = task_map(fixture)
    table = fixture.get("recovery_table") if isinstance(fixture.get("recovery_table"), dict) else {}
    scenarios = fixture.get("recovery_scenarios") if isinstance(fixture.get("recovery_scenarios"), dict) else {}
    section = report.mapping(plan.get("sqr451"), "plan.sqr451", "R-PLAN-SECTION")
    recover = report.mapping(section.get("recover"), "plan.sqr451.recover", "R-PLAN-SECTION")
    records = report.sequence(recover.get("records"), "plan.sqr451.recover.records", "R-RECOVER-COVERAGE")
    as_of = parsed["as_of"]
    phase_started_at = parsed["phase_started_at"]

    # The applicable handoff boundary comes from the SAME validated quiescence index
    # that --trigger consumes: unique original-task identity, a valid in-phase
    # timestamp, `still_running: false` and `still_triggerable: false`.
    quiescence_by_task = validated_quiescence_index(
        report, section, parsed, tasks, "R-RECOVER-HANDOFF"
    )

    observed: List[str] = []
    for index, record in enumerate(records):
        ctx = f"plan.sqr451.recover.records[{index}]"
        report.closed(record, ctx, RECOVER_RECORD_KEYS, RECOVER_RECORD_KEYS, "R-RECOVER-SCHEMA")
        if not isinstance(record, dict):
            continue
        task_id = report.canonical(record, "task", ctx, "R-RECOVER-SCHEMA")
        observed.append(task_id)
        original = report.canonical(record, "original_task_id", ctx, "R-RECOVER-ORIGINAL-ID")
        if original and original != task_id:
            report.add(f"{ctx}: the interrupted task must be replayed by its original id", "R-RECOVER-ORIGINAL-ID")
        registration_id = report.canonical(record, "registration_id", ctx, "R-RECOVER-REGISTRATION")
        state = report.canonical(record, "final_state", ctx, "R-RECOVER-STATE")
        expected_state = table.get(task_id)
        if expected_state is None:
            report.add(f"{ctx}: the task has no frozen recovery state", "R-RECOVER-STATE")
        elif state != expected_state:
            report.add(f"{ctx}: final_state does not equal the independent recovery table", "R-RECOVER-STATE")
        scenario = scenarios.get(task_id) if isinstance(scenarios.get(task_id), dict) else {}
        if scenario.get("registration_id") is not None and registration_id != scenario.get("registration_id"):
            report.add(
                f"{ctx}: `registration_id` does not equal the frozen registration for this original task",
                "R-RECOVER-REGISTRATION",
            )
        frozen_attempt = scenario.get("interrupted_attempt")
        observed_attempt = record.get("interrupted_attempt")
        if isinstance(frozen_attempt, int) and not isinstance(frozen_attempt, bool):
            if isinstance(observed_attempt, bool) or not isinstance(observed_attempt, int):
                report.add(
                    f"{ctx}: `interrupted_attempt` must be an integer (booleans excluded)",
                    "R-RECOVER-ATTEMPT",
                )
            elif observed_attempt != frozen_attempt:
                report.add(
                    f"{ctx}: `interrupted_attempt` does not equal the frozen attempt sequence",
                    "R-RECOVER-ATTEMPT",
                )
        minimum = scenario.get("min_retries")
        maximum = scenario.get("max_retries")
        retries = report.integer(
            record,
            "retries",
            ctx,
            minimum=minimum if isinstance(minimum, int) else None,
            maximum=maximum if isinstance(maximum, int) else None,
            code="R-RECOVER-RETRY-BOUND",
        )
        report.flag(record, "replayed_by_original_id", True, ctx, "R-RECOVER-ORIGINAL-ID")
        interrupt_kind = report.canonical(record, "interrupt_kind", ctx, "R-RECOVER-INTERRUPTION")
        if interrupt_kind and interrupt_kind != scenario.get("interrupt_kind"):
            report.add(f"{ctx}: the interruption kind is not the frozen mandatory scenario", "R-RECOVER-INTERRUPTION")
        report.evidence(record, "interrupt_evidence", ctx, "R-RECOVER-INTERRUPTION")
        report.evidence(record, "replay_evidence", ctx, "R-RECOVER-INTERRUPTION")
        # The interruption and replay evidence must be bound to the same original
        # registration, scenario and attempt sequence.
        for field in ("interrupt_evidence", "replay_evidence"):
            expected_ref = scenario.get(f"expected_{field}")
            if expected_ref is None:
                continue
            if record.get(field) != expected_ref:
                report.add(
                    f"{ctx}: `{field}` is not bound to this original registration, scenario and attempt sequence",
                    "R-RECOVER-EVIDENCE-BINDING",
                )
        interrupted_at = report.timestamp(record, "interrupted_at", ctx, "R-RECOVER-INTERRUPTION")
        if interrupted_at is not None:
            if as_of is not None and interrupted_at > as_of:
                report.add(f"{ctx}: `interrupted_at` is after the evaluation instant", "R-RECOVER-INTERRUPTION")
            if phase_started_at is not None and interrupted_at < phase_started_at:
                report.add(f"{ctx}: `interrupted_at` precedes the trusted phase start", "R-RECOVER-INTERRUPTION")
            signoff = quiescence_by_task.get(task_id)
            if signoff is None:
                report.add(
                    f"{ctx}: no applicable handoff boundary exists for this original registration",
                    "R-RECOVER-HANDOFF",
                )
            elif interrupted_at < signoff:
                report.add(
                    f"{ctx}: the interruption precedes the applicable handoff boundary",
                    "R-RECOVER-HANDOFF",
                )
    compare_multiset(report, sorted(tasks), sorted(observed), "recover coverage", "R-RECOVER-COVERAGE")
    report.metrics["records"] = len(records)


def validated_quiescence_index(
    report: Report,
    section: Dict[str, Any],
    parsed: Dict[str, Any],
    tasks: Dict[str, Dict[str, Any]],
    code: str,
) -> Dict[str, datetime]:
    """One shared, validated independent stop-handoff index for --trigger and --recover.

    Every record must satisfy the closed ``QUIESCE_RECORD_KEYS`` schema (so an
    undeclared signoff field can never be consumed by a dependent handoff gate)
    and must carry a unique canonical identity that belongs to the frozen
    original-task roster, a usable in-phase ``signoff_at`` timestamp,
    ``still_running: false`` and ``still_triggerable: false``.

    The indexed signoff multiset must additionally cover the frozen
    original-task roster exactly, so an unrelated canonical identity and a
    substituted original task can never satisfy a dependent handoff gate that
    the dedicated --quiesce evaluator would reject.
    """
    quiesce = report.mapping(section.get("quiesce"), "plan.sqr451.quiesce", "R-PLAN-SECTION")
    records = report.sequence(quiesce.get("records"), "plan.sqr451.quiesce.records", code)
    as_of = parsed["as_of"]
    phase_started_at = parsed["phase_started_at"]
    index: Dict[str, datetime] = {}
    observed: List[str] = []
    for position, record in enumerate(records):
        ctx = f"plan.sqr451.quiesce.records[{position}]"
        if not isinstance(record, dict):
            report.add(f"{ctx}: must be an object", code)
            continue
        report.closed(record, ctx, QUIESCE_RECORD_KEYS, QUIESCE_RECORD_KEYS, code)
        task_id = canonical_id(record.get("task"))
        if task_id is None:
            report.add(f"{ctx}: `task` must be a canonical original-task identifier", code)
            continue
        observed.append(task_id)
        if task_id not in tasks:
            report.add(f"{ctx}: the task is not a frozen original maintenance task", code)
        if task_id in index:
            report.add(f"{ctx}: duplicated independent quiescence signoff for {task_id!r}", code)
            continue
        if record.get("still_running") is not False:
            report.add(
                f"{ctx}: the independent quiescence signoff for {task_id!r} reports a task that is still running",
                code,
            )
        if record.get("still_triggerable") is not False:
            report.add(
                f"{ctx}: the independent quiescence signoff for {task_id!r} reports a task that is still triggerable",
                code,
            )
        signoff = parse_iso(record.get("signoff_at"))
        if signoff is None:
            report.add(
                f"{ctx}: the independent quiescence signoff for {task_id!r} has no usable timestamp",
                code,
            )
            continue
        if phase_started_at is not None and signoff < phase_started_at:
            report.add(f"{ctx}: `signoff_at` precedes the trusted phase start", code)
        if as_of is not None and signoff > as_of:
            report.add(f"{ctx}: `signoff_at` is after the evaluation instant", code)
        index[task_id] = signoff
    compare_multiset(report, sorted(tasks), sorted(observed), "quiesce coverage", code)
    return index


MODE_EVALUATORS = {
    "inventory": lambda report, fixture, plan, parsed: evaluate_inventory(report, fixture, plan),
    "quiesce": evaluate_quiesce,
    "readonly": evaluate_readonly,
    "settings": lambda report, fixture, plan, parsed: evaluate_settings(report, fixture, plan),
    "trigger": evaluate_trigger,
    "recover": evaluate_recover,
}


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def evaluate_mode(
    mode: str,
    plan: Dict[str, Any],
    card_fixtures: Dict[str, Dict[str, Any]],
    policy_fixture: Dict[str, Any],
    live: bool,
) -> Report:
    report = Report(CARD, mode)
    if not own_card_declared(report, plan):
        return report
    receipts_ok, credentials_ok, parsed = complete_plan_gate(report, plan, card_fixtures, policy_fixture, live)
    fixture = card_fixtures.get(CARD)
    if fixture is None:
        report.add("the frozen SQR-451 fixture could not be loaded (fail closed)", "R-FIXTURE-MISSING")
        return report
    add_problems(report, validate_card_fixture(fixture), "R-FIXTURE-CARD")
    add_problems(report, validate_receipt_fixture_mode_sets(fixture, CARD, policy_fixture), "R-FIXTURE-MODES")
    evaluator = MODE_EVALUATORS.get(mode)
    if evaluator is None:
        raise ValueError(f"unknown mode {mode!r}")
    evaluator(report, fixture, plan, parsed)
    report.metrics["phase"] = parsed["phase"]
    report.metrics["credentials_ok"] = credentials_ok
    report.metrics["receipts_ok"] = receipts_ok
    report.metrics["acceptance"] = "live-acceptance" if live else "offline-replay"
    return report


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="sqr451_maintenance.py",
        description="Verify the handoff of maintenance scheduled tasks registered before the swap (SQR-451).",
    )
    parser.add_argument("--inventory", action="store_true", help="actual scheduled binding roster")
    parser.add_argument("--quiesce", action="store_true", help="stop-signoff must leave no triggerable or running old task")
    parser.add_argument("--readonly", action="store_true", help="read-only preflight must record zero writes")
    parser.add_argument("--settings", action="store_true", help="post-swap schedule/config diffs must match the approvals")
    parser.add_argument("--trigger", action="store_true", help="real scheduler execution records")
    parser.add_argument("--recover", action="store_true", help="final state after an interrupted retry")
    parser.add_argument("--offline-replay", dest="offline_replay", action="store_true", help="synthetic offline replay (never a release acceptance verdict)")
    parser.add_argument("--live-acceptance", dest="live_acceptance", action="store_true", help="live release acceptance; fails closed without authenticated provenance")
    parser.add_argument("--plan", help="trust plan JSON (libra-sqr-trust-plan/1); '-' reads stdin")
    parser.add_argument("--fixture", default=str(DEFAULT_FIXTURE))
    parser.add_argument("--json", action="store_true")
    return parser


def run(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    modes = [
        mode
        for mode, selected in (
            ("inventory", args.inventory),
            ("quiesce", args.quiesce),
            ("readonly", args.readonly),
            ("settings", args.settings),
            ("trigger", args.trigger),
            ("recover", args.recover),
        )
        if selected
    ]
    if not modes:
        print(
            "usage error: choose at least one of --inventory, --quiesce, --readonly, --settings, --trigger, --recover",
            file=sys.stderr,
        )
        return EXIT_USAGE
    if not args.plan:
        print("usage error: --plan is required (normally \"${SQR_TRUST_PLAN}\"; '-' reads stdin)", file=sys.stderr)
        return EXIT_USAGE
    live = acceptance_mode(args)
    if live is None:
        print("usage error: choose exactly one of --offline-replay or --live-acceptance", file=sys.stderr)
        return EXIT_USAGE
    try:
        plan, card_fixtures, policy_fixture = load_inputs(args)
    except InputError as exc:
        print(f"INPUT ERROR [{exc.code}] {exc}", file=sys.stderr)
        return EXIT_INPUT
    reports = [evaluate_mode(mode, plan, card_fixtures, policy_fixture, live) for mode in modes]
    return emit(reports, bool(args.json), live)


if __name__ == "__main__":
    sys.exit(run())
