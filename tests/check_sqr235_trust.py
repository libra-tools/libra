#!/usr/bin/env python3
"""Per-generation upgrade trust deadline, transition path and receipt gate (SQR-235).

This checker is the SQR-235 hub.  It is **read-only and offline**: it never
executes an installer, never contacts a release channel, never writes to the
repository and never fabricates a signature, a key or a receipt.  It reads the
frozen policy fixture ``tests/fixtures/sqr235_trust.json``
(``libra-sqr235-trust/1``) and an independently produced trust plan (``--plan``,
normally ``${SQR_TRUST_PLAN}``; ``-`` reads the plan from stdin) of schema
``libra-sqr-trust-plan/1``.

Acceptance mode
---------------
Exactly one of ``--offline-replay`` or ``--live-acceptance`` is required.

* ``--offline-replay`` replays synthetic evidence.  Every fixture, the plan and
  every receipt must declare ``synthetic: true`` and a receipt may never claim
  authenticated provenance.  A passing offline replay is **not** a release
  acceptance verdict.
* ``--live-acceptance`` is **unconditionally refused** (``R-LIVE-VERIFIER-NOT-WIRED``):
  no independent live provenance verifier is wired into this offline tool, so the
  supplied ``authenticated``, ``synthetic``, ``authority``, ``signer_id`` and
  ``signature_ref`` metadata can never authorize live acceptance.  The existing
  synthetic-rejection findings (``R-LIVE-SYNTHETIC-FIXTURE``,
  ``R-LIVE-SYNTHETIC-PLAN``, ``R-LIVE-SYNTHETIC-RECEIPT``,
  ``R-LIVE-PROVENANCE-UNAUTHENTICATED``, ``R-LIVE-PROVENANCE-AUTHORITY``) are still
  emitted as additional diagnostics.  Live acceptance only becomes available once an
  independent provenance verifier is integrated and its successful result is required.

Modes
-----
``--window``
    Observation-window effective start, restart chronology, boundary
    completeness, deadline sufficiency, approved compatibility path and an
    independently verified transitional artifact.

``--protocol-matrix``
    Per-generation visa coverage and protocol capability, complete and unique
    frozen manifest platform/channel coverage, per-combination execution
    observations, the four recomputed group denominators and the separation of
    the never-stable ``v0.31.0`` label from the current signed fix.

``--receipts``
    Cross-card receipt gate over every declared card.

Every mode additionally runs the complete-plan gate: closed plan/receipt/
credential schemas, canonical identities, exact digest bindings (plan, artifact,
per-key observation and frozen policy digest), receipt issuance/expiry against
the trusted phase interval, authoritative prior-round revocation coverage, the
independently authorized public-exit policy and public-write reconciliation.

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
* The replay context is now a frozen **per-phase schedule**
  (``offline_replay_context.phases``): every supported synthetic replay scenario
  freezes its exact ``phase_started_at`` and its exact ``as_of``.  A plan may no
  longer select either instant inside a broad window (``R-REPLAY-CONTEXT``).
* ``recalibration.completed_before`` must lie strictly inside the predecessor
  phase's frozen replay interval (``R-RECALIBRATION``), and a recalibrated
  ``--window`` round must reconcile with the plan-level boundary and the same
  interval (``R-WINDOW-RECALIBRATION``).
* Every strict version validator uses the same strictly-ASCII three-component
  ``MAJOR.MINOR.PATCH`` grammar (optional ``-beta.<N>`` prerelease); non-ASCII
  decimal digits, leading zeroes and any other component count are rejected
  before any numeric comparison.
* The shared structural gate enforces the required member **type** of every
  member of every known mode container (``R-PLAN-SECTION``), and
  ``old_label_separation`` and its label records are closed schemas
  (``R-LABEL-SEPARATION``).
* ``group_denominators`` must be non-negative integers
  (``type(value) is int``; booleans and floats are rejected, ``R-DENOMINATOR``).
* ``rejection_applicability`` is validated for completeness against the frozen
  ``rejection_applicability_policy`` before it is accepted (``R-FIXTURE-CARD``).
* The reported ``receipts_ok`` metric is derived from **every** receipt-evidence
  outcome (predecessor retirement, revocation coverage, recomputed plan/artifact
  bindings and observation bindings), and that consistent result feeds the
  public-write and public-exit diagnostics.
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
CARD = "SQR-235"
FIXTURE_SCHEMA = "libra-sqr235-trust/1"
CARD_MODES: Tuple[str, ...] = ("install", "protocol-matrix", "window")
TESTS_DIR = Path(__file__).resolve().parent
DEFAULT_FIXTURE = TESTS_DIR / "fixtures" / "sqr235_trust.json"
POLICY_FIXTURE_PATH = TESTS_DIR / "fixtures" / "sqr235_trust.json"
POLICY_FIXTURE_SCHEMA = "libra-sqr235-trust/1"
CARD_FIXTURES: Dict[str, Tuple[str, Path]] = {
    "SQR-235": ("libra-sqr235-trust/1", TESTS_DIR / "fixtures" / "sqr235_trust.json"),
    "SQR-245": ("libra-sqr245-upgrade/1", TESTS_DIR / "fixtures" / "sqr245_upgrade.json"),
    "SQR-451": ("libra-sqr451-maintenance/1", TESTS_DIR / "fixtures" / "sqr451_maintenance.json"),
    "SQR-460": ("libra-sqr460-stdio-hosts/1", TESTS_DIR / "fixtures" / "sqr460_stdio_hosts.json"),
    "SQR-458": ("libra-sqr458-mcp-http/1", TESTS_DIR / "fixtures" / "sqr458_mcp_http.json"),
}
CARD_SECTION_KEYS: Dict[str, str] = {
    "SQR-235": "sqr235",
    "SQR-245": "sqr245",
    "SQR-451": "sqr451",
    "SQR-460": "sqr460",
    "SQR-458": "sqr458",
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
    "SQR-458": {
        "inventory": "inventory",
        "quiesce": "quiesce",
        "endpoint": "endpoint",
        "rotation": "rotation",
        "scope": "scope",
        "call": "call",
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
    ("SQR-458", "inventory"): ("bindings",),
    ("SQR-458", "quiesce"): ("records",),
    ("SQR-458", "endpoint"): ("records",),
    ("SQR-458", "rotation"): ("records",),
    ("SQR-458", "scope"): ("records",),
    ("SQR-458", "call"): ("records",),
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
    ("SQR-458", "inventory"): {"bindings": list},
    ("SQR-458", "quiesce"): {"records": list},
    ("SQR-458", "endpoint"): {"records": list},
    ("SQR-458", "rotation"): {"records": list},
    ("SQR-458", "scope"): {"records": list},
    ("SQR-458", "call"): {"records": list},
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
    ("SQR-458", "inventory"): {"bindings": dict},
    ("SQR-458", "quiesce"): {"records": dict},
    ("SQR-458", "endpoint"): {"records": dict},
    ("SQR-458", "rotation"): {"records": dict},
    ("SQR-458", "scope"): {"records": dict},
    ("SQR-458", "call"): {"records": dict},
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
    "sqr458",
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


_SIGNOFF_SUBJECT_FIELDS: Tuple[str, ...] = ("client", "task", "entry", "subject", "id")


def observation_signoffs(plan: Dict[str, Any]) -> Dict[Tuple[str, str, str], datetime]:
    """Latest parseable ``signoff_at`` for each ``(card, mode, subject)`` observation.

    A receipt certifies one observation.  The corresponding signoff is the
    stop-write (or other) signoff recorded on that same subject, not merely any
    timestamp inside the phase window.
    """
    found: Dict[Tuple[str, str, str], datetime] = {}
    if not isinstance(plan, dict):
        return found
    for card, section_key in CARD_SECTION_KEYS.items():
        section = plan.get(section_key)
        if not isinstance(section, dict):
            continue
        for mode, container_key in CARD_MODE_CONTAINERS.get(card, {}).items():
            container = section.get(container_key)
            if not isinstance(container, dict):
                continue
            for value in container.values():
                if not isinstance(value, list):
                    continue
                for record in value:
                    if not isinstance(record, dict) or "signoff_at" not in record:
                        continue
                    signoff = parse_iso(record.get("signoff_at"))
                    if signoff is None:
                        continue
                    subject: Optional[str] = None
                    for field in _SIGNOFF_SUBJECT_FIELDS:
                        candidate = record.get(field)
                        if isinstance(candidate, str) and candidate:
                            subject = candidate
                            break
                    if subject is None:
                        continue
                    key = (card, mode, subject)
                    previous = found.get(key)
                    if previous is None or signoff > previous:
                        found[key] = signoff
    return found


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


# Below CPython's recursion ceiling.  ``json.loads`` can return a value that a
# later recursive walk (secret scanning, canonical ``json.dumps``) cannot
# process.  Reject that shape iteratively, immediately after decoding and
# before any recursive consumer.
MAX_JSON_NESTING_DEPTH = 64


def _reject_excessive_json_nesting(value: Any, what: str, source: str) -> None:
    """Raise ``InputError`` when decoded JSON is nested deeper than the supported limit.

    Depth counts containers: the root container is depth 1, and each nested
    object or array adds one.  The walk is an explicit stack so the guard
    itself cannot raise ``RecursionError``.
    """
    stack: List[Tuple[Any, int]] = [(value, 1)]
    while stack:
        node, depth = stack.pop()
        if not isinstance(node, (dict, list)):
            continue
        if depth > MAX_JSON_NESTING_DEPTH:
            raise InputError(
                f"{what} is not valid JSON ({source}): nesting exceeds the supported limit",
                "INPUT-JSON",
            )
        next_depth = depth + 1
        children = node.values() if isinstance(node, dict) else node
        for child in children:
            if isinstance(child, (dict, list)):
                stack.append((child, next_depth))


def load_json_text(text: str, what: str, source: str) -> Any:
    try:
        decoded = json.loads(
            text,
            object_pairs_hook=_reject_duplicate_keys,
            parse_constant=_reject_constant,
        )
    except _JsonReject as exc:
        raise InputError(f"{what} is not valid JSON ({source}): {exc}", exc.code) from exc
    except RecursionError as exc:
        raise InputError(
            f"{what} is not valid JSON ({source}): nesting exceeds the supported limit",
            "INPUT-JSON",
        ) from exc
    except ValueError as exc:
        raise InputError(f"{what} is not valid JSON ({source}): {exc}", "INPUT-JSON") from exc
    _reject_excessive_json_nesting(decoded, what, source)
    return decoded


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


def reject_private_observation_fields(report: "Report", plan: Dict[str, Any], cards: Sequence[str]) -> None:
    """Reject private fields in every declared observation section.

    This runs before mode dispatch and before receipt acceptance.  A private
    field in a section the selected mode does not inspect (for example a
    ``token`` on a rotation record during ``--inventory`` or hub ``--receipts``)
    still fails closed.
    """
    findings: List[str] = []
    for card in cards:
        section_key = CARD_SECTION_KEYS.get(card)
        if section_key is None or section_key not in plan:
            continue
        scan_secrets(plan.get(section_key), f"plan.{section_key}", findings, "R-OBSERVATION-SECRET")
    report.extend(findings)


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


SQR458_MODES: Tuple[str, ...] = ("inventory", "quiesce", "endpoint", "rotation", "scope", "call")
SQR458_CLIENTS: Tuple[str, ...] = ("http-client-1", "http-client-2")
SQR458_PHASES: Tuple[str, ...] = ("round-1", "round-2")
SQR458_CREDENTIALS: Tuple[str, ...] = ("mcp-http-client-roster", "mcp-http-rotation-ledger")


def sqr458_receipt_contract() -> Dict[str, Any]:
    """Receipt contract embedded beside the fixture, not copied out of the fixture."""
    return {
        "modes": list(SQR458_MODES),
        "required_credentials": list(SQR458_CREDENTIALS),
        "subjects": {
            mode: [{"id": client, "phases": list(SQR458_PHASES)} for client in SQR458_CLIENTS]
            for mode in SQR458_MODES
        },
    }


EMBEDDED_CARD_RECEIPT_CONTRACTS: Dict[str, Dict[str, Any]] = {
    "SQR-458": sqr458_receipt_contract(),
}


def explicit_embedded_contract_problem(policy_fixture: Dict[str, Any], card: str) -> Optional[str]:
    """Why an explicit embedded-card policy entry is not exactly the embedded contract."""
    embedded = EMBEDDED_CARD_RECEIPT_CONTRACTS.get(card)
    declared = policy_fixture.get("card_receipt_contract") if isinstance(policy_fixture, dict) else None
    if not isinstance(embedded, dict) or not isinstance(declared, dict) or card not in declared:
        return None
    entry = declared[card]
    if not isinstance(entry, dict):
        return (
            f"[R-FIXTURE-SCHEMA] policy `card_receipt_contract[{card}]` must be an object "
            "equal to the embedded contract"
        )
    if entry != embedded:
        return (
            f"[R-FIXTURE-SCHEMA] policy `card_receipt_contract[{card}]` does not equal the embedded contract"
        )
    return None


def contract_for(policy_fixture: Dict[str, Any], card: str) -> Dict[str, Any]:
    """Receipt contract for ``card``.

    An absent embedded card uses the policy-fixture object when one is declared.
    SQR-458 is intentionally absent from ``sqr235_trust.json``; that absence
    selects the embedded contract.  An explicit SQR-458 entry must be an object
    equal to the embedded contract.  A malformed or divergent explicit entry
    fails closed instead of overriding the embedded contract or falling back to it.
    """
    embedded = EMBEDDED_CARD_RECEIPT_CONTRACTS.get(card)
    embedded_contract = embedded if isinstance(embedded, dict) else None
    declared = policy_fixture.get("card_receipt_contract") if isinstance(policy_fixture, dict) else None
    if embedded_contract is not None and isinstance(declared, dict) and card in declared:
        entry = declared[card]
        if isinstance(entry, dict) and entry == embedded_contract:
            return entry
        return {}
    if isinstance(declared, dict):
        entry = declared.get(card)
        if isinstance(entry, dict):
            return entry
    return embedded_contract if embedded_contract is not None else {}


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

    explicit_problem = explicit_embedded_contract_problem(policy_fixture, card)
    if explicit_problem is not None:
        problems.append(explicit_problem)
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
    explicit_problem = explicit_embedded_contract_problem(policy_fixture, card)
    if explicit_problem is not None:
        return [explicit_problem]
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
        signoffs = context.get("observation_signoffs")
        if parsed is not None and isinstance(signoffs, dict):
            _prefix, mode, subject, _key_phase = parsed
            signoff = signoffs.get((card, mode, subject))
            if signoff is not None and signed_at < signoff:
                report.add(
                    f"{ctx}: `signed_at` precedes the client's observation signoff",
                    "R-RECEIPT-FRESHNESS",
                )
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
    reject_private_observation_fields(report, plan, cards)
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
        "observation_signoffs": observation_signoffs(plan),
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
# Card-specific fixture validation and subject derivation (SQR-235)
# --------------------------------------------------------------------------- #

ROUND_KEYS: Tuple[str, ...] = (
    "round",
    "window",
    "claimed_effective_start",
    "window_opened",
    "opened_for_generation",
    "events",
    "promotion_evidence",
    "transitional_artifact",
    "compat_path",
    "recalibrated",
    "completed_before",
)
EVENT_KEYS: Tuple[str, ...] = ("kind", "at", "round", "duration_seconds")
EVENT_REQUIRED_KEYS: Tuple[str, ...] = ("kind", "at", "round")
ROUND_REQUIRED_KEYS: Tuple[str, ...] = tuple(item for item in ROUND_KEYS if item != "completed_before")
MATRIX_KEYS: Tuple[str, ...] = (
    "self_reported_version_used_for_acceptance",
    "visa",
    "actual_manifest",
    "execution_observations",
    "group_denominators",
    "old_label_separation",
)
MANIFEST_KEYS: Tuple[str, ...] = ("format", "bytes", "channels", "entries")
# Closed schemas for the old-label separation observation and its label records.
OLD_LABEL_SEPARATION_KEYS: Tuple[str, ...] = ("source_conversion_executed_before_sqr74", "labels")
OLD_LABEL_OBSERVATION_KEYS: Tuple[str, ...] = ("generation", "treated_as_stable")
MANIFEST_ENTRY_KEYS: Tuple[str, ...] = ("platform", "artifact_bytes")
OBSERVATION_KEYS: Tuple[str, ...] = (
    "platform",
    "channel",
    "client",
    "generation",
    "installer",
    "reachable",
    "ran_target_program",
    "artifact_bytes",
)
VISA_REQUIRED_KEYS: Tuple[str, ...] = (
    "generation",
    "formats",
    "channels",
    "platforms",
    "checks",
    "max_manifest_bytes",
    "max_artifact_bytes",
    "trust_deadline",
    "native_applicable",
    "entered_stable",
    "usable",
)
VISA_PERMITTED_KEYS: Tuple[str, ...] = VISA_REQUIRED_KEYS + (
    "ran_target_program",
    "source_proof",
    "alternative_entry",
    "explicit_direct_upgrade_approval",
    "upgrade_source",
)
INSTALL_CASE_KEYS: Tuple[str, ...] = (
    "id",
    "mode",
    "platform",
    "installer",
    "approved",
    "expected_outcome",
    "rejection_case",
    "expected_generations",
    "shell_integration_requested",
    "expected_shell_integration_written",
    "expected_exit_code",
    "config_store_touched_allowed",
    "windows_forwarding",
    "expected_changes",
    "expected_originals",
)
CHANGE_KEYS: Tuple[str, ...] = ("kind", "target", "before", "after")
ORIGINAL_KEYS: Tuple[str, ...] = ("path", "digest")
TRANSITIONAL_ARTIFACT_KEYS: Tuple[str, ...] = ("verified", "approval_id", "evidence_ref")
COMPAT_PATH_KEYS: Tuple[str, ...] = ("approved", "approval_id")
DIRECT_UPGRADE_APPROVAL_KEYS: Tuple[str, ...] = ("approved", "approval_id", "scope")
SOURCE_PROOF_KEYS: Tuple[str, ...] = ("verified", "observer_id", "evidence_ref")
ALTERNATIVE_ENTRY_KEYS: Tuple[str, ...] = ("kind", "approval_id", "trust_scope")
REJECTION_APPLICABILITY_KEYS: Tuple[str, ...] = ("generation", "component", "platform", "rejection_case")
REJECTION_APPLICABILITY_POLICY_KEYS: Tuple[str, ...] = (
    "applicable_generations",
    "excluded_generations",
    "applicable_reasons",
    "excluded_reasons",
    "platform_exclusions",
)
ORIGINAL_GENERATION_VERIFIER = "original-generation-verifier"
WATERMARK_TYPES = ("boolean", "integer", "semver")
WATERMARK_COMPARISONS = ("non-decreasing",)


def own_card_declared(report: Report, plan: Dict[str, Any]) -> bool:
    cards = plan.get("cards")
    if not isinstance(cards, list) or CARD not in cards:
        report.add(
            f"plan: card {CARD} is not declared in `cards`; this mode may not run against it",
            "R-PLAN-CARDS",
        )
        return False
    return True


def derive_mode_subjects(fixture: Dict[str, Any], mode: str) -> List[Tuple[str, Tuple[str, ...]]]:
    """Subject coverage derived independently from the frozen roster, never from `receipt_subjects`."""
    phases = fixture.get("phases") if isinstance(fixture.get("phases"), list) else []
    all_phases = tuple(str(phase) for phase in phases)
    if mode == "window":
        windows = fixture.get("windows") if isinstance(fixture.get("windows"), dict) else {}
        definitions = windows.get("definitions") if isinstance(windows.get("definitions"), list) else []
        return [
            (str(item.get("id")), tuple(str(entry) for entry in (item.get("rounds") or [])))
            for item in definitions
            if isinstance(item, dict)
        ]
    if mode == "protocol-matrix":
        generations = fixture.get("generations") if isinstance(fixture.get("generations"), list) else []
        return [
            (str(item.get("id")), all_phases)
            for item in generations
            if isinstance(item, dict)
        ]
    if mode == "install":
        cases = fixture.get("install_cases") if isinstance(fixture.get("install_cases"), list) else []
        return [(str(item.get("id")), all_phases) for item in cases if isinstance(item, dict)]
    return []


def validate_rejection_applicability(fixture: Dict[str, Any]) -> List[str]:
    """Freeze and validate the (generation, component, platform, rejection_case) applicability table.

    Completeness is validated against the frozen ``rejection_applicability_policy``
    *before* the table is accepted: the applicable original-generation verifier
    roster is derived from the native-applicable generation policy, every
    applicable rejection reason is required for every current installer, and every
    genuine generation / reason / platform exclusion must be represented explicitly
    in the frozen policy.
    """
    problems: List[str] = []
    applicability = fixture.get("rejection_applicability")
    if not isinstance(applicability, list) or not applicability:
        return ["[R-FIXTURE-CARD] fixture `rejection_applicability` must be a non-empty list"]

    generation_entries = [item for item in (fixture.get("generations") or []) if isinstance(item, dict)]
    generations = {
        str(item.get("id")) for item in generation_entries if isinstance(item.get("id"), str)
    }
    installer_entries = [item for item in (fixture.get("installers") or []) if isinstance(item, dict)]
    installers = {str(item.get("id")) for item in installer_entries if isinstance(item.get("id"), str)}
    installer_platforms: Dict[str, set] = {}
    for item in installer_entries:
        identifier = item.get("id")
        if not isinstance(identifier, str):
            continue
        scope = item.get("platforms")
        installer_platforms[identifier] = (
            {str(entry) for entry in scope} if isinstance(scope, list) else set()
        )
    rejection_cases = {
        str(item.get("case"))
        for item in (fixture.get("rejection_table") or [])
        if isinstance(item, dict) and isinstance(item.get("case"), str)
    }
    coverage = fixture.get("required_manifest_coverage")
    platforms = (
        {str(item) for item in coverage.get("platforms")}
        if isinstance(coverage, dict) and isinstance(coverage.get("platforms"), list)
        else set()
    )
    components = installers | {ORIGINAL_GENERATION_VERIFIER}

    # ---- the frozen completeness policy ----------------------------------- #
    policy = fixture.get("rejection_applicability_policy")
    if not isinstance(policy, dict):
        problems.append("[R-FIXTURE-CARD] fixture `rejection_applicability_policy` must be an object")
        return problems
    if sorted(policy) != sorted(REJECTION_APPLICABILITY_POLICY_KEYS):
        problems.append(
            "[R-FIXTURE-CARD] fixture `rejection_applicability_policy` must declare exactly "
            f"{list(REJECTION_APPLICABILITY_POLICY_KEYS)!r}"
        )
        return problems

    derived_applicable = {
        str(item.get("id"))
        for item in generation_entries
        if item.get("native_applicable") is True and item.get("entered_stable") is True
    }
    applicable_generations = policy.get("applicable_generations")
    if (
        not isinstance(applicable_generations, list)
        or not applicable_generations
        or not all(canonical_id(item) is not None for item in applicable_generations)
        or len(set(applicable_generations)) != len(applicable_generations)
    ):
        problems.append(
            "[R-FIXTURE-CARD] `rejection_applicability_policy.applicable_generations` must be a non-empty "
            "unique canonical list"
        )
        applicable_generations = []
    elif sorted(str(item) for item in applicable_generations) != sorted(derived_applicable):
        problems.append(
            "[R-FIXTURE-CARD] `rejection_applicability_policy.applicable_generations` does not equal the "
            f"native-applicable stable generation policy {sorted(derived_applicable)!r}"
        )
    applicable_generation_set = {str(item) for item in applicable_generations}

    excluded_generations = policy.get("excluded_generations")
    excluded_generation_map: Dict[str, str] = {}
    if not isinstance(excluded_generations, list):
        problems.append("[R-FIXTURE-CARD] `rejection_applicability_policy.excluded_generations` must be a list")
        excluded_generations = []
    for index, entry in enumerate(excluded_generations):
        ctx = f"fixture `rejection_applicability_policy.excluded_generations[{index}]`"
        if not isinstance(entry, dict) or sorted(entry) != ["generation", "reason"]:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: must declare exactly `generation` and `reason`")
            continue
        name = canonical_id(entry.get("generation"))
        reason = entry.get("reason")
        if name is None or not isinstance(reason, str) or not reason.strip():
            problems.append(f"[R-FIXTURE-CARD] {ctx}: needs a canonical generation and a non-empty reason")
            continue
        if name in excluded_generation_map:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: duplicated excluded generation {name!r}")
            continue
        excluded_generation_map[name] = reason
    if sorted(applicable_generation_set | set(excluded_generation_map)) != sorted(generations):
        problems.append(
            "[R-FIXTURE-CARD] `rejection_applicability_policy` must account for every frozen generation "
            "exactly once (applicable or explicitly excluded)"
        )
    overlap = sorted(applicable_generation_set & set(excluded_generation_map))
    if overlap:
        problems.append(f"[R-FIXTURE-CARD] generation(s) both applicable and excluded: {overlap!r}")

    applicable_reasons = policy.get("applicable_reasons")
    reason_map: Dict[str, set] = {}
    if not isinstance(applicable_reasons, dict) or sorted(applicable_reasons) != sorted(components):
        problems.append(
            "[R-FIXTURE-CARD] `rejection_applicability_policy.applicable_reasons` must cover exactly the "
            f"frozen components {sorted(components)!r}"
        )
        applicable_reasons = {}
    for component, values in applicable_reasons.items():
        if (
            not isinstance(values, list)
            or not values
            or not all(canonical_id(item) is not None for item in values)
            or len(set(values)) != len(values)
            or not {str(item) for item in values} <= rejection_cases
        ):
            problems.append(
                f"[R-FIXTURE-CARD] `rejection_applicability_policy.applicable_reasons[{component!r}]` must be "
                "a non-empty unique list of frozen rejection cases"
            )
            continue
        reason_map[str(component)] = {str(item) for item in values}

    excluded_reasons = policy.get("excluded_reasons")
    excluded_reason_pairs: set = set()
    if not isinstance(excluded_reasons, list):
        problems.append("[R-FIXTURE-CARD] `rejection_applicability_policy.excluded_reasons` must be a list")
        excluded_reasons = []
    for index, entry in enumerate(excluded_reasons):
        ctx = f"fixture `rejection_applicability_policy.excluded_reasons[{index}]`"
        if not isinstance(entry, dict) or sorted(entry) != ["component", "reason", "rejection_case"]:
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: must declare exactly `component`, `rejection_case` and `reason`"
            )
            continue
        component = canonical_id(entry.get("component"))
        rejection_case = canonical_id(entry.get("rejection_case"))
        reason = entry.get("reason")
        if (
            component is None
            or rejection_case is None
            or not isinstance(reason, str)
            or not reason.strip()
            or component not in components
            or rejection_case not in rejection_cases
        ):
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: needs a frozen component, a frozen rejection case and a reason"
            )
            continue
        pair = (component, rejection_case)
        if pair in excluded_reason_pairs:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: duplicated excluded reason {pair!r}")
            continue
        excluded_reason_pairs.add(pair)
    for component in sorted(components):
        applicable = reason_map.get(component, set())
        excluded = {case for name, case in excluded_reason_pairs if name == component}
        if applicable & excluded:
            problems.append(
                f"[R-FIXTURE-CARD] component {component!r} both applies and excludes "
                f"{sorted(applicable & excluded)!r}"
            )
        uncovered = sorted(rejection_cases - applicable - excluded)
        if uncovered:
            problems.append(
                f"[R-FIXTURE-CARD] component {component!r} neither applies nor explicitly excludes "
                f"{uncovered!r}"
            )

    platform_exclusions = policy.get("platform_exclusions")
    excluded_platform_pairs: set = set()
    if not isinstance(platform_exclusions, list):
        problems.append("[R-FIXTURE-CARD] `rejection_applicability_policy.platform_exclusions` must be a list")
        platform_exclusions = []
    for index, entry in enumerate(platform_exclusions):
        ctx = f"fixture `rejection_applicability_policy.platform_exclusions[{index}]`"
        if not isinstance(entry, dict) or sorted(entry) != ["component", "platform", "reason"]:
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: must declare exactly `component`, `platform` and `reason`"
            )
            continue
        component = canonical_id(entry.get("component"))
        platform = canonical_id(entry.get("platform"))
        reason = entry.get("reason")
        if (
            component is None
            or platform is None
            or not isinstance(reason, str)
            or not reason.strip()
            or component not in installers
            or platform not in platforms
        ):
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: needs a frozen installer, a frozen platform and a reason"
            )
            continue
        if platform in installer_platforms.get(component, set()):
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: {component!r} is an approved installer on {platform!r}; a genuine "
                "platform exclusion may only name a platform outside its frozen scope"
            )
            continue
        pair = (component, platform)
        if pair in excluded_platform_pairs:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: duplicated platform exclusion {pair!r}")
            continue
        excluded_platform_pairs.add(pair)
    expected_exclusions = {
        (installer_id, platform)
        for installer_id in sorted(installers)
        for platform in platforms
        if platform not in installer_platforms.get(installer_id, set())
    }
    if excluded_platform_pairs != expected_exclusions:
        problems.append(
            "[R-FIXTURE-CARD] `rejection_applicability_policy.platform_exclusions` must represent exactly the "
            f"genuine platform exclusions {sorted(expected_exclusions)!r}"
        )

    # ---- the applicability table itself ------------------------------------ #
    seen: List[Tuple[str, str, str, str]] = []
    installer_rows: List[str] = []
    verifier_rows: List[str] = []
    covered: Dict[Tuple[str, str], set] = {}
    for index, row in enumerate(applicability):
        ctx = f"fixture `rejection_applicability[{index}]`"
        if not isinstance(row, dict):
            problems.append(f"[R-FIXTURE-CARD] {ctx}: must be an object")
            continue
        if sorted(row) != sorted(REJECTION_APPLICABILITY_KEYS):
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: must declare exactly {list(REJECTION_APPLICABILITY_KEYS)!r}"
            )
            continue
        generation = canonical_id(row.get("generation"))
        component = canonical_id(row.get("component"))
        platform = canonical_id(row.get("platform"))
        rejection_case = canonical_id(row.get("rejection_case"))
        if generation is None or component is None or platform is None or rejection_case is None:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: every field must be a canonical identifier")
            continue
        if generation not in generations:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: `generation` is not a frozen generation")
        if component not in components:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: `component` is neither a frozen installer nor the verifier")
        if platform not in platforms:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: `platform` is outside the frozen manifest coverage")
        if rejection_case not in rejection_cases:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: `rejection_case` is not a frozen rejection case")
        identity = (generation, component, platform, rejection_case)
        if identity in seen:
            problems.append(f"[R-FIXTURE-CARD] {ctx}: duplicated applicability row {identity!r}")
        seen.append(identity)
        covered.setdefault((component, generation), set()).add(rejection_case)
        if component == ORIGINAL_GENERATION_VERIFIER:
            verifier_rows.append(rejection_case)
            if generation not in applicable_generation_set:
                problems.append(
                    f"[R-FIXTURE-CARD] {ctx}: {generation!r} is not an applicable original-generation verifier "
                    "generation"
                )
        else:
            installer_rows.append(rejection_case)
            if platform not in installer_platforms.get(component, set()):
                problems.append(
                    f"[R-FIXTURE-CARD] {ctx}: the row names a platform outside {component!r}'s frozen scope"
                )
            if (component, platform) in excluded_platform_pairs:
                problems.append(f"[R-FIXTURE-CARD] {ctx}: the row names an explicitly excluded platform")
        if component in reason_map and rejection_case not in reason_map[component]:
            problems.append(
                f"[R-FIXTURE-CARD] {ctx}: {rejection_case!r} is not an applicable reason for {component!r}"
            )

    missing_installer = sorted(rejection_cases - set(installer_rows))
    if missing_installer:
        problems.append(
            f"[R-FIXTURE-CARD] rejection cases without an installer applicability row: {missing_installer!r}"
        )
    missing_verifier = sorted(rejection_cases - set(verifier_rows))
    if missing_verifier:
        problems.append(
            "[R-FIXTURE-CARD] rejection cases without an original-generation verifier applicability row: "
            f"{missing_verifier!r}"
        )
    covered_components = {identity[1] for identity in seen}
    for installer_id in sorted(installers):
        if installer_id not in covered_components:
            problems.append(
                f"[R-FIXTURE-CARD] installer {installer_id!r} has no frozen rejection applicability row"
            )

    # ---- per-component / per-generation completeness ------------------------ #
    for component in sorted(components):
        applicable = reason_map.get(component, set())
        if component == ORIGINAL_GENERATION_VERIFIER:
            for generation in sorted(applicable_generation_set):
                rows = covered.get((component, generation), set())
                missing = sorted(applicable - rows)
                if missing:
                    problems.append(
                        f"[R-FIXTURE-CARD] original-generation verifier generation {generation!r} is missing "
                        f"applicable rejection reason row(s) {missing!r}"
                    )
        else:
            rows = set()
            for generation in sorted(generations):
                rows |= covered.get((component, generation), set())
            missing = sorted(applicable - rows)
            if missing:
                problems.append(
                    f"[R-FIXTURE-CARD] installer {component!r} is missing applicable rejection reason row(s) "
                    f"{missing!r}"
                )
    return problems


def validate_card_fixture(fixture: Dict[str, Any]) -> List[str]:
    problems: List[str] = []
    phases = fixture.get("phases") if isinstance(fixture.get("phases"), list) else []

    generations = fixture.get("generations")
    generation_ids: List[str] = []
    if not isinstance(generations, list) or not generations:
        problems.append("[R-FIXTURE-CARD] fixture `generations` must be a non-empty list")
        generations = []
    _generation_index, generation_problems = index_roster(
        generations, "fixture `generations`", "R-FIXTURE-CARD"
    )
    problems.extend(generation_problems)
    for generation in generations:
        if not isinstance(generation, dict):
            continue
        identifier = canonical_id(generation.get("id"))
        if identifier is None or ":" in identifier:
            problems.append("[R-FIXTURE-CARD] fixture generation id must be canonical without ':'")
            continue
        if identifier in generation_ids:
            problems.append(f"[R-FIXTURE-CARD] fixture generation id {identifier!r} is duplicated")
        generation_ids.append(identifier)
        if generation.get("native_applicable") is True:
            watermarks = generation.get("security_watermarks")
            if not isinstance(watermarks, dict) or not watermarks:
                problems.append(
                    f"[R-FIXTURE-CARD] native generation {identifier!r} must freeze a non-empty `security_watermarks` map"
                )
            else:
                for name, spec in sorted(watermarks.items()):
                    if not isinstance(spec, dict):
                        problems.append(f"[R-FIXTURE-CARD] watermark {name!r} must be an object")
                        continue
                    if spec.get("type") not in WATERMARK_TYPES:
                        problems.append(f"[R-FIXTURE-CARD] watermark {name!r} has an unsupported type")
                    if spec.get("comparison") not in WATERMARK_COMPARISONS:
                        problems.append(f"[R-FIXTURE-CARD] watermark {name!r} has an unsupported comparison")
        if generation.get("native_applicable") is True and parse_iso(generation.get("trust_deadline")) is None:
            problems.append(f"[R-FIXTURE-CARD] native generation {identifier!r} has no usable trust_deadline")

    coverage = fixture.get("required_manifest_coverage")
    if not isinstance(coverage, dict):
        problems.append("[R-FIXTURE-CARD] fixture `required_manifest_coverage` must be an object")
    else:
        for field in ("platforms", "channels"):
            values = coverage.get(field)
            if not isinstance(values, list) or not values or not all(canonical_id(item) for item in values):
                problems.append(f"[R-FIXTURE-CARD] `required_manifest_coverage.{field}` must be a non-empty canonical list")
            elif len(set(values)) != len(values):
                problems.append(f"[R-FIXTURE-CARD] `required_manifest_coverage.{field}` must not repeat a value")

    installers = fixture.get("installers")
    installer_kinds: Dict[str, List[str]] = {}
    installer_forwarding: Dict[str, Any] = {}
    if not isinstance(installers, list) or not installers:
        problems.append("[R-FIXTURE-CARD] fixture `installers` must be a non-empty list")
        installers = []
    _installer_index, installer_problems = index_roster(
        installers, "fixture `installers`", "R-FIXTURE-CARD"
    )
    problems.extend(installer_problems)
    for installer in installers:
        if not isinstance(installer, dict):
            continue
        identifier = canonical_id(installer.get("id"))
        if identifier is None:
            continue
        kinds = installer.get("protected_change_kinds")
        if not isinstance(kinds, list) or not kinds or not all(canonical_id(item) for item in kinds):
            problems.append(f"[R-FIXTURE-CARD] installer {identifier!r} must freeze `protected_change_kinds`")
            kinds = []
        installer_kinds[identifier] = [str(item) for item in kinds]
        forwarding = installer.get("forwarding")
        installer_forwarding[identifier] = forwarding
        if forwarding is not None:
            if not isinstance(forwarding, dict):
                problems.append(f"[R-FIXTURE-CARD] installer {identifier!r} `forwarding` must be an object or null")
                continue
            directories = forwarding.get("authorized_dirs")
            if (
                not isinstance(directories, list)
                or len(directories) < 1
                or not all(canonical_path(item) is not None for item in directories)
                or len(set(directories)) != len(directories)
            ):
                problems.append(
                    f"[R-FIXTURE-CARD] installer {identifier!r} must freeze unique canonical `forwarding.authorized_dirs`"
                )
            resolved = forwarding.get("expected_resolved_dir")
            if canonical_path(resolved) is None or resolved not in (directories or []):
                problems.append(
                    f"[R-FIXTURE-CARD] installer {identifier!r} `forwarding.expected_resolved_dir` must be an authorized dir"
                )
            files = forwarding.get("expected_files")
            if not isinstance(files, list) or not files or not all(canonical_id(item) for item in files):
                problems.append(f"[R-FIXTURE-CARD] installer {identifier!r} must freeze `forwarding.expected_files`")
            retries = forwarding.get("max_retries")
            if isinstance(retries, bool) or not isinstance(retries, int) or retries < 0:
                problems.append(f"[R-FIXTURE-CARD] installer {identifier!r} must freeze a non-negative `forwarding.max_retries`")

    rejection_table = fixture.get("rejection_table")
    rejection_cases: List[str] = []
    if not isinstance(rejection_table, list) or not rejection_table:
        problems.append("[R-FIXTURE-CARD] fixture `rejection_table` must be a non-empty list")
        rejection_table = []
    _rejection_index, rejection_problems = index_roster(
        rejection_table, "fixture `rejection_table`", "R-FIXTURE-CARD", id_field="case"
    )
    problems.extend(rejection_problems)
    for rule in rejection_table:
        if not isinstance(rule, dict):
            continue
        name = canonical_id(rule.get("case"))
        if name is None:
            problems.append("[R-FIXTURE-CARD] fixture rejection case must be canonical")
            continue
        if name in rejection_cases:
            problems.append(f"[R-FIXTURE-CARD] fixture rejection case {name!r} is duplicated")
        rejection_cases.append(name)
        if rule.get("expected_outcome") != "rejected" or rule.get("zero_write") is not True:
            problems.append(f"[R-FIXTURE-CARD] rejection case {name!r} must be rejected with zero writes")
        if not isinstance(rule.get("must_include"), list) or not rule["must_include"]:
            problems.append(f"[R-FIXTURE-CARD] rejection case {name!r} must freeze `must_include`")
        forbidden = rule.get("must_not_include")
        if not isinstance(forbidden, list) or not forbidden or not all(isinstance(item, str) and item.strip() for item in forbidden):
            problems.append(f"[R-FIXTURE-CARD] rejection case {name!r} must freeze `must_not_include`")

    applicability = fixture.get("install_applicability")
    if not isinstance(applicability, list) or not applicability:
        problems.append("[R-FIXTURE-CARD] fixture `install_applicability` must be a non-empty list")
        applicability = []
    required_pairs: List[Tuple[str, str]] = []
    applicability_index: Dict[Tuple[str, str], Dict[str, Any]] = {}
    for row in applicability:
        if not isinstance(row, dict):
            problems.append("[R-FIXTURE-CARD] fixture `install_applicability` entries must be objects")
            continue
        platform = canonical_id(row.get("platform"))
        installer_id = canonical_id(row.get("installer"))
        modes = row.get("modes")
        if platform is None or installer_id is None or not isinstance(modes, list) or not modes:
            problems.append("[R-FIXTURE-CARD] `install_applicability` rows must freeze platform, installer and modes")
            continue
        for mode in modes:
            if canonical_id(mode) is None:
                problems.append("[R-FIXTURE-CARD] `install_applicability` modes must be canonical")
                continue
            required_pairs.append((platform, str(mode)))
            applicability_index[(platform, str(mode))] = row

    cases = fixture.get("install_cases")
    if not isinstance(cases, list) or not cases:
        problems.append("[R-FIXTURE-CARD] fixture `install_cases` must be a non-empty list")
        cases = []
    case_ids: List[str] = []
    covered_pairs: List[Tuple[str, str]] = []
    referenced_rejections: List[str] = []
    _case_index, case_problems = index_roster(cases, "fixture `install_cases`", "R-FIXTURE-CARD")
    problems.extend(case_problems)
    for case in cases:
        if not isinstance(case, dict):
            continue
        identifier = canonical_id(case.get("id"))
        if identifier is None or ":" in identifier:
            problems.append("[R-FIXTURE-CARD] fixture install case id must be canonical without ':'")
            continue
        if identifier in case_ids:
            problems.append(f"[R-FIXTURE-CARD] fixture install case {identifier!r} is duplicated")
        case_ids.append(identifier)
        extra = sorted(set(case) - set(INSTALL_CASE_KEYS))
        missing = sorted(set(INSTALL_CASE_KEYS) - set(case))
        if extra or missing:
            problems.append(
                f"[R-FIXTURE-CARD] install case {identifier!r} must declare exactly {list(INSTALL_CASE_KEYS)!r}"
            )
            continue
        platform = canonical_id(case.get("platform"))
        mode = canonical_id(case.get("mode"))
        installer_id = canonical_id(case.get("installer"))
        approved = case.get("approved")
        if platform is None or mode is None or installer_id is None or not isinstance(approved, bool):
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} has malformed identity fields")
            continue
        expected_generations = case.get("expected_generations")
        if (
            not isinstance(expected_generations, list)
            or not expected_generations
            or not all(canonical_id(item) is not None for item in expected_generations)
            or len(set(expected_generations)) != len(expected_generations)
        ):
            problems.append(
                f"[R-FIXTURE-CARD] install case {identifier!r} must freeze a non-empty, unique "
                "`expected_generations` list"
            )
        elif any(item not in generation_ids for item in expected_generations):
            problems.append(
                f"[R-FIXTURE-CARD] install case {identifier!r} names a generation that is not frozen"
            )
        if type(case.get("expected_exit_code")) is not int:
            problems.append(
                f"[R-FIXTURE-CARD] install case {identifier!r} must freeze an integer `expected_exit_code` "
                "(booleans excluded)"
            )
        row = applicability_index.get((platform, mode))
        if row is None:
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} is outside the frozen applicability matrix")
        else:
            if row.get("installer") != installer_id:
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} uses an installer the matrix forbids")
            if bool(row.get("windows_forwarding")) != bool(case.get("windows_forwarding")):
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} contradicts the matrix forwarding flag")
        covered_pairs.append((platform, mode))
        rejection_case = case.get("rejection_case")
        if approved:
            if case.get("expected_exit_code") != 0:
                problems.append(f"[R-FIXTURE-CARD] approved install case {identifier!r} must freeze exit code 0")
            if rejection_case is not None:
                problems.append(f"[R-FIXTURE-CARD] approved install case {identifier!r} may not name a rejection case")
        else:
            if canonical_id(rejection_case) is None or rejection_case not in rejection_cases:
                problems.append(f"[R-FIXTURE-CARD] rejected install case {identifier!r} must name a frozen rejection case")
            else:
                referenced_rejections.append(str(rejection_case))
            if case.get("expected_shell_integration_written") is not False:
                problems.append(f"[R-FIXTURE-CARD] rejected install case {identifier!r} must freeze zero shell-integration writes")
        if case.get("config_store_touched_allowed") is not False:
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} must forbid config-store writes")
        changes = case.get("expected_changes")
        if not isinstance(changes, list):
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} must freeze `expected_changes`")
            changes = []
        if approved and not changes:
            problems.append(f"[R-FIXTURE-CARD] approved install case {identifier!r} must freeze at least one change")
        if (not approved) and changes:
            problems.append(f"[R-FIXTURE-CARD] rejected install case {identifier!r} must freeze an empty change set")
        allowed_kinds = installer_kinds.get(installer_id, [])
        seen_pairs: List[Tuple[str, str]] = []
        targets: List[str] = []
        for change in changes:
            if not isinstance(change, dict) or sorted(change) != sorted(CHANGE_KEYS):
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} has a malformed frozen change")
                continue
            kind = canonical_id(change.get("kind"))
            target = canonical_path(change.get("target"))
            if kind is None or target is None:
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} change needs a canonical kind and target")
                continue
            if kind not in allowed_kinds:
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} change kind {kind!r} is not installer-approved")
            if not digest_ok(change.get("before")) or not digest_ok(change.get("after")):
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} change digests must be sha256 references")
            if change.get("before") == change.get("after"):
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} change must actually modify its target")
            pair = (kind, target)
            if pair in seen_pairs:
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} repeats change {pair!r}")
            seen_pairs.append(pair)
            targets.append(target)
        originals = case.get("expected_originals")
        if not isinstance(originals, list) or not originals:
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} must freeze preserved originals")
            originals = []
        original_paths: List[str] = []
        for original in originals:
            if not isinstance(original, dict) or sorted(original) != sorted(ORIGINAL_KEYS):
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} has a malformed frozen original")
                continue
            path = canonical_path(original.get("path"))
            if path is None or not digest_ok(original.get("digest")):
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} original needs a canonical path and digest")
                continue
            if path in original_paths:
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} repeats preserved original {path!r}")
            original_paths.append(path)
            if path in targets:
                problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} preserves a path it also changes")
        if bool(case.get("windows_forwarding")) and installer_forwarding.get(installer_id) is None:
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} requires forwarding the installer does not freeze")
        if (not bool(case.get("windows_forwarding"))) and installer_forwarding.get(installer_id) is not None:
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} must not use a forwarding installer")

    missing_pairs = sorted(set(required_pairs) - set(covered_pairs))
    if missing_pairs:
        problems.append(f"[R-FIXTURE-CARD] the install applicability matrix is not covered: {missing_pairs!r}")
    missing_rejections = sorted(set(rejection_cases) - set(referenced_rejections))
    if missing_rejections:
        problems.append(f"[R-FIXTURE-CARD] rejection cases without an install attempt: {missing_rejections!r}")

    problems.extend(validate_rejection_applicability(fixture))

    windows = fixture.get("windows")
    if not isinstance(windows, dict):
        problems.append("[R-FIXTURE-CARD] fixture `windows` must be an object")
    else:
        definitions = windows.get("definitions")
        if not isinstance(definitions, list) or not definitions:
            problems.append("[R-FIXTURE-CARD] fixture `windows.definitions` must be a non-empty list")
        else:
            _window_index, window_problems = index_roster(
                definitions, "fixture `windows.definitions`", "R-FIXTURE-CARD"
            )
            problems.extend(window_problems)
            seen_windows: List[str] = []
            covered_phases: set = set()
            for definition in definitions:
                if not isinstance(definition, dict):
                    problems.append("[R-FIXTURE-CARD] fixture window definitions must be objects")
                    continue
                identifier = canonical_id(definition.get("id"))
                if identifier is None or identifier in seen_windows:
                    problems.append("[R-FIXTURE-CARD] fixture window definition ids must be canonical and unique")
                    continue
                seen_windows.append(identifier)
                rounds = definition.get("rounds")
                if not isinstance(rounds, list) or not rounds or not set(rounds) <= set(phases):
                    problems.append(
                        f"[R-FIXTURE-CARD] window {identifier!r} must cover a non-empty subset of the frozen phases"
                    )
                else:
                    covered_phases.update(str(item) for item in rounds)
                controls = definition.get("negative_controls")
                if not isinstance(controls, list) or not controls:
                    problems.append(f"[R-FIXTURE-CARD] window {identifier!r} must freeze negative controls")
        if sorted(covered_phases) != sorted(str(item) for item in phases):
            problems.append("[R-FIXTURE-CARD] the window definitions must cover every frozen phase")
        if windows.get("required_boundaries") != ["first", "restart", "continuous"]:
            problems.append("[R-FIXTURE-CARD] `windows.required_boundaries` must be exactly first/restart/continuous")

    for field in ("required_upgrade_mode_reads", "suspended_scripts", "forbidden_env_keys"):
        values = fixture.get(field)
        if not isinstance(values, list) or not values or not all(isinstance(item, str) and item.strip() for item in values):
            problems.append(f"[R-FIXTURE-CARD] fixture `{field}` must be a non-empty list of strings")

    for mode in CARD_MODES:
        declared = sorted(fixture_subject_entries(fixture, mode))
        derived = sorted(derive_mode_subjects(fixture, mode))
        if declared != derived:
            problems.append(
                f"[R-FIXTURE-SUBJECTS] fixture `receipt_subjects[{mode!r}]` does not equal the roster-derived coverage"
            )
    return problems


# --------------------------------------------------------------------------- #
# --window
# --------------------------------------------------------------------------- #


def evaluate_window(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]) -> None:
    as_of = parsed["as_of"]
    phase_started_at = parsed["phase_started_at"]
    phase = parsed["phase"]
    previous_phase = parsed["effective_previous"]

    definitions = {
        item.get("id"): item
        for item in (
            fixture.get("windows", {}).get("definitions")
            if isinstance(fixture.get("windows"), dict)
            else []
        )
        if isinstance(item, dict) and isinstance(item.get("id"), str)
    }
    generations = {
        item.get("id"): item
        for item in (fixture.get("generations") if isinstance(fixture.get("generations"), list) else [])
        if isinstance(item, dict) and isinstance(item.get("id"), str)
    }
    rules = fixture.get("windows") if isinstance(fixture.get("windows"), dict) else {}
    full_window = rules.get("full_window_seconds")
    lead = rules.get("minimum_lead_seconds")
    required_boundaries = rules.get("required_boundaries")
    if not isinstance(full_window, int) or isinstance(full_window, bool) or full_window <= 0:
        report.add("fixture: `windows.full_window_seconds` must be a positive integer", "R-FIXTURE-CARD")
        full_window = 0
    if not isinstance(lead, int) or isinstance(lead, bool) or lead < 0:
        report.add("fixture: `windows.minimum_lead_seconds` must be a non-negative integer", "R-FIXTURE-CARD")
        lead = 0
    if not isinstance(required_boundaries, list) or not all(isinstance(item, str) for item in required_boundaries):
        report.add("fixture: `windows.required_boundaries` must be a list of strings", "R-FIXTURE-CARD")
        required_boundaries = []

    section = report.mapping(plan.get("sqr235"), "plan.sqr235", "R-PLAN-SECTION")
    windows = report.mapping(section.get("windows"), "plan.sqr235.windows", "R-PLAN-SECTION")
    rounds = report.sequence(windows.get("rounds"), "plan.sqr235.windows.rounds", "R-WINDOW-ROUNDS")

    seen_rounds: List[str] = []
    for index, record in enumerate(rounds):
        ctx = f"plan.sqr235.windows.rounds[{index}]"
        report.closed(record, ctx, ROUND_REQUIRED_KEYS, ROUND_KEYS, "R-WINDOW-SCHEMA")
        if not isinstance(record, dict):
            continue
        round_id = report.canonical(record, "round", ctx, "R-WINDOW-ROUND")
        if round_id:
            seen_rounds.append(round_id)
            if round_id not in (fixture.get("phases") or []):
                report.add(f"{ctx}: round {round_id!r} is not a frozen phase", "R-WINDOW-ROUND")
        window_id = report.canonical(record, "window", ctx, "R-WINDOW-DEFINITION")
        definition = definitions.get(window_id)
        if definition is None:
            report.add(f"{ctx}: window is not a frozen window definition", "R-WINDOW-DEFINITION")
            definition = {}
        elif round_id and round_id not in (definition.get("rounds") or []):
            report.add(f"{ctx}: the window does not cover round {round_id!r}", "R-WINDOW-DEFINITION")
        forbidden = (
            set(definition.get("negative_controls") or [])
            if isinstance(definition.get("negative_controls"), list)
            else set()
        )

        events = report.sequence(record.get("events"), f"{ctx}.events", "R-WINDOW-EVENTS")
        boundaries: Dict[str, List[Dict[str, Any]]] = {name: [] for name in required_boundaries}
        forbidden_seen: List[str] = []
        first_observation: Optional[datetime] = None
        restart_at: Optional[datetime] = None
        for event_index, event in enumerate(events):
            event_ctx = f"{ctx}.events[{event_index}]"
            report.closed(event, event_ctx, EVENT_REQUIRED_KEYS, EVENT_KEYS, "R-WINDOW-EVENTS")
            if not isinstance(event, dict):
                continue
            kind = report.canonical(event, "kind", event_ctx, "R-WINDOW-EVENTS")
            at = report.timestamp(event, "at", event_ctx, "R-WINDOW-EVENTS")
            if report.canonical(event, "round", event_ctx, "R-WINDOW-EVENTS") != round_id:
                report.add(f"{event_ctx}: `round` must equal the enclosing round", "R-WINDOW-EVENTS")
            if kind in forbidden:
                forbidden_seen.append(kind)
            boundary = BOUNDARY_EVENT_KINDS.get(kind)
            if boundary is not None and boundary in boundaries:
                boundaries[boundary].append(event)
            if at is not None:
                if phase_started_at is not None and at < phase_started_at:
                    report.add(f"{event_ctx}: the event precedes the trusted phase start", "R-WINDOW-CHRONOLOGY")
                if as_of is not None and at > as_of:
                    report.add(f"{event_ctx}: the event is after the trusted evaluation instant", "R-WINDOW-CHRONOLOGY")
            if kind == "first-observation" and at is not None:
                if first_observation is None or at < first_observation:
                    first_observation = at
            if kind == "restart" and at is not None:
                restart_at = at if restart_at is None else min(restart_at, at)
        for boundary, matching in boundaries.items():
            if not matching:
                report.add(f"{ctx}: required window boundary {boundary!r} has no independent event record", "R-WINDOW-BOUNDARY")
        for boundary in ("first", "restart", "continuous"):
            if len(boundaries.get(boundary, [])) > 1:
                report.add(
                    f"{ctx}: boundary {boundary!r} has {len(boundaries[boundary])} event records; exactly one is required",
                    "R-WINDOW-BOUNDARY",
                )

        claimed = report.timestamp(record, "claimed_effective_start", ctx, "R-WINDOW-START")
        if first_observation is None:
            report.add(f"{ctx}: the effective start is not backed by an independent first-observation event", "R-WINDOW-START")
        else:
            if claimed is not None and claimed != first_observation:
                report.add(
                    f"{ctx}: claimed_effective_start does not equal the independent first-observation event",
                    "R-WINDOW-START",
                )
            if phase_started_at is not None and first_observation < phase_started_at:
                report.add(f"{ctx}: the effective start precedes the trusted phase start", "R-WINDOW-CHRONOLOGY")
            if restart_at is not None and restart_at < first_observation:
                report.add(f"{ctx}: the restart precedes the effective start", "R-WINDOW-CHRONOLOGY")

        promotion = report.string_list(record, "promotion_evidence", ctx, code="R-WINDOW-PROMOTION")
        for kind in promotion:
            if kind not in PROMOTION_EVIDENCE_KINDS:
                report.add(f"{ctx}: promotion evidence {kind!r} may not promote a window", "R-WINDOW-PROMOTION")
        if "first-observation" not in promotion:
            report.add(f"{ctx}: promotion evidence must contain 'first-observation'", "R-WINDOW-PROMOTION")

        opened = record.get("window_opened")
        if not isinstance(opened, bool):
            report.add(f"{ctx}: `window_opened` must be a boolean", "R-WINDOW-OPENED")
            opened = False
        if forbidden_seen and opened:
            report.add(
                f"{ctx}: window opened while forbidden evidence {sorted(set(forbidden_seen))!r} is present",
                "R-WINDOW-FORBIDDEN-EVIDENCE",
            )
        if forbidden_seen and any(kind in forbidden for kind in promotion):
            report.add(f"{ctx}: forbidden evidence is used as promotion evidence", "R-WINDOW-FORBIDDEN-EVIDENCE")

        continuous = boundaries.get("continuous", [])
        if continuous and full_window:
            event = continuous[0]
            duration = report.integer(event, "duration_seconds", f"{ctx}.continuous", minimum=1, code="R-WINDOW-CONTINUOUS")
            end = parse_iso(event.get("at"))
            if end is not None and duration > 0:
                start, problem = bounded_duration_start(end, duration, phase_started_at)
                if problem is not None:
                    report.add(
                        f"{ctx}: the continuous window duration of {duration}s {problem}",
                        "R-WINDOW-CONTINUOUS",
                    )
                else:
                    if first_observation is not None and start < first_observation:
                        report.add(f"{ctx}: the continuous window starts before the effective start", "R-WINDOW-CONTINUOUS")
                    if restart_at is not None and start < restart_at:
                        report.add(
                            f"{ctx}: the continuous window does not cover the required post-restart interval",
                            "R-WINDOW-CHRONOLOGY",
                        )
                    if duration < full_window:
                        report.add(
                            f"{ctx}: continuous window of {duration}s is shorter than the required {full_window}s",
                            "R-WINDOW-CONTINUOUS",
                        )
                    if as_of is not None and end > as_of:
                        report.add(f"{ctx}: the continuous window ends after the evaluation instant", "R-WINDOW-CONTINUOUS")

        recalibrated = record.get("recalibrated")
        if not isinstance(recalibrated, bool):
            report.add(f"{ctx}: `recalibrated` must be a boolean", "R-WINDOW-RECALIBRATION")
            recalibrated = False
        if recalibrated != (previous_phase is not None):
            report.add(
                f"{ctx}: `recalibrated` must be true exactly when the plan declares a previous phase",
                "R-WINDOW-RECALIBRATION",
            )
        completed_before = parse_iso(record.get("completed_before"))
        if recalibrated:
            if completed_before is None:
                report.add(f"{ctx}: a recalibrated window must record `completed_before`", "R-WINDOW-RECALIBRATION")
            else:
                # The window observation must reconcile with the plan-level
                # recalibration boundary and must lie inside the predecessor
                # phase's frozen replay interval.
                plan_recalibration = plan.get("recalibration")
                plan_boundary = (
                    plan_recalibration.get("completed_before")
                    if isinstance(plan_recalibration, dict)
                    else None
                )
                if record.get("completed_before") != plan_boundary:
                    report.add(
                        f"{ctx}: `completed_before` does not reconcile with the plan-level recalibration boundary",
                        "R-WINDOW-RECALIBRATION",
                    )
                schedule = parsed.get("replay_schedule")
                predecessor = (
                    schedule.get(previous_phase)
                    if isinstance(schedule, dict) and previous_phase is not None
                    else None
                )
                if predecessor is None:
                    report.add(
                        f"{ctx}: the predecessor phase has no frozen replay interval to reconcile against",
                        "R-WINDOW-RECALIBRATION",
                    )
                else:
                    pred_start, pred_as_of = predecessor
                    if not (pred_start < completed_before < pred_as_of):
                        report.add(
                            f"{ctx}: `completed_before` lies outside the predecessor phase's frozen replay interval",
                            "R-WINDOW-RECALIBRATION",
                        )
                if first_observation is not None and first_observation <= completed_before:
                    report.add(
                        f"{ctx}: the recalibrated effective start must be strictly after `completed_before`",
                        "R-WINDOW-RECALIBRATION",
                    )
        elif record.get("completed_before") is not None:
            report.add(f"{ctx}: `completed_before` is only allowed on a recalibrated window", "R-WINDOW-RECALIBRATION")

        if opened:
            generation_id = report.canonical(record, "opened_for_generation", ctx, "R-WINDOW-GENERATION")
            generation = generations.get(generation_id)
            if generation is None:
                report.add(f"{ctx}: opened_for_generation is not a frozen generation", "R-WINDOW-GENERATION")
            else:
                deadline = parse_iso(generation.get("trust_deadline"))
                if deadline is None:
                    report.add(f"{ctx}: the frozen generation has no usable trust_deadline", "R-WINDOW-DEADLINE")
                elif as_of is not None and (deadline - as_of).total_seconds() < lead:
                    report.add(
                        f"{ctx}: the trust deadline leaves less than the required {lead}s lead",
                        "R-WINDOW-DEADLINE",
                    )
                if generation.get("transitional_artifact_required") is True:
                    artifact = report.closed(
                        record.get("transitional_artifact"),
                        f"{ctx}.transitional_artifact",
                        TRANSITIONAL_ARTIFACT_KEYS,
                        TRANSITIONAL_ARTIFACT_KEYS,
                        "R-WINDOW-TRANSITIONAL",
                    )
                    report.flag(artifact, "verified", True, f"{ctx}.transitional_artifact", "R-WINDOW-TRANSITIONAL")
                    report.canonical(artifact, "approval_id", f"{ctx}.transitional_artifact", "R-WINDOW-TRANSITIONAL")
                    report.evidence(artifact, "evidence_ref", f"{ctx}.transitional_artifact", "R-WINDOW-TRANSITIONAL")
            compat = report.closed(
                record.get("compat_path"),
                f"{ctx}.compat_path",
                COMPAT_PATH_KEYS,
                COMPAT_PATH_KEYS,
                "R-WINDOW-COMPAT",
            )
            report.flag(compat, "approved", True, f"{ctx}.compat_path", "R-WINDOW-COMPAT")
            report.canonical(compat, "approval_id", f"{ctx}.compat_path", "R-WINDOW-COMPAT")

    if phase and seen_rounds.count(phase) != 1:
        report.add(
            f"plan.sqr235.windows.rounds: exactly one round record is required for the plan phase {phase!r}",
            "R-WINDOW-ROUNDS",
        )
    duplicates = sorted({item for item in seen_rounds if seen_rounds.count(item) > 1})
    if duplicates:
        report.add(f"plan.sqr235.windows.rounds: duplicated round records {duplicates!r}", "R-WINDOW-ROUNDS")
    report.metrics["rounds"] = len(rounds)
    report.metrics["phase"] = phase


# --------------------------------------------------------------------------- #
# --protocol-matrix
# --------------------------------------------------------------------------- #


def _manifest_reachable(generation: Dict[str, Any], manifest: Dict[str, Any]) -> List[str]:
    """Why a frozen generation cannot consume the actual manifest (empty == reachable)."""
    reasons: List[str] = []
    fmt = manifest.get("format")
    if not isinstance(fmt, str) or fmt not in (generation.get("formats") or []):
        reasons.append(f"format {fmt!r} is not supported by this generation")
    manifest_bytes = manifest.get("bytes")
    cap = generation.get("max_manifest_bytes")
    if isinstance(manifest_bytes, int) and isinstance(cap, int) and manifest_bytes > cap:
        reasons.append(f"manifest length {manifest_bytes} exceeds the cap {cap}")
    entries = manifest.get("entries") if isinstance(manifest.get("entries"), list) else []
    platforms = generation.get("platforms") or []
    channels = generation.get("channels") or []
    manifest_channels = manifest.get("channels") if isinstance(manifest.get("channels"), list) else []
    for entry in entries:
        if not isinstance(entry, dict):
            reasons.append("manifest entry is not an object")
            continue
        platform = entry.get("platform")
        if platform not in platforms:
            reasons.append(f"platform {platform!r} is not in the approved platform scope")
        artifact = entry.get("artifact_bytes")
        artifact_cap = generation.get("max_artifact_bytes")
        if isinstance(artifact, int) and isinstance(artifact_cap, int) and artifact > artifact_cap:
            reasons.append(f"artifact length {artifact} for {platform!r} exceeds the cap {artifact_cap}")
    for channel in manifest_channels:
        if channel not in channels:
            reasons.append(f"channel {channel!r} is not in the approved channel scope")
    return reasons


def required_execution_combinations(fixture: Dict[str, Any]) -> List[Tuple[str, str, str, Optional[str], Optional[str]]]:
    """Frozen (platform, channel, client, generation, installer) combinations that must be observed."""
    coverage = fixture.get("required_manifest_coverage") if isinstance(fixture.get("required_manifest_coverage"), dict) else {}
    platforms = [str(item) for item in (coverage.get("platforms") or [])]
    channels = [str(item) for item in (coverage.get("channels") or [])]
    generations = [item for item in (fixture.get("generations") or []) if isinstance(item, dict)]
    installers = [item for item in (fixture.get("installers") or []) if isinstance(item, dict)]
    combinations: List[Tuple[str, str, str, Optional[str], Optional[str]]] = []
    for platform in platforms:
        for channel in channels:
            for generation in generations:
                if generation.get("native_applicable") is not True:
                    continue
                if platform not in (generation.get("platforms") or []):
                    continue
                if channel not in (generation.get("channels") or []):
                    continue
                combinations.append((platform, channel, "native", str(generation.get("id")), None))
            for installer in installers:
                if platform not in (installer.get("platforms") or []):
                    continue
                combinations.append((platform, channel, "script", None, str(installer.get("id"))))
    return combinations


def evaluate_protocol_matrix(
    report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]
) -> None:
    as_of = parsed["as_of"]

    frozen = {
        item.get("id"): item
        for item in (fixture.get("generations") if isinstance(fixture.get("generations"), list) else [])
        if isinstance(item, dict) and isinstance(item.get("id"), str)
    }
    section = report.mapping(plan.get("sqr235"), "plan.sqr235", "R-PLAN-SECTION")
    matrix = report.closed(
        section.get("protocol_matrix"),
        "plan.sqr235.protocol_matrix",
        MATRIX_KEYS,
        MATRIX_KEYS,
        "R-MATRIX-SCHEMA",
    )
    report.flag(matrix, "self_reported_version_used_for_acceptance", False, "plan.sqr235.protocol_matrix", "R-MATRIX-SELF-REPORTED")

    coverage = fixture.get("required_manifest_coverage") if isinstance(fixture.get("required_manifest_coverage"), dict) else {}
    required_platforms = [str(item) for item in (coverage.get("platforms") or [])]
    required_channels = [str(item) for item in (coverage.get("channels") or [])]

    manifest = report.closed(
        matrix.get("actual_manifest"),
        "plan.sqr235.protocol_matrix.actual_manifest",
        MANIFEST_KEYS,
        MANIFEST_KEYS,
        "R-MANIFEST-SCHEMA",
    )
    report.string(manifest, "format", "plan.sqr235.protocol_matrix.actual_manifest", "R-MANIFEST-SCHEMA")
    report.integer(manifest, "bytes", "plan.sqr235.protocol_matrix.actual_manifest", minimum=1, code="R-MANIFEST-SCHEMA")
    manifest_channels = report.string_list(
        manifest, "channels", "plan.sqr235.protocol_matrix.actual_manifest", code="R-MANIFEST-CHANNELS"
    )
    entries = report.sequence(
        manifest.get("entries"), "plan.sqr235.protocol_matrix.actual_manifest.entries", "R-MANIFEST-SCHEMA"
    )
    if not entries:
        report.add("plan.sqr235.protocol_matrix.actual_manifest: `entries` must not be empty", "R-MANIFEST-SCHEMA")
    manifest_platforms: List[str] = []
    artifact_bytes_by_platform: Dict[str, int] = {}
    for index, entry in enumerate(entries):
        ctx = f"plan.sqr235.protocol_matrix.actual_manifest.entries[{index}]"
        report.closed(entry, ctx, MANIFEST_ENTRY_KEYS, MANIFEST_ENTRY_KEYS, "R-MANIFEST-SCHEMA")
        if not isinstance(entry, dict):
            continue
        platform = report.canonical(entry, "platform", ctx, "R-MANIFEST-SCHEMA")
        if platform:
            manifest_platforms.append(platform)
        artifact_bytes_by_platform[platform] = report.integer(
            entry, "artifact_bytes", ctx, minimum=1, code="R-MANIFEST-SCHEMA"
        )
    if len(set(manifest_platforms)) != len(manifest_platforms):
        report.add("plan.sqr235.protocol_matrix.actual_manifest: duplicated platform entries", "R-MANIFEST-COVERAGE")
    compare_multiset(
        report,
        sorted(required_platforms),
        sorted(manifest_platforms),
        "frozen manifest platform coverage",
        "R-MANIFEST-COVERAGE",
    )
    compare_multiset(
        report,
        sorted(required_channels),
        sorted(manifest_channels),
        "frozen manifest channel coverage",
        "R-MANIFEST-CHANNELS",
    )

    visa_records = report.sequence(matrix.get("visa"), "plan.sqr235.protocol_matrix.visa", "R-VISA-SCHEMA")
    visa_ids: List[str] = []
    for record in visa_records:
        if isinstance(record, dict) and isinstance(record.get("generation"), str):
            visa_ids.append(record["generation"])
    compare_multiset(report, sorted(frozen), sorted(visa_ids), "per-generation visa coverage", "R-VISA-COVERAGE")

    native_inapplicable = 0
    explicit_direct = 0
    for index, record in enumerate(visa_records):
        ctx = f"plan.sqr235.protocol_matrix.visa[{index}]"
        report.closed(record, ctx, VISA_REQUIRED_KEYS, VISA_PERMITTED_KEYS, "R-VISA-SCHEMA")
        if not isinstance(record, dict):
            continue
        generation_id = record.get("generation")
        generation = frozen.get(generation_id) if isinstance(generation_id, str) else None
        if generation is None:
            report.add(f"{ctx}: generation is not a frozen generation", "R-VISA-COVERAGE")
            continue
        label = f"visa[{generation_id}]"
        for field in ("formats", "channels", "platforms", "checks"):
            expected = sorted(generation.get(field) or [])
            observed = report.string_list(record, field, f"{ctx} ({label})", allow_empty=not expected, code="R-VISA-CAPABILITY")
            if sorted(observed) != expected:
                report.add(f"{ctx} ({label}): `{field}` does not equal the frozen capability set", "R-VISA-CAPABILITY")
        for field in ("max_manifest_bytes", "max_artifact_bytes"):
            if record.get(field) != generation.get(field):
                report.add(f"{ctx} ({label}): `{field}` does not equal the frozen cap", "R-VISA-CAPABILITY")
        deadline_text = generation.get("trust_deadline")
        if record.get("trust_deadline") != deadline_text:
            report.add(f"{ctx} ({label}): `trust_deadline` does not equal the frozen deadline", "R-VISA-DEADLINE")
        deadline = parse_iso(deadline_text)
        report.flag(record, "native_applicable", bool(generation.get("native_applicable")), f"{ctx} ({label})", "R-VISA-CAPABILITY")
        report.flag(record, "entered_stable", bool(generation.get("entered_stable")), f"{ctx} ({label})", "R-VISA-CAPABILITY")
        usable = record.get("usable")
        if not isinstance(usable, bool):
            report.add(f"{ctx} ({label}): `usable` must be a boolean", "R-VISA-USABLE")
            usable = False
        expired = deadline is not None and as_of is not None and deadline <= as_of
        if expired and usable:
            report.add(f"{ctx} ({label}): the trust deadline has passed; the generation may not stay usable", "R-VISA-USABLE")
        if not expired and not usable and generation.get("native_applicable") is True:
            report.add(f"{ctx} ({label}): a live native generation is marked unusable", "R-VISA-USABLE")

        reachable_reasons = _manifest_reachable(generation, manifest)
        reachable = not reachable_reasons
        entered_stable = generation.get("entered_stable") is True
        if generation.get("native_applicable") is True:
            if record.get("source_proof") is not None:
                report.add(f"{ctx} ({label}): a native-applicable generation may not carry source proof", "R-VISA-PROOF")
            if record.get("alternative_entry") is not None:
                report.add(f"{ctx} ({label}): a native-applicable generation may not carry an alternative entry", "R-VISA-PROOF")
            if entered_stable:
                if usable and reachable:
                    report.flag(record, "ran_target_program", True, f"{ctx} ({label})", "R-VISA-TARGET-RUN")
                elif usable and not reachable:
                    report.add(
                        f"{ctx} ({label}): a usable stable native generation cannot consume the actual manifest "
                        f"({'; '.join(reachable_reasons)})",
                        "R-VISA-TARGET-RUN",
                    )
            if generation.get("requires_explicit_direct_upgrade_approval") is True:
                approval = report.closed(
                    record.get("explicit_direct_upgrade_approval"),
                    f"{ctx} ({label}) explicit_direct_upgrade_approval",
                    DIRECT_UPGRADE_APPROVAL_KEYS,
                    DIRECT_UPGRADE_APPROVAL_KEYS,
                    "R-VISA-DIRECT-APPROVAL",
                )
                report.flag(approval, "approved", True, f"{ctx} ({label}) explicit_direct_upgrade_approval", "R-VISA-DIRECT-APPROVAL")
                report.canonical(
                    approval, "approval_id", f"{ctx} ({label}) explicit_direct_upgrade_approval", "R-VISA-DIRECT-APPROVAL"
                )
                scope = sorted(
                    report.string_list(
                        approval, "scope", f"{ctx} ({label}) explicit_direct_upgrade_approval", code="R-VISA-DIRECT-APPROVAL"
                    )
                )
                expected_scope = sorted(generation.get("direct_upgrade_scope") or [])
                if scope != expected_scope:
                    report.add(f"{ctx} ({label}): the direct-upgrade scope does not equal the frozen scope", "R-VISA-DIRECT-APPROVAL")
                if approval.get("approved") is True and usable and reachable and entered_stable:
                    explicit_direct += 1
            elif record.get("explicit_direct_upgrade_approval") is not None:
                report.add(
                    f"{ctx} ({label}): this generation does not require an explicit direct-upgrade approval",
                    "R-VISA-DIRECT-APPROVAL",
                )
        else:
            native_inapplicable += 1
            if record.get("explicit_direct_upgrade_approval") is not None:
                report.add(
                    f"{ctx} ({label}): a native-inapplicable generation may not carry a direct-upgrade approval",
                    "R-VISA-PROOF",
                )
            if generation.get("requires_source_proof") is True:
                proof = report.closed(
                    record.get("source_proof"),
                    f"{ctx} ({label}) source_proof",
                    SOURCE_PROOF_KEYS,
                    SOURCE_PROOF_KEYS,
                    "R-VISA-PROOF",
                )
                report.flag(proof, "verified", True, f"{ctx} ({label}) source_proof", "R-VISA-PROOF")
                report.canonical(proof, "observer_id", f"{ctx} ({label}) source_proof", "R-VISA-PROOF")
                report.evidence(proof, "evidence_ref", f"{ctx} ({label}) source_proof", "R-VISA-PROOF")
            if generation.get("requires_alternative_entry_proof") is True:
                alternative = report.closed(
                    record.get("alternative_entry"),
                    f"{ctx} ({label}) alternative_entry",
                    ALTERNATIVE_ENTRY_KEYS,
                    ALTERNATIVE_ENTRY_KEYS,
                    "R-VISA-ALTERNATIVE",
                )
                kind = report.string(alternative, "kind", f"{ctx} ({label}) alternative_entry", "R-VISA-ALTERNATIVE")
                if kind and kind != generation.get("alternative_entry_kind"):
                    report.add(f"{ctx} ({label}): the alternative entry kind is not the frozen kind", "R-VISA-ALTERNATIVE")
                report.canonical(alternative, "approval_id", f"{ctx} ({label}) alternative_entry", "R-VISA-ALTERNATIVE")
                report.string_list(alternative, "trust_scope", f"{ctx} ({label}) alternative_entry", code="R-VISA-ALTERNATIVE")
            if record.get("ran_target_program") is True:
                report.add(f"{ctx} ({label}): a native-inapplicable generation may not claim a native target run", "R-VISA-TARGET-RUN")

        source = record.get("upgrade_source")
        if source is not None:
            target = frozen.get(source) if isinstance(source, str) else None
            if target is None:
                report.add(f"{ctx} ({label}): upgrade_source is not a frozen generation", "R-VISA-UPGRADE-SOURCE")
            elif target.get("entered_stable") is not True:
                report.add(
                    f"{ctx} ({label}): upgrade_source never entered stable and may not be an upgrade source",
                    "R-VISA-UPGRADE-SOURCE",
                )

    observations = report.sequence(
        matrix.get("execution_observations"),
        "plan.sqr235.protocol_matrix.execution_observations",
        "R-EXECUTION-OBSERVATION",
    )
    required_combinations = required_execution_combinations(fixture)
    expected_keys: List[Tuple[str, str, str, Optional[str], Optional[str]]] = []
    observed_keys: List[Tuple[str, str, str, Optional[str], Optional[str]]] = []
    native_observed = 0
    script_observed = 0
    for index, observation in enumerate(observations):
        ctx = f"plan.sqr235.protocol_matrix.execution_observations[{index}]"
        report.closed(observation, ctx, OBSERVATION_KEYS, OBSERVATION_KEYS, "R-EXECUTION-OBSERVATION")
        if not isinstance(observation, dict):
            continue
        platform = report.canonical(observation, "platform", ctx, "R-EXECUTION-OBSERVATION")
        channel = report.canonical(observation, "channel", ctx, "R-EXECUTION-OBSERVATION")
        client = report.canonical(observation, "client", ctx, "R-EXECUTION-OBSERVATION")
        generation_id = observation.get("generation")
        installer_id = observation.get("installer")
        if generation_id is not None and canonical_id(generation_id) is None:
            report.add(f"{ctx}: `generation` must be null or a canonical id", "R-EXECUTION-OBSERVATION")
            generation_id = None
        if installer_id is not None and canonical_id(installer_id) is None:
            report.add(f"{ctx}: `installer` must be null or a canonical id", "R-EXECUTION-OBSERVATION")
            installer_id = None
        if client == "native":
            if generation_id is None or installer_id is not None:
                report.add(f"{ctx}: a native observation must bind a generation and no installer", "R-EXECUTION-OBSERVATION")
            native_observed += 1
        elif client == "script":
            if installer_id is None or generation_id is not None:
                report.add(f"{ctx}: a script observation must bind an installer and no generation", "R-EXECUTION-OBSERVATION")
            script_observed += 1
        else:
            report.add(f"{ctx}: `client` must be 'native' or 'script'", "R-EXECUTION-OBSERVATION")
        observed_keys.append((platform, channel, client, generation_id, installer_id))
        reachable = report.flag(observation, "reachable", True, ctx, "R-EXECUTION-UNREACHABLE")
        report.flag(observation, "ran_target_program", True, ctx, "R-EXECUTION-NOT-RUN")
        artifact_bytes = report.integer(observation, "artifact_bytes", ctx, minimum=1, code="R-EXECUTION-ARTIFACT")
        if platform and platform not in artifact_bytes_by_platform:
            report.add(f"{ctx}: no manifest entry exists for the observed platform", "R-EXECUTION-ARTIFACT")
        elif artifact_bytes != artifact_bytes_by_platform.get(platform):
            report.add(f"{ctx}: `artifact_bytes` does not equal the manifest entry for this platform", "R-EXECUTION-ARTIFACT")
        if client == "native" and isinstance(generation_id, str):
            generation = frozen.get(generation_id)
            if generation is None:
                report.add(f"{ctx}: the observed generation is not frozen", "R-EXECUTION-OBSERVATION")
            else:
                reasons = _manifest_reachable(generation, manifest)
                if reasons:
                    report.add(
                        f"{ctx}: the observed generation cannot consume the actual manifest ({'; '.join(reasons)})",
                        "R-EXECUTION-UNREACHABLE",
                    )
                if platform and platform not in (generation.get("platforms") or []):
                    report.add(f"{ctx}: the observed platform is outside the generation scope", "R-EXECUTION-OBSERVATION")
                if channel and channel not in (generation.get("channels") or []):
                    report.add(f"{ctx}: the observed channel is outside the generation scope", "R-EXECUTION-OBSERVATION")
        if client == "script" and isinstance(installer_id, str):
            installer = next(
                (item for item in (fixture.get("installers") or []) if isinstance(item, dict) and item.get("id") == installer_id),
                None,
            )
            if installer is None:
                report.add(f"{ctx}: the observed installer is not frozen", "R-EXECUTION-OBSERVATION")
            elif platform and platform not in (installer.get("platforms") or []):
                report.add(f"{ctx}: the observed platform is outside the installer scope", "R-EXECUTION-OBSERVATION")
        if not reachable:
            report.add(f"{ctx}: an unreachable combination may not be counted as qualified", "R-EXECUTION-UNREACHABLE")
    compare_multiset(
        report,
        sorted(required_combinations, key=repr),
        sorted(observed_keys, key=repr),
        "per-combination execution observation coverage",
        "R-EXECUTION-COVERAGE",
    )

    declared = report.mapping(
        matrix.get("group_denominators"), "plan.sqr235.protocol_matrix.group_denominators", "R-DENOMINATOR"
    )
    recomputed = {
        "native-applicable": native_observed,
        "native-inapplicable": native_inapplicable,
        "script-installer": script_observed,
        "explicit-direct-upgrade": explicit_direct,
    }
    groups = fixture.get("protocol_groups") if isinstance(fixture.get("protocol_groups"), list) else []
    if sorted(str(item) for item in groups) != sorted(recomputed):
        report.add("fixture: `protocol_groups` must be exactly the recomputed group set", "R-FIXTURE-CARD")
    for group, value in recomputed.items():
        declared_value = declared.get(group)
        if type(declared_value) is not int or declared_value < 0:
            report.add(
                f"plan.sqr235.protocol_matrix.group_denominators: {group!r} must be a non-negative integer "
                f"(booleans and floating-point values are rejected), got {type(declared_value).__name__}",
                "R-DENOMINATOR",
            )
        elif declared_value != value:
            report.add(
                f"plan.sqr235.protocol_matrix.group_denominators: {group!r} does not equal the recomputed denominator {value}",
                "R-DENOMINATOR",
            )
    extra = sorted(set(declared) - set(recomputed))
    if extra:
        report.add(f"plan.sqr235.protocol_matrix.group_denominators: unknown groups {extra!r}", "R-DENOMINATOR")
    report.metrics["group_denominators"] = recomputed

    separation = report.closed(
        matrix.get("old_label_separation"),
        "plan.sqr235.protocol_matrix.old_label_separation",
        OLD_LABEL_SEPARATION_KEYS,
        OLD_LABEL_SEPARATION_KEYS,
        "R-LABEL-SEPARATION",
    )
    report.flag(
        separation,
        "source_conversion_executed_before_sqr74",
        True,
        "plan.sqr235.protocol_matrix.old_label_separation",
        "R-LABEL-SEPARATION",
    )
    labels = report.sequence(
        separation.get("labels"), "plan.sqr235.protocol_matrix.old_label_separation.labels", "R-LABEL-SEPARATION"
    )
    expected_labels: List[Tuple[str, bool]] = []
    for generation in frozen.values():
        target = generation.get("separate_from")
        if generation.get("entered_stable") is not True and isinstance(target, str) and target in frozen:
            expected_labels.append((str(generation.get("id")), False))
            expected_labels.append((target, True))
    observed_labels: List[Tuple[str, bool]] = []
    for index, label in enumerate(labels):
        ctx = f"plan.sqr235.protocol_matrix.old_label_separation.labels[{index}]"
        report.closed(
            label, ctx, OLD_LABEL_OBSERVATION_KEYS, OLD_LABEL_OBSERVATION_KEYS, "R-LABEL-SEPARATION"
        )
        if not isinstance(label, dict):
            continue
        generation_id = report.canonical(label, "generation", ctx, "R-LABEL-SEPARATION")
        treated = label.get("treated_as_stable")
        if not isinstance(treated, bool):
            report.add(f"{ctx}: `treated_as_stable` must be a boolean", "R-LABEL-SEPARATION")
            continue
        observed_labels.append((generation_id, treated))
        frozen_generation = frozen.get(generation_id)
        if frozen_generation is None:
            report.add(f"{ctx}: generation is not a frozen generation", "R-LABEL-SEPARATION")
        elif treated is not (frozen_generation.get("entered_stable") is True):
            report.add(f"{ctx}: treated_as_stable contradicts the frozen entered_stable", "R-LABEL-SEPARATION")
    compare_multiset(report, expected_labels, observed_labels, "old label separation", "R-LABEL-SEPARATION")


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #

BOUNDARY_EVENT_KINDS = {
    "first-observation": "first",
    "restart": "restart",
    "continuous-full-window": "continuous",
}
PROMOTION_EVIDENCE_KINDS = frozenset({"first-observation"})


def bounded_duration_start(
    end: datetime,
    duration: int,
    earliest: Optional[datetime],
) -> Tuple[Optional[datetime], Optional[str]]:
    """Start instant for a continuous window, or why the duration is out of bounds.

    The duration is bounded against the available observation interval *before* any
    ``timedelta`` arithmetic, so an oversized value can never raise ``OverflowError``
    and escape the controlled rejection path.
    """
    floor = datetime.min.replace(tzinfo=end.tzinfo)
    try:
        available = (end - floor).total_seconds()
    except (OverflowError, ValueError):
        available = 0.0
    if earliest is not None:
        try:
            available = min(available, (end - earliest).total_seconds())
        except (OverflowError, ValueError):
            available = 0.0
    if duration > available:
        return None, "exceeds the available observation interval"
    try:
        return end - timedelta(seconds=duration), None
    except (OverflowError, ValueError):
        return None, "exceeds the representable observation interval"


def evaluate_mode(
    mode: str,
    plan: Dict[str, Any],
    card_fixtures: Dict[str, Dict[str, Any]],
    policy_fixture: Dict[str, Any],
    live: bool,
) -> Report:
    report = Report(CARD, mode)
    if mode != "receipts" and not own_card_declared(report, plan):
        return report
    receipts_ok, credentials_ok, parsed = complete_plan_gate(report, plan, card_fixtures, policy_fixture, live)
    fixture = card_fixtures.get(CARD)
    if fixture is None:
        if mode != "receipts" or CARD in parsed["cards"]:
            report.add("the frozen SQR-235 fixture could not be loaded (fail closed)", "R-FIXTURE-MISSING")
        return report
    add_problems(report, validate_card_fixture(fixture), "R-FIXTURE-CARD")
    add_problems(report, validate_receipt_fixture_mode_sets(fixture, CARD, policy_fixture), "R-FIXTURE-MODES")
    if mode == "window":
        evaluate_window(report, fixture, plan, parsed)
    elif mode == "protocol-matrix":
        evaluate_protocol_matrix(report, fixture, plan, parsed)
    elif mode != "receipts":
        raise ValueError(f"unknown mode {mode!r}")
    report.metrics["phase"] = parsed["phase"]
    report.metrics["credentials_ok"] = credentials_ok
    report.metrics["receipts_ok"] = receipts_ok
    report.metrics["acceptance"] = "live-acceptance" if live else "offline-replay"
    return report


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="check_sqr235_trust.py",
        description="Verify per-generation upgrade trust deadlines, transition paths and receipts (SQR-235).",
    )
    parser.add_argument("--window", action="store_true", help="observation-window effective start and deadline sufficiency")
    parser.add_argument("--protocol-matrix", dest="protocol_matrix", action="store_true", help="per-generation visa and protocol capability matrix")
    parser.add_argument("--receipts", action="store_true", help="cross-card independent receipt gate")
    parser.add_argument("--offline-replay", dest="offline_replay", action="store_true", help="synthetic offline replay (never a release acceptance verdict)")
    parser.add_argument("--live-acceptance", dest="live_acceptance", action="store_true", help="live release acceptance; fails closed without authenticated provenance")
    parser.add_argument("--plan", help="trust plan JSON (libra-sqr-trust-plan/1); '-' reads stdin")
    parser.add_argument("--fixture", default=str(DEFAULT_FIXTURE), help="frozen policy fixture (default: tests/fixtures/sqr235_trust.json)")
    parser.add_argument("--json", action="store_true", help="emit a machine-readable report")
    return parser


def selected_modes(args: argparse.Namespace) -> List[str]:
    modes = []
    if args.window:
        modes.append("window")
    if args.protocol_matrix:
        modes.append("protocol-matrix")
    if args.receipts:
        modes.append("receipts")
    return modes


def run(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    modes = selected_modes(args)
    if not modes:
        print("usage error: choose at least one of --window, --protocol-matrix, --receipts", file=sys.stderr)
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
