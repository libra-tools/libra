#!/usr/bin/env python3
"""Unix MCP HTTP original-client handover verification (SQR-458).

This verifier is **read-only and offline**.  It never starts a client, never
opens a socket, never reads a token and never restarts a service.  It compares
the observed records in an independently produced trust plan against the frozen
synthetic roster in ``tests/fixtures/sqr458_mcp_http.json``.

The roster is the applicable MCP HTTP slice of the SQR-245 original-install
assignments.  Windows HTTP is out of scope and is rejected.  Nothing in this
fixture or in a passing offline replay is a host receipt, a signed package or a
live approval.

Acceptance mode
---------------
Exactly one of ``--offline-replay`` or ``--live-acceptance`` is required.
``--live-acceptance`` is **unconditionally refused** (``R-LIVE-VERIFIER-NOT-WIRED``):
no independent live provenance verifier is wired into this offline tool.

Modes
-----
``--inventory``
    The multiset of MCP HTTP services confirmed with their original clients
    before the swap equals the applicable original-install roster.

``--quiesce``
    At stop-write signoff the number of still-running or auto-restartable old
    services, and the number of unsettled call chains, is zero.

``--endpoint``
    Per ready-address group, the enabled backend upstream is the HTTP loopback
    address the server announces (``http://127.0.0.1:<port>``).  A same-host
    HTTPS proxy is a separate frontend: TLS terminates there, and the frontend
    must be an HTTPS loopback address.  Direct dynamic loopback and same-host
    HTTPS proxy fixed-port are both required.  An HTTPS backend upstream, a
    non-HTTPS proxy frontend, and any non-loopback address are rejected.

``--rotation``
    On the frozen isolation-protocol regression, the new service accepts a
    previous-generation token zero times.

``--scope``
    After reopen, each original client's actor, ``allow_write`` flag and
    effective read/write tool set equal the frozen server authorization.

``--call``
    The same client's pre-swap and post-swap calls are the one frozen business
    call: ``libra_status`` with empty ``{}`` arguments, the synthetic repository,
    and the independently frozen result digest.  Another registered tool (for
    example ``libra_checkpoint_show``, which requires ``checkpoint_id``) cannot
    pass with ``{}``.

Every mode also runs the complete-plan gate (closed schemas, recomputed
digests, receipt multiset, credential gate, public-write gate).  A missing or
unqualified handover credential or receipt forces the new public-write count
to zero.

Exit codes: 0 pass, 2 usage, 3 fail-closed rejection, 4 unreadable or invalid
input.  Exit 4 prints ``INPUT ERROR [<CODE>]``.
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
SQR458_MODES: Tuple[str, ...] = ("inventory", "quiesce", "endpoint", "rotation", "scope", "call")
SQR458_CLIENTS: Tuple[str, ...] = ("http-client-1", "http-client-2")
SQR458_PHASES: Tuple[str, ...] = ("round-1", "round-2")
SQR458_CREDENTIALS: Tuple[str, ...] = ("mcp-http-client-roster", "mcp-http-rotation-ledger")
CARD = "SQR-458"
FIXTURE_SCHEMA = "libra-sqr458-mcp-http/1"
CARD_MODES: Tuple[str, ...] = SQR458_MODES
TESTS_DIR = Path(__file__).resolve().parent
DEFAULT_FIXTURE = TESTS_DIR / "fixtures" / "sqr458_mcp_http.json"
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
# Card-specific fixture validation and subject derivation (SQR-458)
# --------------------------------------------------------------------------- #

SERVICE_NAME = "mcp-http"
# Production tools from `registered_tools_for_mode` in
# crates/libra-ai/src/mcp_server/tools/mod.rs.  Debug-only `LIBRA_TEST` tools
# are not part of this handover contract.
READ_ONLY_TOOLS: Tuple[str, ...] = (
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
WRITE_TOOLS: Tuple[str, ...] = (
    "libra_checkpoint_create",
    "libra_commit",
    "libra_workspace_claim",
    "libra_workspace_release",
    "libra_workspace_renew",
)
# This card freezes one business call.  ``libra_status`` accepts only ``{}``
# (``status_tool`` in ``crates/libra-ai/src/mcp_server/tools/repo.rs``).  Other
# registered tools, including ``libra_checkpoint_show`` (``checkpoint_id`` is
# required), must not be certified by an empty object.
FROZEN_BUSINESS_TOOL = "libra_status"
ACTOR_AUTH_KEYS: Tuple[str, ...] = ("actor", "allow_write", "read_tools", "write_tools")
# ``validate_actor`` in ``crates/libra-ai/src/mcp_server/session.rs``: 1..=64
# ASCII characters in ``[A-Za-z0-9._-]``.  A leading ``_``, ``.`` or ``-`` is
# valid.  This is intentionally wider than ``CANONICAL_ID_RE`` on the left.
ACTOR_RE = re.compile(r"[A-Za-z0-9._-]{1,64}")
TIMING_BUDGET_KEYS: Tuple[str, ...] = (
    "stop_seconds",
    "drain_seconds",
    "reopen_seconds",
    "proxy_reload_seconds",
    "client_response_seconds",
    "max_retries",
)
CLIENT_KEYS: Tuple[str, ...] = (
    "id",
    "install",
    "platform",
    "transport",
    "port_mode",
    "service_manager",
    "proxy",
    "applies",
)
INAPPLICABLE_KEYS: Tuple[str, ...] = ("install", "reason")
ENDPOINT_GROUP_KEYS: Tuple[str, ...] = (
    "id",
    "client",
    "via",
    "proxy_id",
    "port_mode",
    "fixed_port",
    "approved_frontends",
    "approved_upstreams",
    "previous_upstreams",
)
BUSINESS_RECORD_KEYS: Tuple[str, ...] = ("tool", "input", "repo", "result_digest")
INVENTORY_KEYS: Tuple[str, ...] = (
    "client",
    "install",
    "service",
    "platform",
    "transport",
    "port_mode",
    "service_manager",
    "confirmed_before_swap",
)
QUIESCE_KEYS: Tuple[str, ...] = (
    "client",
    "running_old_services",
    "auto_restartable_old_services",
    "unsettled_call_chains",
    "signoff_at",
    "service_manager",
    "stop_seconds",
    "drain_seconds",
    "retries",
)
ENDPOINT_KEYS: Tuple[str, ...] = (
    "client",
    "group",
    "via",
    "proxy_id",
    "upstreams",
    "frontends",
    "announced_after_rotation",
    "exclusive_protection",
    "original_file_state_verified",
    "loopback",
    "reopen_seconds",
    "proxy_reload_seconds",
    "retries",
)
ROTATION_KEYS: Tuple[str, ...] = (
    "client",
    "control",
    "previous_generation_acceptances",
    "token_rotated_before_announce",
    "evidence_ref",
)
SCOPE_KEYS: Tuple[str, ...] = ("client", "actor", "allow_write", "read_tools", "write_tools")
CALL_KEYS: Tuple[str, ...] = (
    "client",
    "phase",
    "tool",
    "input",
    "repo_kind",
    "repo",
    "result_digest",
    "response_seconds",
    "retries",
)
LOOPBACK_URL_RE = re.compile(r"(http|https)://127\.0\.0\.1:([1-9][0-9]{0,4})")
SQR245_FIXTURE = TESTS_DIR / "fixtures" / "sqr245_upgrade.json"
SQR245_SCHEMA = "libra-sqr245-upgrade/1"


def parse_loopback(value: Any) -> Optional[Tuple[str, str, int]]:
    """A synthetic loopback URL only: ``http(s)://127.0.0.1:<port>``, nothing else."""
    if not isinstance(value, str) or not value or value != value.strip():
        return None
    if CONTROL_CHARACTER_RE.search(value):
        return None
    match = LOOPBACK_URL_RE.fullmatch(value)
    if not match:
        return None
    port = int(match.group(2))
    if port < 1 or port > 65535:
        return None
    return value, match.group(1), port


def _loopback_urls(values: Any, scheme: str) -> List[str]:
    """Validated loopback URLs of ``scheme`` only.  Non-strings never enter a set."""
    if not isinstance(values, list):
        return []
    urls: List[str] = []
    for value in values:
        parsed = parse_loopback(value)
        if parsed is not None and parsed[1] == scheme:
            urls.append(parsed[0])
    return urls


def _tool_is_effective(name: Any, allow_write: bool) -> bool:
    """True when ``name`` is a production tool exposed for this write mode."""
    if not isinstance(name, str):
        return False
    if name in READ_ONLY_TOOLS:
        return True
    return allow_write and name in WRITE_TOOLS


def own_card_declared(report: Report, plan: Dict[str, Any]) -> bool:
    cards = plan.get("cards")
    if not isinstance(cards, list) or CARD not in cards:
        report.add(
            f"plan: card {CARD} is not declared in `cards`; this mode may not run against it",
            "R-PLAN-CARDS",
        )
        return False
    return True


def client_map(fixture: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    index, _problems = index_roster(
        fixture.get("clients") if isinstance(fixture.get("clients"), list) else [],
        "fixture `clients`",
        "R-FIXTURE-CARD",
    )
    return index


def clients_for(fixture: Dict[str, Any], mode: str) -> List[str]:
    return sorted(
        client_id
        for client_id, client in client_map(fixture).items()
        if isinstance(client.get("applies"), list) and mode in client["applies"]
    )


def derive_mode_subjects(fixture: Dict[str, Any], mode: str) -> List[Tuple[str, Tuple[str, ...]]]:
    phases = fixture.get("phases") if isinstance(fixture.get("phases"), list) else []
    all_phases = tuple(str(phase) for phase in phases)
    return [(client_id, all_phases) for client_id in clients_for(fixture, mode)]


def _positive_int(value: Any) -> bool:
    return not isinstance(value, bool) and isinstance(value, int) and value > 0


def sqr245_roster() -> Tuple[List[Tuple[str, str]], List[str], Dict[str, str], List[str]]:
    """Applicable ``(install, client)`` pairs and empty installs from the SQR-245 roster.

    The platform map is ``install id -> platform`` taken from that roster's source
    record.  Problems are returned instead of raising, so a missing dependency
    fails closed inside the report.
    """
    problems: List[str] = []
    try:
        data = load_fixture(SQR245_FIXTURE, SQR245_SCHEMA, "SQR-245 fixture")
    except InputError:
        problems.append(
            "[R-CROSS-CARD-ROSTER] the frozen SQR-245 original-install roster could not be loaded"
        )
        return [], [], {}, problems
    cases = data.get("external_cases")
    sources = data.get("source_roster")
    if not isinstance(cases, list) or not cases or not isinstance(sources, list):
        problems.append("[R-CROSS-CARD-ROSTER] the SQR-245 roster is missing external cases or sources")
        return [], [], {}, problems
    source_platform: Dict[str, str] = {}
    for item in sources:
        if isinstance(item, dict) and isinstance(item.get("id"), str) and isinstance(item.get("platform"), str):
            source_platform[item["id"]] = item["platform"]
    applicable: List[Tuple[str, str]] = []
    inapplicable: List[str] = []
    platforms: Dict[str, str] = {}
    for case in cases:
        if not isinstance(case, dict):
            problems.append("[R-CROSS-CARD-ROSTER] an SQR-245 external case is not an object")
            continue
        install = case.get("id")
        source = case.get("source")
        handoffs = case.get("handoffs")
        clients = handoffs.get("mcp_http_clients") if isinstance(handoffs, dict) else None
        if not isinstance(install, str) or not isinstance(clients, list):
            problems.append("[R-CROSS-CARD-ROSTER] an SQR-245 external case has no MCP HTTP assignment")
            continue
        if isinstance(source, str) and source in source_platform:
            platforms[install] = source_platform[source]
        if not clients:
            inapplicable.append(install)
            continue
        for client in clients:
            if not isinstance(client, str):
                problems.append("[R-CROSS-CARD-ROSTER] an SQR-245 MCP HTTP client id is not a string")
                continue
            applicable.append((install, client))
    return applicable, inapplicable, platforms, problems


def validate_card_fixture(fixture: Dict[str, Any]) -> List[str]:
    problems: List[str] = []
    if fixture.get("service") != SERVICE_NAME:
        problems.append("[R-FIXTURE-CARD] fixture `service` must be the Unix MCP HTTP service `mcp-http`")
    raw_clients = fixture.get("clients") if isinstance(fixture.get("clients"), list) else []
    clients, client_problems = index_roster(raw_clients, "fixture `clients`", "R-FIXTURE-CARD")
    problems.extend(client_problems)
    if len(clients) != len(SQR458_CLIENTS):
        problems.append("[R-FIXTURE-CARD] fixture `clients` must be exactly the frozen original-client roster")

    allowed_platforms = fixture.get("allowed_platforms")
    allowed_transports = fixture.get("allowed_transports")
    allowed_port_modes = fixture.get("allowed_port_modes")
    for field, expected in (
        ("allowed_platforms", ["linux-x86_64", "macos-arm64"]),
        ("allowed_transports", ["loopback-direct", "same-host-https-proxy"]),
        ("allowed_port_modes", ["dynamic", "fixed"]),
        ("allowed_via", ["client", "original-proxy"]),
    ):
        value = fixture.get(field)
        if not isinstance(value, list) or sorted(str(item) for item in value) != sorted(expected):
            problems.append(f"[R-FIXTURE-CARD] fixture `{field}` must equal {expected!r}")
    if not isinstance(allowed_platforms, list):
        allowed_platforms = []
    if not isinstance(allowed_transports, list):
        allowed_transports = []
    if not isinstance(allowed_port_modes, list):
        allowed_port_modes = []

    seen_managers: List[str] = []
    seen_transports: List[str] = []
    seen_port_modes: List[str] = []
    seen_platforms: List[str] = []
    for client_id, client in clients.items():
        if sorted(client) != sorted(CLIENT_KEYS):
            problems.append(f"[R-FIXTURE-CARD] client {client_id!r} must declare exactly the frozen client fields")
        for field in ("install", "platform", "transport", "port_mode", "service_manager"):
            if canonical_id(client.get(field)) is None:
                problems.append(f"[R-FIXTURE-CARD] client {client_id!r} `{field}` must be a canonical identifier")
        platform = client.get("platform")
        transport = client.get("transport")
        port_mode = client.get("port_mode")
        manager = client.get("service_manager")
        if platform not in allowed_platforms:
            problems.append(f"[R-FIXTURE-CARD] client {client_id!r} platform is not an approved Unix platform")
        else:
            seen_platforms.append(str(platform))
        if transport not in allowed_transports:
            problems.append(f"[R-FIXTURE-CARD] client {client_id!r} transport is not an approved Unix transport")
        else:
            seen_transports.append(str(transport))
        if port_mode not in allowed_port_modes:
            problems.append(f"[R-FIXTURE-CARD] client {client_id!r} port mode is not approved")
        else:
            seen_port_modes.append(str(port_mode))
        if not isinstance(manager, str) or not manager.startswith("original-"):
            problems.append(
                f"[R-FIXTURE-CARD] client {client_id!r} must keep its original service manager "
                "(a replacement manager is not a handover)"
            )
        elif manager in seen_managers:
            problems.append(f"[R-FIXTURE-CARD] service manager {manager!r} is shared by more than one client")
        else:
            seen_managers.append(manager)
        proxy = client.get("proxy")
        if transport == "loopback-direct":
            if proxy is not None:
                problems.append(f"[R-FIXTURE-CARD] direct client {client_id!r} must not declare a proxy")
        elif transport == "same-host-https-proxy":
            if canonical_id(proxy) is None:
                problems.append(f"[R-FIXTURE-CARD] proxy client {client_id!r} must name its original proxy")
        applies = client.get("applies")
        if not isinstance(applies, list) or sorted(str(item) for item in applies) != sorted(CARD_MODES):
            problems.append(f"[R-FIXTURE-CARD] client {client_id!r} must apply to every frozen mode")
    if sorted(set(seen_platforms)) != sorted(str(item) for item in allowed_platforms):
        problems.append("[R-FIXTURE-CARD] the client roster must cover every approved Unix platform")
    if sorted(set(seen_transports)) != sorted(str(item) for item in allowed_transports):
        problems.append("[R-FIXTURE-CARD] the client roster must cover direct loopback and same-host HTTPS proxy")
    if sorted(set(seen_port_modes)) != sorted(str(item) for item in allowed_port_modes):
        problems.append("[R-FIXTURE-CARD] the client roster must cover fixed and dynamic ports")

    applicable, inapplicable, install_platforms, roster_problems = sqr245_roster()
    problems.extend(roster_problems)
    observed_pairs = [(str(client.get("install")), client_id) for client_id, client in clients.items()]
    if applicable and sorted(observed_pairs) != sorted(applicable):
        problems.append(
            "[R-CROSS-CARD-ROSTER] fixture clients do not equal the SQR-245 applicable MCP HTTP assignments"
        )
    for client_id, client in clients.items():
        expected_platform = install_platforms.get(str(client.get("install")))
        if expected_platform is not None and client.get("platform") != expected_platform:
            problems.append(
                f"[R-CROSS-CARD-ROSTER] client {client_id!r} platform does not equal its SQR-245 install platform"
            )
    raw_inapplicable = fixture.get("inapplicable_installs")
    if not isinstance(raw_inapplicable, list):
        problems.append("[R-FIXTURE-CARD] fixture `inapplicable_installs` must be a list")
        raw_inapplicable = []
    inapplicable_ids: List[str] = []
    saw_windows = False
    for index, item in enumerate(raw_inapplicable):
        ctx = f"fixture `inapplicable_installs[{index}]`"
        if not isinstance(item, dict) or sorted(item) != sorted(INAPPLICABLE_KEYS):
            problems.append(f"[R-FIXTURE-CARD] {ctx} must declare exactly `install` and `reason`")
            continue
        install = canonical_id(item.get("install"))
        reason = item.get("reason")
        if install is None or not isinstance(reason, str) or not reason.strip():
            problems.append(f"[R-FIXTURE-CARD] {ctx} needs a canonical install and a non-empty reason")
            continue
        if install in inapplicable_ids:
            problems.append(f"[R-FIXTURE-CARD] {ctx} repeats install {install!r}")
        inapplicable_ids.append(install)
        if reason == "windows-http-unsupported":
            saw_windows = True
            if install_platforms.get(install) != "windows-x86_64":
                problems.append("[R-FIXTURE-CARD] the Windows HTTP exclusion must name the Windows install")
    if inapplicable and sorted(inapplicable_ids) != sorted(inapplicable):
        problems.append(
            "[R-CROSS-CARD-ROSTER] fixture `inapplicable_installs` does not equal the SQR-245 installs "
            "with no original MCP HTTP client"
        )
    if not saw_windows:
        problems.append("[R-FIXTURE-CARD] Windows HTTP must stay explicitly out of scope")

    groups = fixture.get("endpoint_groups")
    if not isinstance(groups, list) or not groups:
        problems.append("[R-FIXTURE-CARD] fixture `endpoint_groups` must be a non-empty list")
        groups = []
    group_ids, group_problems = index_roster(groups, "fixture `endpoint_groups`", "R-FIXTURE-CARD")
    problems.extend(group_problems)
    grouped_clients: List[str] = []
    for group_id, group in group_ids.items():
        if sorted(group) != sorted(ENDPOINT_GROUP_KEYS):
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} must declare exactly the frozen fields")
            continue
        client_id = group.get("client")
        client = clients.get(client_id) if isinstance(client_id, str) else None
        if client is None:
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} names an unknown client")
            continue
        if client_id in grouped_clients:
            problems.append(f"[R-FIXTURE-CARD] client {client_id!r} is in more than one endpoint group")
        grouped_clients.append(client_id)
        if group.get("via") not in ("client", "original-proxy"):
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} has an unknown `via`")
        if group.get("port_mode") != client.get("port_mode"):
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} port mode does not match the client")
        if group.get("via") == "client" and client.get("transport") != "loopback-direct":
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} via=client is not the direct client")
        if group.get("via") == "original-proxy" and client.get("transport") != "same-host-https-proxy":
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} via=original-proxy is not the proxy client")
        if group.get("proxy_id") != client.get("proxy"):
            problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} proxy does not match the client")
        # The server announces an HTTP loopback upstream.  TLS, when used, terminates
        # at the same-host proxy frontend and is never the backend upstream.
        for field in ("approved_upstreams", "previous_upstreams"):
            values = group.get(field)
            if not isinstance(values, list) or not values:
                problems.append(f"[R-FIXTURE-CARD] endpoint group {group_id!r} `{field}` must be a non-empty list")
                continue
            for value in values:
                parsed = parse_loopback(value)
                if parsed is None or parsed[1] != "http":
                    problems.append(
                        f"[R-FIXTURE-CARD] endpoint group {group_id!r} `{field}` must be http "
                        "loopback URLs (the backend upstream is HTTP even when a proxy terminates TLS)"
                    )
        approved_urls = _loopback_urls(group.get("approved_upstreams"), "http")
        previous_urls = _loopback_urls(group.get("previous_upstreams"), "http")
        if group.get("port_mode") == "dynamic" and set(approved_urls) & set(previous_urls):
            problems.append(
                f"[R-FIXTURE-CARD] dynamic group {group_id!r} must not reuse the previous upstream"
            )
        frontends = group.get("approved_frontends")
        if group.get("via") == "client":
            if frontends is not None:
                problems.append(
                    f"[R-FIXTURE-CARD] direct group {group_id!r} must not declare an HTTPS frontend"
                )
        elif group.get("via") == "original-proxy":
            if not isinstance(frontends, list) or not frontends:
                problems.append(
                    f"[R-FIXTURE-CARD] proxy group {group_id!r} must declare an HTTPS loopback frontend"
                )
            else:
                for value in frontends:
                    parsed = parse_loopback(value)
                    if parsed is None or parsed[1] != "https":
                        problems.append(
                            f"[R-FIXTURE-CARD] proxy group {group_id!r} frontend must be an https loopback URL"
                        )
        if group.get("port_mode") == "fixed":
            fixed_port = group.get("fixed_port")
            if not _positive_int(fixed_port):
                problems.append(f"[R-FIXTURE-CARD] fixed group {group_id!r} must freeze `fixed_port`")
            elif isinstance(frontends, list):
                for value in frontends:
                    parsed = parse_loopback(value)
                    if parsed is not None and parsed[1] == "https" and parsed[2] != fixed_port:
                        problems.append(
                            f"[R-FIXTURE-CARD] fixed group {group_id!r} frontend port is not `fixed_port`"
                        )
        elif group.get("fixed_port") is not None:
            problems.append(f"[R-FIXTURE-CARD] dynamic group {group_id!r} must not freeze `fixed_port`")
    if clients and sorted(grouped_clients) != sorted(clients):
        problems.append("[R-FIXTURE-CARD] endpoint groups must cover exactly the frozen clients")

    authorization = fixture.get("actor_authorization")
    if not isinstance(authorization, dict) or set(authorization) != set(clients):
        problems.append("[R-FIXTURE-CARD] fixture `actor_authorization` must cover exactly the frozen clients")
    elif isinstance(authorization, dict):
        for client_id, auth in authorization.items():
            if not isinstance(auth, dict) or sorted(auth) != sorted(ACTOR_AUTH_KEYS):
                problems.append(
                    f"[R-FIXTURE-CARD] actor authorization for {client_id!r} must be exactly "
                    f"{list(ACTOR_AUTH_KEYS)!r}"
                )
                continue
            actor = auth.get("actor")
            if not isinstance(actor, str) or ACTOR_RE.fullmatch(actor) is None:
                problems.append(
                    f"[R-FIXTURE-CARD] actor authorization for {client_id!r} `actor` must match "
                    "[A-Za-z0-9._-]{1,64}"
                )
            if not isinstance(auth.get("allow_write"), bool):
                problems.append(
                    f"[R-FIXTURE-CARD] actor authorization for {client_id!r} `allow_write` must be a boolean"
                )
            allow_write = auth.get("allow_write") is True
            if auth.get("read_tools") != list(READ_ONLY_TOOLS):
                problems.append(
                    f"[R-FIXTURE-CARD] actor authorization for {client_id!r} `read_tools` must equal "
                    "the registered read-only MCP tools"
                )
            expected_write = list(WRITE_TOOLS) if allow_write else []
            if auth.get("write_tools") != expected_write:
                problems.append(
                    f"[R-FIXTURE-CARD] actor authorization for {client_id!r} `write_tools` must equal "
                    "the tools enabled by `allow_write`"
                )
    records = fixture.get("business_records")
    if not isinstance(records, dict) or set(records) != set(clients):
        problems.append("[R-FIXTURE-CARD] fixture `business_records` must cover exactly the frozen clients")
    elif isinstance(records, dict):
        for client_id, record in records.items():
            if not isinstance(record, dict) or sorted(record) != sorted(BUSINESS_RECORD_KEYS):
                problems.append(
                    f"[R-FIXTURE-CARD] business record {client_id!r} must declare tool, input, repo and digest"
                )
                continue
            tool_name = record.get("tool")
            auth = authorization.get(client_id) if isinstance(authorization, dict) else None
            allow_write = isinstance(auth, dict) and auth.get("allow_write") is True
            if not _tool_is_effective(tool_name, allow_write):
                problems.append(
                    f"[R-FIXTURE-CARD] business record {client_id!r} tool {tool_name!r} is not a "
                    "registered MCP tool for this actor's allow_write mode"
                )
            if tool_name != FROZEN_BUSINESS_TOOL:
                problems.append(
                    f"[R-FIXTURE-CARD] business record {client_id!r} tool must be the frozen "
                    f"`{FROZEN_BUSINESS_TOOL}` business call with empty arguments"
                )
            if canonical_id(record.get("repo")) is None:
                problems.append(f"[R-FIXTURE-CARD] business record {client_id!r} needs a canonical repo")
            if not isinstance(record.get("input"), dict) or record.get("input") != {}:
                problems.append(
                    f"[R-FIXTURE-CARD] business record {client_id!r} `{FROZEN_BUSINESS_TOOL}` "
                    "takes no parameters; `input` must be {}"
                )
            if not digest_ok(record.get("result_digest")):
                problems.append(f"[R-FIXTURE-CARD] business record {client_id!r} result_digest must be a sha256 reference")
            if not str(record.get("repo", "")).startswith("synthetic-"):
                problems.append(f"[R-FIXTURE-CARD] business record {client_id!r} must name a synthetic repository")

    budget = fixture.get("timing_budget")
    if not isinstance(budget, dict) or sorted(budget) != sorted(TIMING_BUDGET_KEYS):
        problems.append("[R-FIXTURE-CARD] fixture `timing_budget` must freeze the handover time limits")
    elif isinstance(budget, dict):
        for key in TIMING_BUDGET_KEYS:
            if not _positive_int(budget.get(key)):
                problems.append(f"[R-FIXTURE-CARD] fixture `timing_budget.{key}` must be a positive integer")
    control = fixture.get("rotation_control")
    if canonical_id(control) is None:
        problems.append("[R-FIXTURE-CARD] fixture `rotation_control` must be a canonical identifier")
    swap_phases = fixture.get("swap_phases")
    if swap_phases != ["pre-swap", "post-swap"]:
        problems.append("[R-FIXTURE-CARD] fixture `swap_phases` must be exactly pre-swap then post-swap")

    for mode in CARD_MODES:
        declared = sorted(fixture_subject_entries(fixture, mode))
        derived = sorted(derive_mode_subjects(fixture, mode))
        if declared != derived:
            problems.append(
                f"[R-FIXTURE-SUBJECTS] fixture `receipt_subjects[{mode!r}]` does not equal the roster-derived coverage"
            )
    return problems


def _budget(fixture: Dict[str, Any], field: str) -> int:
    budget = fixture.get("timing_budget")
    if not isinstance(budget, dict):
        return 0
    value = budget.get(field)
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return 0
    return value


def _section(report: Report, plan: Dict[str, Any]) -> Dict[str, Any]:
    return report.mapping(plan.get("sqr458"), "plan.sqr458", "R-PLAN-SECTION")


def _require_elapsed(
    report: Report,
    record: Dict[str, Any],
    field: str,
    ctx: str,
    code: str,
    *,
    exact_zero: bool,
    maximum: int,
) -> None:
    if exact_zero:
        report.integer(record, field, ctx, minimum=0, maximum=0, code=code)
    else:
        report.integer(record, field, ctx, minimum=1, maximum=maximum, code=code)


def _proxy_equal(observed: Any, expected: Any) -> bool:
    if expected is None:
        return observed is None
    return canonical_id(observed) == expected


# --------------------------------------------------------------------------- #
# --inventory
# --------------------------------------------------------------------------- #


def evaluate_inventory(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    clients = client_map(fixture)
    inapplicable = {
        str(item.get("install"))
        for item in (fixture.get("inapplicable_installs") if isinstance(fixture.get("inapplicable_installs"), list) else [])
        if isinstance(item, dict) and isinstance(item.get("install"), str)
    }
    allowed_platforms = fixture.get("allowed_platforms") if isinstance(fixture.get("allowed_platforms"), list) else []
    section = _section(report, plan)
    inventory = report.mapping(section.get("inventory"), "plan.sqr458.inventory", "R-PLAN-SECTION")
    bindings = report.sequence(inventory.get("bindings"), "plan.sqr458.inventory.bindings", "R-INVENTORY-COVERAGE")
    expected = [
        (
            client_id,
            str(client.get("install")),
            SERVICE_NAME,
            str(client.get("platform")),
            str(client.get("transport")),
            str(client.get("port_mode")),
            str(client.get("service_manager")),
        )
        for client_id, client in sorted(clients.items())
    ]
    observed: List[Tuple[str, str, str, str, str, str, str]] = []
    for index, binding in enumerate(bindings):
        ctx = f"plan.sqr458.inventory.bindings[{index}]"
        report.closed(binding, ctx, INVENTORY_KEYS, INVENTORY_KEYS, "R-INVENTORY-SCHEMA")
        if not isinstance(binding, dict):
            continue
        client_id = report.canonical(binding, "client", ctx, "R-INVENTORY-SCHEMA")
        client = clients.get(client_id)
        install = report.canonical(binding, "install", ctx, "R-INVENTORY-SCHEMA")
        if install in inapplicable:
            report.add(
                f"{ctx}: install {install!r} is not an applicable original MCP HTTP install",
                "R-INVENTORY-INAPPLICABLE",
            )
        platform = report.canonical(binding, "platform", ctx, "R-INVENTORY-PLATFORM")
        if platform and platform not in [str(item) for item in allowed_platforms]:
            report.add(f"{ctx}: platform {platform!r} is outside the approved Unix set", "R-INVENTORY-PLATFORM")
        service = report.canonical(binding, "service", ctx, "R-INVENTORY-SERVICE")
        if service and service != SERVICE_NAME:
            report.add(f"{ctx}: service must be the original Unix MCP HTTP service", "R-INVENTORY-SERVICE")
        manager = report.canonical(binding, "service_manager", ctx, "R-INVENTORY-MANAGER")
        if client is None:
            report.add(f"{ctx}: the client is not on the frozen original-client roster", "R-INVENTORY-ROSTER")
        else:
            if manager and manager != client.get("service_manager"):
                report.add(f"{ctx}: the service manager is not the original manager", "R-INVENTORY-MANAGER")
            if platform and platform != client.get("platform"):
                report.add(f"{ctx}: platform does not equal the frozen client platform", "R-INVENTORY-PLATFORM")
        report.flag(binding, "confirmed_before_swap", True, ctx, "R-INVENTORY-CONFIRMED")
        observed.append(
            (
                client_id,
                install,
                service,
                platform,
                report.canonical(binding, "transport", ctx, "R-INVENTORY-SCHEMA"),
                report.canonical(binding, "port_mode", ctx, "R-INVENTORY-SCHEMA"),
                manager,
            )
        )
    compare_multiset(
        report,
        expected,
        observed,
        "MCP HTTP service and original-client binding roster",
        "R-INVENTORY-ROSTER",
    )
    report.metrics["bindings"] = len(bindings)


# --------------------------------------------------------------------------- #
# --quiesce
# --------------------------------------------------------------------------- #


def evaluate_quiesce(
    report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], parsed: Dict[str, Any]
) -> None:
    clients = client_map(fixture)
    section = _section(report, plan)
    quiesce = report.mapping(section.get("quiesce"), "plan.sqr458.quiesce", "R-PLAN-SECTION")
    records = report.sequence(quiesce.get("records"), "plan.sqr458.quiesce.records", "R-QUIESCE-COVERAGE")
    as_of = parsed.get("as_of")
    phase_started_at = parsed.get("phase_started_at")
    observed: List[str] = []
    residual = 0
    for index, record in enumerate(records):
        ctx = f"plan.sqr458.quiesce.records[{index}]"
        report.closed(record, ctx, QUIESCE_KEYS, QUIESCE_KEYS, "R-QUIESCE-SCHEMA")
        if not isinstance(record, dict):
            continue
        client_id = report.canonical(record, "client", ctx, "R-QUIESCE-SCHEMA")
        client = clients.get(client_id)
        if client is None:
            report.add(f"{ctx}: the client is not on the frozen original-client roster", "R-QUIESCE-COVERAGE")
        observed.append(client_id)
        running = report.integer(record, "running_old_services", ctx, minimum=0, code="R-QUIESCE-RUNNING")
        restartable = report.integer(
            record, "auto_restartable_old_services", ctx, minimum=0, code="R-QUIESCE-RESTARTABLE"
        )
        chains = report.integer(record, "unsettled_call_chains", ctx, minimum=0, code="R-QUIESCE-CHAINS")
        if running != 0:
            report.add(f"{ctx}: an old MCP HTTP service is still running at stop-write signoff", "R-QUIESCE-RUNNING")
        if restartable != 0:
            report.add(
                f"{ctx}: an old MCP HTTP service can still restart automatically at stop-write signoff",
                "R-QUIESCE-RESTARTABLE",
            )
        if chains != 0:
            report.add(f"{ctx}: an original call chain is still unsettled at stop-write signoff", "R-QUIESCE-CHAINS")
        if running > 0:
            residual += running
        if restartable > 0:
            residual += restartable
        if chains > 0:
            residual += chains
        manager = report.canonical(record, "service_manager", ctx, "R-QUIESCE-MANAGER")
        if client is not None and manager and manager != client.get("service_manager"):
            report.add(f"{ctx}: the quiesced manager is not the original service manager", "R-QUIESCE-MANAGER")
        signoff = report.timestamp(record, "signoff_at", ctx, "R-QUIESCE-SIGNOFF")
        if signoff is not None:
            if phase_started_at is not None and signoff < phase_started_at:
                report.add(f"{ctx}: `signoff_at` precedes the trusted phase start", "R-QUIESCE-SIGNOFF")
            if as_of is not None and signoff > as_of:
                report.add(f"{ctx}: `signoff_at` is after the evaluation instant", "R-QUIESCE-SIGNOFF")
        _require_elapsed(
            report, record, "stop_seconds", ctx, "R-QUIESCE-BUDGET", exact_zero=False, maximum=_budget(fixture, "stop_seconds")
        )
        _require_elapsed(
            report, record, "drain_seconds", ctx, "R-QUIESCE-BUDGET", exact_zero=False, maximum=_budget(fixture, "drain_seconds")
        )
        report.integer(record, "retries", ctx, minimum=0, maximum=_budget(fixture, "max_retries"), code="R-QUIESCE-RETRY")
    compare_multiset(report, sorted(clients), sorted(observed), "quiesce coverage", "R-QUIESCE-COVERAGE")
    report.metrics["records"] = len(records)
    report.metrics["old_service_chains"] = residual


# --------------------------------------------------------------------------- #
# --endpoint
# --------------------------------------------------------------------------- #


def evaluate_endpoint(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    clients = client_map(fixture)
    groups = {
        str(item.get("id")): item
        for item in (fixture.get("endpoint_groups") if isinstance(fixture.get("endpoint_groups"), list) else [])
        if isinstance(item, dict) and isinstance(item.get("id"), str)
    }
    by_client = {
        str(item.get("client")): item
        for item in groups.values()
        if isinstance(item.get("client"), str)
    }
    section = _section(report, plan)
    endpoint = report.mapping(section.get("endpoint"), "plan.sqr458.endpoint", "R-PLAN-SECTION")
    records = report.sequence(endpoint.get("records"), "plan.sqr458.endpoint.records", "R-ENDPOINT-COVERAGE")
    expected_clients = sorted(clients)
    observed_clients: List[str] = []
    for index, record in enumerate(records):
        ctx = f"plan.sqr458.endpoint.records[{index}]"
        report.closed(record, ctx, ENDPOINT_KEYS, ENDPOINT_KEYS, "R-ENDPOINT-SCHEMA")
        if not isinstance(record, dict):
            continue
        client_id = report.canonical(record, "client", ctx, "R-ENDPOINT-SCHEMA")
        client = clients.get(client_id)
        group = by_client.get(client_id)
        if client is None or group is None:
            report.add(f"{ctx}: the client has no frozen ready-address group", "R-ENDPOINT-COVERAGE")
            group = {}
        observed_clients.append(client_id)
        group_id = report.canonical(record, "group", ctx, "R-ENDPOINT-GROUP")
        if group and group_id != group.get("id"):
            report.add(f"{ctx}: group does not equal the frozen ready-address group", "R-ENDPOINT-GROUP")
        via = report.canonical(record, "via", ctx, "R-ENDPOINT-VIA")
        if group and via != group.get("via"):
            report.add(f"{ctx}: the enabled path is not the original client or its original proxy", "R-ENDPOINT-VIA")
        if group and not _proxy_equal(record.get("proxy_id"), group.get("proxy_id")):
            report.add(f"{ctx}: `proxy_id` does not equal the original proxy", "R-ENDPOINT-PROXY")
        report.flag(record, "announced_after_rotation", True, ctx, "R-ENDPOINT-ANNOUNCE")
        report.flag(record, "exclusive_protection", True, ctx, "R-ENDPOINT-EXCLUSIVE")
        report.flag(record, "original_file_state_verified", True, ctx, "R-ENDPOINT-FILE-STATE")
        report.flag(record, "loopback", True, ctx, "R-ENDPOINT-LOOPBACK")
        upstreams = record.get("upstreams")
        observed_upstreams: List[str] = []
        if not isinstance(upstreams, list) or not upstreams:
            report.add(f"{ctx}: `upstreams` must be a non-empty list of loopback endpoints", "R-ENDPOINT-SCHEMA")
        else:
            for value in upstreams:
                parsed = parse_loopback(value)
                if parsed is None:
                    report.add(f"{ctx}: an upstream is not a loopback endpoint", "R-ENDPOINT-LOOPBACK")
                    observed_upstreams.append("<not-loopback>")
                    continue
                if parsed[1] != "http":
                    report.add(
                        f"{ctx}: backend upstream must be HTTP loopback; TLS terminates at the proxy",
                        "R-ENDPOINT-LOOPBACK",
                    )
                    observed_upstreams.append("<https-backend>")
                    continue
                observed_upstreams.append(parsed[0])
            approved = _loopback_urls(group.get("approved_upstreams"), "http")
            previous = _loopback_urls(group.get("previous_upstreams"), "http")
            compare_multiset(
                report,
                approved,
                observed_upstreams,
                f"{ctx} upstream endpoints",
                "R-ENDPOINT-UPSTREAM",
            )
            if group.get("port_mode") == "dynamic" and set(observed_upstreams) & set(previous):
                report.add(
                    f"{ctx}: the dynamic reopen reused a previous-generation upstream",
                    "R-ENDPOINT-DYNAMIC-PORT",
                )
        if group:
            if group.get("via") == "client":
                if record.get("frontends") is not None:
                    report.add(
                        f"{ctx}: a direct client must not enable a proxy frontend",
                        "R-ENDPOINT-LOOPBACK",
                    )
            elif group.get("via") == "original-proxy":
                frontends = record.get("frontends")
                observed_frontends: List[str] = []
                if not isinstance(frontends, list) or not frontends:
                    report.add(
                        f"{ctx}: proxy frontend must be a non-empty list of HTTPS loopback endpoints",
                        "R-ENDPOINT-LOOPBACK",
                    )
                else:
                    for value in frontends:
                        parsed = parse_loopback(value)
                        if parsed is None:
                            report.add(f"{ctx}: a proxy frontend is not a loopback endpoint", "R-ENDPOINT-LOOPBACK")
                            observed_frontends.append("<not-loopback>")
                            continue
                        if parsed[1] != "https":
                            report.add(
                                f"{ctx}: proxy frontend must be HTTPS; the backend upstream stays HTTP",
                                "R-ENDPOINT-LOOPBACK",
                            )
                            observed_frontends.append("<not-https>")
                            continue
                        observed_frontends.append(parsed[0])
                        if group.get("port_mode") == "fixed" and parsed[2] != group.get("fixed_port"):
                            report.add(
                                f"{ctx}: the fixed-port frontend is not the approved port",
                                "R-ENDPOINT-FIXED-PORT",
                            )
                    compare_multiset(
                        report,
                        _loopback_urls(group.get("approved_frontends"), "https"),
                        observed_frontends,
                        f"{ctx} proxy frontends",
                        "R-ENDPOINT-UPSTREAM",
                    )
        direct = group.get("via") == "client"
        _require_elapsed(
            report,
            record,
            "reopen_seconds",
            ctx,
            "R-ENDPOINT-BUDGET",
            exact_zero=False,
            maximum=_budget(fixture, "reopen_seconds"),
        )
        _require_elapsed(
            report,
            record,
            "proxy_reload_seconds",
            ctx,
            "R-ENDPOINT-BUDGET",
            exact_zero=direct,
            maximum=_budget(fixture, "proxy_reload_seconds"),
        )
        report.integer(record, "retries", ctx, minimum=0, maximum=_budget(fixture, "max_retries"), code="R-ENDPOINT-RETRY")
    compare_multiset(report, expected_clients, observed_clients, "endpoint coverage", "R-ENDPOINT-COVERAGE")
    report.metrics["records"] = len(records)


# --------------------------------------------------------------------------- #
# --rotation
# --------------------------------------------------------------------------- #


def evaluate_rotation(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    clients = client_map(fixture)
    control = fixture.get("rotation_control")
    section = _section(report, plan)
    rotation = report.mapping(section.get("rotation"), "plan.sqr458.rotation", "R-PLAN-SECTION")
    records = report.sequence(rotation.get("records"), "plan.sqr458.rotation.records", "R-ROTATION-COVERAGE")
    observed: List[str] = []
    accepted = 0
    for index, record in enumerate(records):
        ctx = f"plan.sqr458.rotation.records[{index}]"
        report.closed(record, ctx, ROTATION_KEYS, ROTATION_KEYS, "R-ROTATION-SCHEMA")
        if not isinstance(record, dict):
            continue
        client_id = report.canonical(record, "client", ctx, "R-ROTATION-SCHEMA")
        if client_id not in clients:
            report.add(f"{ctx}: the client is not on the frozen original-client roster", "R-ROTATION-COVERAGE")
        observed.append(client_id)
        if report.canonical(record, "control", ctx, "R-ROTATION-CONTROL") != control:
            report.add(
                f"{ctx}: the rotation control is not the frozen isolation-protocol regression",
                "R-ROTATION-CONTROL",
            )
        count = report.integer(
            record, "previous_generation_acceptances", ctx, minimum=0, code="R-ROTATION-ACCEPTANCE"
        )
        if count != 0:
            report.add(
                f"{ctx}: the new service accepted a previous-generation token {count} time(s); the count must be zero",
                "R-ROTATION-ACCEPTANCE",
            )
        if count > 0:
            accepted += count
        report.flag(record, "token_rotated_before_announce", True, ctx, "R-ROTATION-ORDER")
        report.evidence(record, "evidence_ref", ctx, "R-ROTATION-EVIDENCE")
        evidence = record.get("evidence_ref")
        expected_evidence = f"controlled://sqr458/rotation/{client_id}"
        if isinstance(evidence, str) and evidence != expected_evidence:
            report.add(
                f"{ctx}: rotation evidence is not bound to this original client",
                "R-ROTATION-EVIDENCE",
            )
    compare_multiset(report, sorted(clients), sorted(observed), "rotation coverage", "R-ROTATION-COVERAGE")
    report.metrics["records"] = len(records)
    report.metrics["previous_generation_acceptances"] = accepted


# --------------------------------------------------------------------------- #
# --scope
# --------------------------------------------------------------------------- #


def evaluate_scope(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    clients = client_map(fixture)
    table = fixture.get("actor_authorization") if isinstance(fixture.get("actor_authorization"), dict) else {}
    section = _section(report, plan)
    scope = report.mapping(section.get("scope"), "plan.sqr458.scope", "R-PLAN-SECTION")
    records = report.sequence(scope.get("records"), "plan.sqr458.scope.records", "R-SCOPE-COVERAGE")
    observed: List[str] = []
    for index, record in enumerate(records):
        ctx = f"plan.sqr458.scope.records[{index}]"
        report.closed(record, ctx, SCOPE_KEYS, SCOPE_KEYS, "R-SCOPE-SCHEMA")
        if not isinstance(record, dict):
            continue
        client_id = report.canonical(record, "client", ctx, "R-SCOPE-SCHEMA")
        if client_id not in clients:
            report.add(f"{ctx}: the client is not on the frozen original-client roster", "R-SCOPE-COVERAGE")
        observed.append(client_id)
        # Server actors are not canonical identifiers: ``validate_actor`` allows
        # a leading ``_``, ``.`` or ``-``.  Both sides use ``ACTOR_RE.fullmatch``.
        raw_actor = record.get("actor")
        if not isinstance(raw_actor, str) or ACTOR_RE.fullmatch(raw_actor) is None:
            report.add(
                f"{ctx}: `actor` must match the server actor grammar [A-Za-z0-9._-]{{1,64}}",
                "R-SCOPE-ACTOR",
            )
            actor = None
        else:
            actor = raw_actor
        expected = table.get(client_id) if isinstance(table.get(client_id), dict) else None
        if expected is None:
            report.add(f"{ctx}: no frozen actor authorization exists for this client", "R-SCOPE-PERMISSION")
            continue
        raw_frozen = expected.get("actor")
        if not isinstance(raw_frozen, str) or ACTOR_RE.fullmatch(raw_frozen) is None:
            report.add(
                f"{ctx}: the frozen server actor must match [A-Za-z0-9._-]{{1,64}}",
                "R-SCOPE-ACTOR",
            )
        elif actor is not None and actor != raw_frozen:
            report.add(f"{ctx}: actor does not equal the frozen server actor", "R-SCOPE-ACTOR")
        if record.get("allow_write") is not expected.get("allow_write"):
            report.add(
                f"{ctx}: `allow_write` does not equal the frozen server authorization",
                "R-SCOPE-WRITE",
            )
        read_tools = record.get("read_tools")
        write_tools = record.get("write_tools")
        if not isinstance(read_tools, list) or not isinstance(write_tools, list):
            report.add(f"{ctx}: `read_tools` and `write_tools` must be lists", "R-SCOPE-SCHEMA")
        else:
            if read_tools != expected.get("read_tools"):
                report.add(
                    f"{ctx}: read tools do not equal the effective read-only permissions",
                    "R-SCOPE-PERMISSION",
                )
            if write_tools != expected.get("write_tools"):
                report.add(
                    f"{ctx}: write tools do not equal the effective allow_write permissions",
                    "R-SCOPE-PERMISSION",
                )
    compare_multiset(report, sorted(clients), sorted(observed), "scope coverage", "R-SCOPE-COVERAGE")
    report.metrics["records"] = len(records)


# --------------------------------------------------------------------------- #
# --call
# --------------------------------------------------------------------------- #


def evaluate_call(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any]) -> None:
    clients = client_map(fixture)
    business = fixture.get("business_records") if isinstance(fixture.get("business_records"), dict) else {}
    table = fixture.get("actor_authorization") if isinstance(fixture.get("actor_authorization"), dict) else {}
    phases = fixture.get("swap_phases") if isinstance(fixture.get("swap_phases"), list) else []
    section = _section(report, plan)
    call = report.mapping(section.get("call"), "plan.sqr458.call", "R-PLAN-SECTION")
    records = report.sequence(call.get("records"), "plan.sqr458.call.records", "R-CALL-COVERAGE")
    expected_pairs = [(client_id, str(phase)) for client_id in sorted(clients) for phase in phases]
    observed_pairs: List[Tuple[str, str]] = []
    for index, record in enumerate(records):
        ctx = f"plan.sqr458.call.records[{index}]"
        report.closed(record, ctx, CALL_KEYS, CALL_KEYS, "R-CALL-SCHEMA")
        if not isinstance(record, dict):
            continue
        client_id = report.canonical(record, "client", ctx, "R-CALL-SCHEMA")
        phase = report.canonical(record, "phase", ctx, "R-CALL-PHASE")
        if client_id not in clients:
            report.add(f"{ctx}: the client is not on the frozen original-client roster", "R-CALL-COVERAGE")
        if phase and phase not in [str(item) for item in phases]:
            report.add(f"{ctx}: phase is not a frozen pre-swap or post-swap observation", "R-CALL-PHASE")
        observed_pairs.append((client_id, phase))
        expected = business.get(client_id) if isinstance(business.get(client_id), dict) else None
        tool = report.canonical(record, "tool", ctx, "R-CALL-TOOL")
        repo = report.canonical(record, "repo", ctx, "R-CALL-REPO")
        auth = table.get(client_id) if isinstance(table, dict) else None
        allow_write = isinstance(auth, dict) and auth.get("allow_write") is True
        if tool and not _tool_is_effective(tool, allow_write):
            report.add(
                f"{ctx}: tool {tool!r} is not a registered MCP tool for this actor's allow_write mode",
                "R-CALL-TOOL",
            )
        if tool != FROZEN_BUSINESS_TOOL:
            report.add(
                f"{ctx}: the frozen business tool must be `{FROZEN_BUSINESS_TOOL}` with empty arguments",
                "R-CALL-TOOL",
            )
        if record.get("repo_kind") != "synthetic":
            report.add(f"{ctx}: the tool call must run against the synthetic repository", "R-CALL-REPO")
        arguments = record.get("input")
        if not isinstance(arguments, dict) or arguments != {}:
            report.add(
                f"{ctx}: `input` must be {{}}; `{FROZEN_BUSINESS_TOOL}` takes no parameters",
                "R-CALL-INPUT",
            )
        if expected is None:
            report.add(f"{ctx}: no frozen business record exists for this client", "R-CALL-RESULT")
        else:
            if tool and tool != expected.get("tool"):
                report.add(f"{ctx}: tool does not equal the frozen business record", "R-CALL-TOOL")
            if isinstance(arguments, dict) and arguments != expected.get("input"):
                report.add(f"{ctx}: input does not equal the frozen synthetic tool input", "R-CALL-INPUT")
            if repo and repo != expected.get("repo"):
                report.add(f"{ctx}: repo does not equal the frozen synthetic repository", "R-CALL-REPO")
            digest = record.get("result_digest")
            if not digest_ok(digest):
                report.add(f"{ctx}: `result_digest` must be a sha256 digest reference", "R-CALL-RESULT")
            elif digest != expected.get("result_digest"):
                report.add(
                    f"{ctx}: the tool-call result does not equal the frozen business record",
                    "R-CALL-RESULT",
                )
        _require_elapsed(
            report,
            record,
            "response_seconds",
            ctx,
            "R-CALL-BUDGET",
            exact_zero=False,
            maximum=_budget(fixture, "client_response_seconds"),
        )
        report.integer(record, "retries", ctx, minimum=0, maximum=_budget(fixture, "max_retries"), code="R-CALL-RETRY")
    compare_multiset(report, expected_pairs, observed_pairs, "tool-call coverage", "R-CALL-COVERAGE")
    report.metrics["records"] = len(records)


MODE_EVALUATORS = {
    "inventory": lambda report, fixture, plan, parsed: evaluate_inventory(report, fixture, plan),
    "quiesce": evaluate_quiesce,
    "endpoint": lambda report, fixture, plan, parsed: evaluate_endpoint(report, fixture, plan),
    "rotation": lambda report, fixture, plan, parsed: evaluate_rotation(report, fixture, plan),
    "scope": lambda report, fixture, plan, parsed: evaluate_scope(report, fixture, plan),
    "call": lambda report, fixture, plan, parsed: evaluate_call(report, fixture, plan),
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
        report.add("the frozen SQR-458 fixture could not be loaded (fail closed)", "R-FIXTURE-MISSING")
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
        prog="sqr458_mcp_http.py",
        description=(
            "Verify the Unix MCP HTTP original-client handover (SQR-458). "
            "Read-only and offline: no client is started, no token is read and no service is restarted."
        ),
    )
    parser.add_argument("--inventory", action="store_true", help="original MCP HTTP service and client bindings")
    parser.add_argument("--quiesce", action="store_true", help="old services and call chains at stop-write signoff")
    parser.add_argument("--endpoint", action="store_true", help="approved ready addresses versus enabled upstreams")
    parser.add_argument("--rotation", action="store_true", help="previous-generation token acceptances on the new service")
    parser.add_argument("--scope", action="store_true", help="reopened client permissions versus the actor table")
    parser.add_argument("--call", action="store_true", help="pre-swap and post-swap tool-call results")
    parser.add_argument("--offline-replay", dest="offline_replay", action="store_true", help="synthetic offline replay (never a release acceptance verdict)")
    parser.add_argument("--live-acceptance", dest="live_acceptance", action="store_true", help="live release acceptance; fails closed without an independent provenance verifier")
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
            ("endpoint", args.endpoint),
            ("rotation", args.rotation),
            ("scope", args.scope),
            ("call", args.call),
        )
        if selected
    ]
    if not modes:
        print(
            "usage error: choose at least one of --inventory, --quiesce, --endpoint, --rotation, --scope, --call",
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
