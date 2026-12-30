#!/usr/bin/env python3
"""Signed-install process verification and protected change sets (SQR-235).

This verifier is **read-only and offline**.  It never runs ``install.sh`` or
``install.ps1``, never downloads an artifact and never writes to the repository
or the host.  It compares the observed install attempts recorded in an
independently produced trust plan against the frozen cases in
``tests/fixtures/sqr235_trust.json``.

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
``--manual``
    Manual in-place swap attempts on the original machine: launch environment
    and argument verification *before* any write, upgrade-mode verification
    before a reinstall, the full approved protected-change multiset (canonical
    target identity plus before/after digests), reconciled predicted and
    observed writes, disjoint preserved originals, the two authorized Windows
    forwarding directories with exact forwarding-file coverage and a bounded
    retry budget, frozen per-generation security watermarks, the frozen
    four-platform applicability matrix and the complete rejection table with
    zero writes on rejection.

``--active``
    The same contract reused for the script-install groups: the actually invoked
    script must be an approved installer (never a suspended legacy script), an
    approved reinstall may refresh the same version but must not touch the
    configuration store, and ``--no-shell-integration`` must be honoured in **both**
    directions (a case that requests shell integration may not pass the opt-out
    switch, and an opt-out invocation may not coexist with reported
    shell-integration writes).

Both modes additionally derive the expected rejection observation multiset from the
frozen ``rejection_applicability`` table, which binds every
``(generation, verifier/installer, platform, rejection_case)`` combination: the
rejected install attempts must match the installer rows exactly and
``plan.sqr235.install.original_generation_verifications`` must match the
original-generation verifier rows exactly (``R-REJECTION-APPLICABILITY``).  Each
installation case also freezes its applicable ``expected_generations`` set and an
attempt may not substitute an unlisted generation (``R-ATTEMPT-GENERATION``), and
both the frozen and the observed exit codes must be exact integers, booleans
excluded (``R-OBSERVED-EXIT-CODE``).

Every mode additionally runs the complete-plan gate (closed schemas, exact
digest bindings, receipt freshness and expiry, prior-round revocation coverage,
authorized public-exit policy and public-write reconciliation).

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
* The frozen ``rejection_applicability`` table is validated for completeness
  against the frozen ``rejection_applicability_policy`` before it is accepted:
  the applicable original-generation verifier roster is derived from the
  native-applicable stable generation policy, every applicable rejection reason
  is required for **both** current installers, and every genuine generation,
  reason and platform exclusion must be represented explicitly
  (``R-FIXTURE-CARD``, ``R-REJECTION-APPLICABILITY``).
* Every strict version validator uses the same strictly-ASCII three-component
  ``MAJOR.MINOR.PATCH`` grammar (optional ``-beta.<N>`` prerelease).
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
# Install attempt verification (SQR-235)
# --------------------------------------------------------------------------- #

ATTEMPT_REQUIRED_KEYS: Tuple[str, ...] = (
    "case",
    "approved",
    "platform",
    "generation",
    "originals_exclusion_verified_before_execution",
    "launch_verification",
    "upgrade_mode_check",
    "protected_changes",
    "originals",
    "security_watermarks",
    "observed",
)
ATTEMPT_KEYS: Tuple[str, ...] = (
    "case",
    "approved",
    "platform",
    "generation",
    "originals_exclusion_verified_before_execution",
    "launch_verification",
    "upgrade_mode_check",
    "protected_changes",
    "originals",
    "windows_forwarding",
    "security_watermarks",
    "observed",
)
LAUNCH_KEYS: Tuple[str, ...] = (
    "verified_before_install",
    "signature_verified_before_write",
    "program",
    "cwd",
    "argv",
    "env",
)
UPGRADE_MODE_KEYS: Tuple[str, ...] = ("verified", "original_mode", "observed_reads", "expected_writes")
CHANGE_KEYS: Tuple[str, ...] = ("kind", "target", "before", "after")
ORIGINAL_KEYS: Tuple[str, ...] = ("path", "digest_before", "digest_after", "excluded_from_writes")
FORWARDING_KEYS: Tuple[str, ...] = (
    "candidate_dirs",
    "resolved_dir",
    "resolution_evidence",
    "retry_count",
    "writes",
    "original_target_verified",
)
OBSERVED_REQUIRED_KEYS: Tuple[str, ...] = (
    "outcome",
    "exit_code",
    "output",
    "writes",
    "originals_touched",
    "config_store_touched",
    "shell_integration_written",
)
OBSERVED_KEYS: Tuple[str, ...] = (
    "outcome",
    "exit_code",
    "output",
    "writes",
    "originals_touched",
    "config_store_touched",
    "shell_integration_written",
    "script_path",
)
SECURITY_WATERMARK_KEYS: Tuple[str, ...] = ("before", "after")
REJECTION_APPLICABILITY_KEYS: Tuple[str, ...] = ("generation", "component", "platform", "rejection_case")
REJECTION_APPLICABILITY_POLICY_KEYS: Tuple[str, ...] = (
    "applicable_generations",
    "excluded_generations",
    "applicable_reasons",
    "excluded_reasons",
    "platform_exclusions",
)
ORIGINAL_GENERATION_VERIFICATION_KEYS: Tuple[str, ...] = (
    "generation",
    "verifier",
    "platform",
    "rejection_case",
    "observed_reason",
    "zero_write",
    "evidence_ref",
)
ORIGINAL_GENERATION_VERIFIER = "original-generation-verifier"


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
        return [(str(item.get("id")), all_phases) for item in generations if isinstance(item, dict)]
    if mode == "install":
        cases = fixture.get("install_cases") if isinstance(fixture.get("install_cases"), list) else []
        return [(str(item.get("id")), all_phases) for item in cases if isinstance(item, dict)]
    return []


def validate_card_fixture(fixture: Dict[str, Any]) -> List[str]:
    """Reuse the frozen SQR-235 structural contract (install matrix, rejection table, watermarks)."""
    problems: List[str] = []
    phases = fixture.get("phases") if isinstance(fixture.get("phases"), list) else []
    cases = fixture.get("install_cases") if isinstance(fixture.get("install_cases"), list) else []
    case_ids: List[str] = []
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
        if not isinstance(case.get("expected_changes"), list):
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} must freeze `expected_changes`")
        if not isinstance(case.get("expected_originals"), list) or not case["expected_originals"]:
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} must freeze preserved originals")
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
        if "shell_integration_requested" not in case or "expected_shell_integration_written" not in case:
            problems.append(
                f"[R-FIXTURE-CARD] install case {identifier!r} must separate requested from written shell integration"
            )
        elif case.get("approved") is False and case.get("expected_shell_integration_written") is not False:
            problems.append(f"[R-FIXTURE-CARD] rejected install case {identifier!r} must freeze zero shell-integration writes")
        if type(case.get("expected_exit_code")) is not int:
            problems.append(
                f"[R-FIXTURE-CARD] install case {identifier!r} must freeze an integer `expected_exit_code` "
                "(booleans excluded)"
            )
        elif case.get("expected_exit_code") != (0 if case.get("approved") else 3):
            problems.append(f"[R-FIXTURE-CARD] install case {identifier!r} has an inconsistent frozen exit code")

    rejection_cases = [
        str(item.get("case"))
        for item in (fixture.get("rejection_table") or [])
        if isinstance(item, dict)
    ]
    referenced = [
        str(case.get("rejection_case"))
        for case in cases
        if isinstance(case, dict) and isinstance(case.get("rejection_case"), str)
    ]
    missing = sorted(set(rejection_cases) - set(referenced))
    if missing:
        problems.append(f"[R-FIXTURE-CARD] rejection cases without an install attempt: {missing!r}")

    applicability = fixture.get("install_applicability")
    if not isinstance(applicability, list) or not applicability:
        problems.append("[R-FIXTURE-CARD] fixture `install_applicability` must be a non-empty list")
    else:
        required_pairs = set()
        for row in applicability:
            if not isinstance(row, dict):
                continue
            platform = row.get("platform")
            for mode in row.get("modes") or []:
                required_pairs.add((str(platform), str(mode)))
        covered = {
            (str(case.get("platform")), str(case.get("mode")))
            for case in cases
            if isinstance(case, dict)
        }
        missing_pairs = sorted(required_pairs - covered)
        if missing_pairs:
            problems.append(f"[R-FIXTURE-CARD] the install applicability matrix is not covered: {missing_pairs!r}")

    installers = fixture.get("installers")
    if not isinstance(installers, list) or not installers:
        problems.append("[R-FIXTURE-CARD] fixture `installers` must be a non-empty list")
    else:
        _installer_index, installer_problems = index_roster(
            installers, "fixture `installers`", "R-FIXTURE-CARD"
        )
        problems.extend(installer_problems)
        for installer in installers:
            if not isinstance(installer, dict):
                continue
            forwarding = installer.get("forwarding")
            if forwarding is not None and not isinstance(forwarding, dict):
                problems.append("[R-FIXTURE-CARD] `installers[].forwarding` must be an object or null")

    generations = fixture.get("generations")
    if not isinstance(generations, list) or not generations:
        problems.append("[R-FIXTURE-CARD] fixture `generations` must be a non-empty list")
    else:
        _generation_index, generation_problems = index_roster(
            generations, "fixture `generations`", "R-FIXTURE-CARD"
        )
        problems.extend(generation_problems)
        for generation in generations:
            if not isinstance(generation, dict):
                continue
            if generation.get("native_applicable") is True:
                watermarks = generation.get("security_watermarks")
                if not isinstance(watermarks, dict) or not watermarks:
                    problems.append(
                        f"[R-FIXTURE-CARD] native generation {generation.get('id')!r} must freeze security watermarks"
                    )

    problems.extend(validate_rejection_applicability(fixture))

    for mode in CARD_MODES:
        declared = sorted(fixture_subject_entries(fixture, mode))
        derived = sorted(derive_mode_subjects(fixture, mode))
        if declared != derived:
            problems.append(
                f"[R-FIXTURE-SUBJECTS] fixture `receipt_subjects[{mode!r}]` does not equal the roster-derived coverage"
            )
    if not phases:
        problems.append("[R-FIXTURE-CARD] fixture `phases` must be a non-empty list")
    return problems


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


def check_watermarks(
    report: Report,
    before: Any,
    after: Any,
    spec: Dict[str, Any],
    ctx: str,
) -> None:
    if not isinstance(before, dict) or not isinstance(after, dict):
        report.add(f"{ctx}: `before` and `after` must be objects", "R-WATERMARK-SCHEMA")
        return
    if not spec:
        report.add(f"{ctx}: the frozen generation declares no security watermarks", "R-WATERMARK-SCHEMA")
        return
    for name, values in (("before", before), ("after", after)):
        if sorted(values) != sorted(spec):
            report.add(
                f"{ctx}.{name}: the watermark map must cover exactly the frozen names {sorted(spec)!r}",
                "R-WATERMARK-SCHEMA",
            )
    for name in sorted(spec):
        entry = spec[name] if isinstance(spec.get(name), dict) else {}
        kind = entry.get("type")
        comparison = entry.get("comparison")
        if name not in before or name not in after:
            continue
        old, new = before[name], after[name]
        if kind == "boolean":
            if not isinstance(old, bool) or not isinstance(new, bool):
                report.add(f"{ctx}.{name}: the frozen watermark type is boolean", "R-WATERMARK-TYPE")
            elif old and not new:
                report.add(f"{ctx}.{name}: the security watermark regressed from true to false", "R-WATERMARK-REGRESSION")
        elif kind == "integer":
            if isinstance(old, bool) or isinstance(new, bool) or not isinstance(old, int) or not isinstance(new, int):
                report.add(f"{ctx}.{name}: the frozen watermark type is integer", "R-WATERMARK-TYPE")
            elif new < old:
                report.add(f"{ctx}.{name}: the security watermark regressed", "R-WATERMARK-REGRESSION")
        elif kind == "semver":
            old_version = semver_tuple(old)
            new_version = semver_tuple(new)
            if old_version is None or new_version is None:
                report.add(f"{ctx}.{name}: the frozen watermark type is a strict semantic version", "R-WATERMARK-TYPE")
            elif new_version < old_version:
                report.add(f"{ctx}.{name}: the security watermark regressed", "R-WATERMARK-REGRESSION")
        else:
            report.add(f"{ctx}.{name}: the frozen watermark type is unsupported", "R-WATERMARK-TYPE")
        if comparison != "non-decreasing":
            report.add(f"{ctx}.{name}: the frozen comparison semantics are unsupported", "R-WATERMARK-TYPE")


def evaluate_attempt(
    report: Report,
    attempt: Any,
    case: Dict[str, Any],
    fixture: Dict[str, Any],
    installers: Dict[str, Dict[str, Any]],
    generations: Dict[str, Dict[str, Any]],
    rejection_table: Dict[str, Dict[str, Any]],
    mode: str,
) -> None:
    ctx = f"attempt[{case.get('id')}]"
    report.closed(attempt, ctx, ATTEMPT_REQUIRED_KEYS, ATTEMPT_KEYS, "R-ATTEMPT-SCHEMA")
    if not isinstance(attempt, dict):
        return
    installer_id = case.get("installer")
    installer = installers.get(installer_id, {}) if isinstance(installer_id, str) else {}
    approved = bool(case.get("approved"))
    frozen_changes = [item for item in (case.get("expected_changes") or []) if isinstance(item, dict)]
    frozen_targets = [str(item.get("target")) for item in frozen_changes]
    frozen_originals = [item for item in (case.get("expected_originals") or []) if isinstance(item, dict)]

    if attempt.get("approved") is not approved:
        report.add(f"{ctx}: `approved` does not equal the frozen case value", "R-ATTEMPT-IDENTITY")
    if attempt.get("platform") != case.get("platform"):
        report.add(f"{ctx}: `platform` does not equal the frozen platform", "R-ATTEMPT-IDENTITY")
    generation_id = report.canonical(attempt, "generation", ctx, "R-ATTEMPT-GENERATION")
    generation = generations.get(generation_id)
    if generation is None:
        report.add(f"{ctx}: `generation` is not a frozen generation", "R-ATTEMPT-GENERATION")
        generation = {}
    expected_generations = case.get("expected_generations")
    if (
        not isinstance(expected_generations, list)
        or not expected_generations
        or not all(canonical_id(item) is not None for item in expected_generations)
    ):
        report.add(
            f"{ctx}: the frozen case must declare canonical `expected_generations`",
            "R-ATTEMPT-GENERATION",
        )
    elif generation_id not in expected_generations:
        report.add(
            f"{ctx}: `generation` is not one of the frozen expected generations "
            f"{sorted(str(item) for item in expected_generations)!r}",
            "R-ATTEMPT-GENERATION",
        )

    report.flag(attempt, "originals_exclusion_verified_before_execution", True, ctx, "R-ORIGINALS-EXCLUSION")

    # --- launch / process verification before any write -------------------- #
    launch = report.closed(
        attempt.get("launch_verification"), f"{ctx}.launch_verification", LAUNCH_KEYS, LAUNCH_KEYS, "R-LAUNCH-SCHEMA"
    )
    report.flag(launch, "verified_before_install", True, f"{ctx}.launch_verification", "R-LAUNCH-UNVERIFIED")
    report.flag(launch, "signature_verified_before_write", True, f"{ctx}.launch_verification", "R-LAUNCH-SIGNATURE")
    program = launch.get("program")
    if canonical_path(program) is None:
        report.add(f"{ctx}.launch_verification: `program` must be a canonical absolute path", "R-LAUNCH-SCHEMA")
    cwd = launch.get("cwd")
    if canonical_path(cwd) is None:
        report.add(f"{ctx}.launch_verification: `cwd` must be a canonical absolute path", "R-LAUNCH-SCHEMA")
    argv = report.string_list(launch, "argv", f"{ctx}.launch_verification", code="R-LAUNCH-ARGV")
    shell_opt_out = "--no-shell-integration" in argv
    if argv:
        if argv[0] != installer_id:
            report.add(f"{ctx}.launch_verification: argv[0] is not the frozen installer", "R-LAUNCH-ARGV")
        approved_switches = installer.get("approved_switches") if isinstance(installer.get("approved_switches"), list) else []
        for argument in argv[1:]:
            if argument not in approved_switches:
                report.add(f"{ctx}.launch_verification: an argument is not an approved switch", "R-LAUNCH-ARGV")
        if installer_id == "install.sh":
            requested = case.get("shell_integration_requested")
            if requested is False and not shell_opt_out:
                report.add(f"{ctx}.launch_verification: this case must pass --no-shell-integration", "R-LAUNCH-ARGV")
            if requested is True and shell_opt_out:
                report.add(
                    f"{ctx}.launch_verification: --no-shell-integration contradicts a frozen shell-integration request",
                    "R-LAUNCH-ARGV",
                )
        elif shell_opt_out:
            report.add(
                f"{ctx}.launch_verification: --no-shell-integration is not applicable to this installer",
                "R-LAUNCH-ARGV",
            )
    env = report.mapping(launch.get("env"), f"{ctx}.launch_verification.env", "R-LAUNCH-ENV")
    forbidden_env = fixture.get("forbidden_env_keys") if isinstance(fixture.get("forbidden_env_keys"), list) else []
    for key in sorted(env):
        if key in forbidden_env:
            report.add(f"{ctx}.launch_verification.env: a forbidden override is present", "R-LAUNCH-ENV")
        elif not isinstance(env[key], str):
            report.add(f"{ctx}.launch_verification.env: {key!r} must be a string", "R-LAUNCH-ENV")

    # --- upgrade-mode verification before a reinstall ----------------------- #
    upgrade = report.closed(
        attempt.get("upgrade_mode_check"),
        f"{ctx}.upgrade_mode_check",
        UPGRADE_MODE_KEYS,
        UPGRADE_MODE_KEYS,
        "R-UPGRADE-MODE-SCHEMA",
    )
    report.flag(upgrade, "verified", True, f"{ctx}.upgrade_mode_check", "R-UPGRADE-MODE-UNVERIFIED")
    report.string(upgrade, "original_mode", f"{ctx}.upgrade_mode_check", "R-UPGRADE-MODE-SCHEMA")
    reads = report.string_list(upgrade, "observed_reads", f"{ctx}.upgrade_mode_check", code="R-UPGRADE-MODE-READS")
    required_reads = fixture.get("required_upgrade_mode_reads") if isinstance(fixture.get("required_upgrade_mode_reads"), list) else []
    for required in required_reads:
        if required not in reads:
            report.add(
                f"{ctx}.upgrade_mode_check: an original-generation read was not observed",
                "R-UPGRADE-MODE-READS",
            )
    predicted = report.string_list(
        upgrade, "expected_writes", f"{ctx}.upgrade_mode_check", allow_empty=True, code="R-WRITE-RECONCILIATION"
    )
    for target in predicted:
        if canonical_path(target) is None:
            report.add(f"{ctx}.upgrade_mode_check: a predicted write is not a canonical path", "R-WRITE-RECONCILIATION")
    compare_multiset(
        report,
        sorted(frozen_targets),
        sorted(predicted),
        f"{ctx} predicted write set",
        "R-WRITE-RECONCILIATION",
        echo=False,
    )

    # --- protected change set ---------------------------------------------- #
    changes = report.sequence(attempt.get("protected_changes"), f"{ctx}.protected_changes", "R-CHANGE-SCHEMA")
    allowed_kinds = installer.get("protected_change_kinds") if isinstance(installer.get("protected_change_kinds"), list) else []
    observed_changes: List[Tuple[str, str, str, str]] = []
    observed_targets: List[str] = []
    seen_pairs: List[Tuple[str, str]] = []
    for index, change in enumerate(changes):
        change_ctx = f"{ctx}.protected_changes[{index}]"
        report.closed(change, change_ctx, CHANGE_KEYS, CHANGE_KEYS, "R-CHANGE-SCHEMA")
        if not isinstance(change, dict):
            continue
        kind = report.canonical(change, "kind", change_ctx, "R-CHANGE-SCHEMA")
        target = change.get("target")
        if canonical_path(target) is None:
            report.add(f"{change_ctx}: `target` must be a canonical absolute path", "R-CHANGE-SCHEMA")
            target = ""
        if not digest_ok(change.get("before")) or not digest_ok(change.get("after")):
            report.add(f"{change_ctx}: `before` and `after` must be sha256 digest references", "R-CHANGE-SCHEMA")
        if kind and kind not in allowed_kinds:
            report.add(f"{change_ctx}: the change kind is not an approved protected change kind", "R-CHANGE-KIND")
        pair = (kind, str(target))
        if pair in seen_pairs:
            report.add(f"{change_ctx}: the change identity is duplicated", "R-CHANGE-SCHEMA")
        seen_pairs.append(pair)
        observed_changes.append((kind, str(target), str(change.get("before")), str(change.get("after"))))
        observed_targets.append(str(target))
    expected_change_tuples = [
        (str(item.get("kind")), str(item.get("target")), str(item.get("before")), str(item.get("after")))
        for item in frozen_changes
    ]
    compare_multiset(
        report,
        sorted(expected_change_tuples),
        sorted(observed_changes),
        f"{ctx} approved protected change multiset",
        "R-CHANGE-MULTISET",
        echo=False,
    )

    # --- originals exclusion ------------------------------------------------ #
    originals = report.sequence(attempt.get("originals"), f"{ctx}.originals", "R-ORIGINAL-SCHEMA")
    if not originals:
        report.add(f"{ctx}.originals: at least one preserved original must be recorded", "R-ORIGINAL-SCHEMA")
    observed_originals: List[Tuple[str, str]] = []
    original_paths: List[str] = []
    for index, original in enumerate(originals):
        original_ctx = f"{ctx}.originals[{index}]"
        report.closed(original, original_ctx, ORIGINAL_KEYS, ORIGINAL_KEYS, "R-ORIGINAL-SCHEMA")
        if not isinstance(original, dict):
            continue
        path = original.get("path")
        if canonical_path(path) is None:
            report.add(f"{original_ctx}: `path` must be a canonical absolute path", "R-ORIGINAL-SCHEMA")
            path = ""
        before_digest = original.get("digest_before")
        after_digest = original.get("digest_after")
        if not digest_ok(before_digest) or not digest_ok(after_digest):
            report.add(f"{original_ctx}: digests must be sha256 references", "R-ORIGINAL-SCHEMA")
        report.flag(original, "excluded_from_writes", True, original_ctx, "R-ORIGINAL-EXCLUSION")
        if digest_ok(before_digest) and digest_ok(after_digest) and before_digest != after_digest:
            report.add(f"{original_ctx}: the preserved original digest changed", "R-ORIGINAL-CHANGED")
        if path in original_paths:
            report.add(f"{original_ctx}: the preserved original path is duplicated", "R-ORIGINAL-SCHEMA")
        original_paths.append(str(path))
        observed_originals.append((str(path), str(before_digest)))
        if path and path in observed_targets:
            report.add(f"{original_ctx}: a preserved original is also a change target", "R-ORIGINAL-DISJOINT")
    expected_original_tuples = [(str(item.get("path")), str(item.get("digest"))) for item in frozen_originals]
    compare_multiset(
        report,
        sorted(expected_original_tuples),
        sorted(observed_originals),
        f"{ctx} preserved original multiset",
        "R-ORIGINAL-MULTISET",
        echo=False,
    )

    # --- observed outcome --------------------------------------------------- #
    observed = report.closed(
        attempt.get("observed"), f"{ctx}.observed", OBSERVED_REQUIRED_KEYS, OBSERVED_KEYS, "R-OBSERVED-SCHEMA"
    )
    outcome = report.string(observed, "outcome", f"{ctx}.observed", "R-OBSERVED-OUTCOME")
    if outcome and outcome != case.get("expected_outcome"):
        report.add(f"{ctx}.observed: the outcome does not equal the frozen outcome", "R-OBSERVED-OUTCOME")
    exit_code = observed.get("exit_code")
    frozen_exit_code = case.get("expected_exit_code")
    if type(frozen_exit_code) is not int:
        report.add(
            f"{ctx}: the frozen exit code must be an integer (booleans excluded)",
            "R-OBSERVED-EXIT-CODE",
        )
    elif type(exit_code) is not int:
        report.add(
            f"{ctx}.observed: `exit_code` must be an integer (booleans excluded), got "
            f"{type(exit_code).__name__}",
            "R-OBSERVED-EXIT-CODE",
        )
    elif exit_code != frozen_exit_code:
        report.add(
            f"{ctx}.observed: the exit code does not equal the frozen exit code {frozen_exit_code!r}",
            "R-OBSERVED-EXIT-CODE",
        )
    output = observed.get("output")
    if not isinstance(output, str):
        report.add(f"{ctx}.observed: `output` must be a string (the real process output)", "R-OBSERVED-SCHEMA")
        output = ""
    writes = report.string_list(observed, "writes", f"{ctx}.observed", allow_empty=True, code="R-WRITE-RECONCILIATION")
    for target in writes:
        if canonical_path(target) is None:
            report.add(f"{ctx}.observed: a recorded write is not a canonical path", "R-WRITE-RECONCILIATION")
        if target in original_paths:
            report.add(f"{ctx}.observed: a recorded write touches a preserved original", "R-ORIGINAL-DISJOINT")
    compare_multiset(
        report,
        sorted(frozen_targets),
        sorted(writes),
        f"{ctx} observed write set",
        "R-WRITE-RECONCILIATION",
        echo=False,
    )
    compare_multiset(
        report,
        sorted(predicted),
        sorted(writes),
        f"{ctx} predicted versus observed writes",
        "R-WRITE-RECONCILIATION",
        echo=False,
    )
    touched = report.string_list(
        observed, "originals_touched", f"{ctx}.observed", allow_empty=True, code="R-ORIGINAL-DISJOINT"
    )
    if touched:
        report.add(f"{ctx}.observed: originals were touched; the originals must stay excluded", "R-ORIGINAL-DISJOINT")
    report.flag(
        observed,
        "config_store_touched",
        bool(case.get("config_store_touched_allowed")),
        f"{ctx}.observed",
        "R-CONFIG-STORE",
    )
    report.flag(
        observed,
        "shell_integration_written",
        bool(case.get("expected_shell_integration_written")),
        f"{ctx}.observed",
        "R-SHELL-INTEGRATION",
    )
    # Both directions of the opt-out switch must agree with the frozen request and the
    # observed shell-integration writes.
    if shell_opt_out and (
        case.get("expected_shell_integration_written") is True
        or observed.get("shell_integration_written") is True
    ):
        report.add(
            f"{ctx}.observed: the invocation opted out of shell integration while shell-integration writes are "
            "reported; the switch and the observed writes must agree",
            "R-SHELL-INTEGRATION",
        )

    # --- Windows forwarding ------------------------------------------------- #
    forwarding_frozen = installer.get("forwarding") if isinstance(installer.get("forwarding"), dict) else None
    if case.get("windows_forwarding") is True:
        forwarding = report.closed(
            attempt.get("windows_forwarding"),
            f"{ctx}.windows_forwarding",
            FORWARDING_KEYS,
            FORWARDING_KEYS,
            "R-FORWARDING-SCHEMA",
        )
        if forwarding_frozen is None:
            report.add(f"{ctx}: the frozen installer declares no forwarding contract", "R-FORWARDING-SCHEMA")
        else:
            authorized_dirs = [str(item) for item in (forwarding_frozen.get("authorized_dirs") or [])]
            expected_resolved = str(forwarding_frozen.get("expected_resolved_dir"))
            expected_files = [str(item) for item in (forwarding_frozen.get("expected_files") or [])]
            max_retries = forwarding_frozen.get("max_retries")
            candidate_dirs = report.string_list(
                forwarding, "candidate_dirs", f"{ctx}.windows_forwarding", code="R-FORWARDING-CANDIDATES"
            )
            for directory in candidate_dirs:
                if canonical_path(directory) is None:
                    report.add(
                        f"{ctx}.windows_forwarding: a candidate directory is not a canonical path",
                        "R-FORWARDING-CANDIDATES",
                    )
            if len(set(candidate_dirs)) != len(candidate_dirs):
                report.add(f"{ctx}.windows_forwarding: candidate directories are not unique", "R-FORWARDING-CANDIDATES")
            compare_multiset(
                report,
                sorted(authorized_dirs),
                sorted(candidate_dirs),
                f"{ctx} authorized forwarding candidate directories",
                "R-FORWARDING-CANDIDATES",
                echo=False,
            )
            resolved = forwarding.get("resolved_dir")
            if canonical_path(resolved) is None:
                report.add(f"{ctx}.windows_forwarding: `resolved_dir` must be a canonical path", "R-FORWARDING-RESOLUTION")
            elif resolved != expected_resolved:
                report.add(
                    f"{ctx}.windows_forwarding: `resolved_dir` does not equal the frozen authorized destination",
                    "R-FORWARDING-RESOLUTION",
                )
            report.evidence(forwarding, "resolution_evidence", f"{ctx}.windows_forwarding", "R-FORWARDING-RESOLUTION")
            report.flag(forwarding, "original_target_verified", True, f"{ctx}.windows_forwarding", "R-FORWARDING-RESOLUTION")
            report.integer(
                forwarding,
                "retry_count",
                f"{ctx}.windows_forwarding",
                minimum=0,
                maximum=max_retries if isinstance(max_retries, int) else None,
                code="R-FORWARDING-RETRY",
            )
            forwarding_writes = report.string_list(
                forwarding, "writes", f"{ctx}.windows_forwarding", allow_empty=True, code="R-FORWARDING-FILES"
            )
            expected_forwarding_writes = [f"{expected_resolved}/{name}" for name in expected_files]
            for target in forwarding_writes:
                if not path_within(target, expected_resolved):
                    report.add(
                        f"{ctx}.windows_forwarding: a forwarding write is outside the authorized destination",
                        "R-FORWARDING-CONTAINMENT",
                    )
            if approved:
                compare_multiset(
                    report,
                    sorted(expected_forwarding_writes),
                    sorted(forwarding_writes),
                    f"{ctx} forwarding file coverage",
                    "R-FORWARDING-FILES",
                    echo=False,
                )
            elif forwarding_writes:
                report.add(
                    f"{ctx}.windows_forwarding: a rejected attempt must not write into the candidate directories",
                    "R-FORWARDING-FILES",
                )
    elif attempt.get("windows_forwarding") is not None:
        report.add(f"{ctx}: `windows_forwarding` is only allowed for a forwarding install case", "R-FORWARDING-SCHEMA")

    # --- frozen rejection table -------------------------------------------- #
    rejection_case = case.get("rejection_case")
    if isinstance(rejection_case, str):
        rule = rejection_table.get(rejection_case)
        if rule is None:
            report.add(f"{ctx}: the frozen rejection case is missing from the rejection table", "R-REJECTION-RULE")
        else:
            lowered = output.lower()
            for needle in rule.get("must_include") or []:
                if isinstance(needle, str) and needle.lower() not in lowered:
                    report.add(
                        f"{ctx}.observed: the output does not mention the frozen reason {needle!r}",
                        "R-REJECTION-REASON",
                    )
            for needle in rule.get("must_not_include") or []:
                if isinstance(needle, str) and needle.lower() in lowered:
                    report.add(
                        f"{ctx}.observed: the output repeats forbidden stale advice {needle!r}",
                        "R-REJECTION-STALE-ADVICE",
                    )
            if rule.get("zero_write") is True:
                if writes:
                    report.add(f"{ctx}.observed: a rejected attempt wrote; zero writes are required", "R-REJECTION-ZERO-WRITE")
                if changes:
                    report.add(
                        f"{ctx}.observed: a rejected attempt recorded protected changes; the set must be empty",
                        "R-REJECTION-ZERO-WRITE",
                    )
                if observed.get("shell_integration_written") is not False:
                    report.add(
                        f"{ctx}.observed: a rejected attempt must report shell_integration_written=false",
                        "R-REJECTION-ZERO-WRITE",
                    )
                if observed.get("config_store_touched") is not False:
                    report.add(
                        f"{ctx}.observed: a rejected attempt must report config_store_touched=false",
                        "R-REJECTION-ZERO-WRITE",
                    )
                if touched:
                    report.add(f"{ctx}.observed: a rejected attempt touched originals", "R-REJECTION-ZERO-WRITE")
    elif not approved:
        report.add(f"{ctx}: a rejected frozen case must name its `rejection_case`", "R-REJECTION-RULE")

    if mode == "active":
        script_path = report.string(observed, "script_path", f"{ctx}.observed", "R-ACTIVE-SCRIPT")
        suspended = fixture.get("suspended_scripts") if isinstance(fixture.get("suspended_scripts"), list) else []
        if script_path and script_path in suspended:
            report.add(f"{ctx}.observed: a suspended legacy script was invoked", "R-ACTIVE-SCRIPT")
        if script_path and script_path != installer_id:
            report.add(f"{ctx}.observed: script_path does not equal the frozen installer", "R-ACTIVE-SCRIPT")

    watermarks = report.closed(
        attempt.get("security_watermarks"),
        f"{ctx}.security_watermarks",
        SECURITY_WATERMARK_KEYS,
        SECURITY_WATERMARK_KEYS,
        "R-WATERMARK-SCHEMA",
    )
    spec = generation.get("security_watermarks") if isinstance(generation.get("security_watermarks"), dict) else {}
    check_watermarks(report, watermarks.get("before"), watermarks.get("after"), spec, f"{ctx}.security_watermarks")

    secrets: List[str] = []
    scan_secrets(attempt, ctx, secrets, "R-ATTEMPT-SECRET")
    report.extend(secrets)


def evaluate_install(report: Report, fixture: Dict[str, Any], plan: Dict[str, Any], mode: str) -> None:
    cases, case_problems = index_roster(
        fixture.get("install_cases") if isinstance(fixture.get("install_cases"), list) else [],
        "fixture `install_cases`",
        "R-FIXTURE-CARD",
    )
    if not cases:
        report.add("fixture: `install_cases` must be a non-empty list of objects with string ids", "R-FIXTURE-CARD")
    for problem in case_problems:
        add_problems(report, [problem], "R-FIXTURE-CARD")
    installers, installer_problems = index_roster(
        fixture.get("installers") if isinstance(fixture.get("installers"), list) else [],
        "fixture `installers`",
        "R-FIXTURE-CARD",
    )
    for problem in installer_problems:
        add_problems(report, [problem], "R-FIXTURE-CARD")
    generations, generation_problems = index_roster(
        fixture.get("generations") if isinstance(fixture.get("generations"), list) else [],
        "fixture `generations`",
        "R-FIXTURE-CARD",
    )
    for problem in generation_problems:
        add_problems(report, [problem], "R-FIXTURE-CARD")
    rejection_table, rejection_problems = index_roster(
        fixture.get("rejection_table") if isinstance(fixture.get("rejection_table"), list) else [],
        "fixture `rejection_table`",
        "R-FIXTURE-CARD",
        id_field="case",
    )
    for problem in rejection_problems:
        add_problems(report, [problem], "R-FIXTURE-CARD")
    applicability_rows = [
        item
        for item in (fixture.get("rejection_applicability") if isinstance(fixture.get("rejection_applicability"), list) else [])
        if isinstance(item, dict)
    ]

    section = report.mapping(plan.get("sqr235"), "plan.sqr235", "R-PLAN-SECTION")
    install = report.mapping(section.get("install"), "plan.sqr235.install", "R-PLAN-SECTION")
    attempts = report.sequence(install.get("attempts"), "plan.sqr235.install.attempts", "R-ATTEMPT-COVERAGE")

    expected_case_ids = sorted(case_id for case_id, case in cases.items() if case.get("mode") == mode)
    observed_case_ids: List[str] = []
    observed_all: List[str] = []
    observed_rejection_rows: List[Tuple[str, str, str, str]] = []
    for index, attempt in enumerate(attempts):
        ctx = f"plan.sqr235.install.attempts[{index}]"
        if not isinstance(attempt, dict):
            report.add(f"{ctx}: must be an object", "R-ATTEMPT-SCHEMA")
            continue
        case_id = attempt.get("case")
        if not isinstance(case_id, str) or case_id not in cases:
            report.add(f"{ctx}: the case is not a frozen install case", "R-ATTEMPT-COVERAGE")
            continue
        observed_all.append(case_id)
        case = cases[case_id]
        if case.get("approved") is False and isinstance(case.get("rejection_case"), str):
            observed_rejection_rows.append(
                (
                    str(attempt.get("generation")),
                    str(case.get("installer")),
                    str(case.get("platform")),
                    str(case.get("rejection_case")),
                )
            )
        if case.get("mode") != mode:
            continue
        observed_case_ids.append(case_id)
        evaluate_attempt(report, attempt, case, fixture, installers, generations, rejection_table, mode)
    compare_multiset(
        report,
        expected_case_ids,
        sorted(observed_case_ids),
        f"{mode} install case coverage",
        "R-ATTEMPT-COVERAGE",
    )
    compare_multiset(
        report,
        sorted(cases),
        sorted(observed_all),
        "complete install attempt coverage",
        "R-ATTEMPT-COVERAGE",
    )

    # --- frozen (generation, component, platform, rejection_case) applicability ----- #
    expected_installer_rows = sorted(
        (
            str(row.get("generation")),
            str(row.get("component")),
            str(row.get("platform")),
            str(row.get("rejection_case")),
        )
        for row in applicability_rows
        if str(row.get("component")) in installers
    )
    compare_multiset(
        report,
        expected_installer_rows,
        sorted(observed_rejection_rows),
        "installer rejection applicability",
        "R-REJECTION-APPLICABILITY",
    )

    verifications = report.sequence(
        install.get("original_generation_verifications"),
        "plan.sqr235.install.original_generation_verifications",
        "R-ORIGINAL-GENERATION-SCHEMA",
    )
    observed_verifier_rows: List[Tuple[str, str, str, str]] = []
    for index, record in enumerate(verifications):
        ctx = f"plan.sqr235.install.original_generation_verifications[{index}]"
        report.closed(
            record,
            ctx,
            ORIGINAL_GENERATION_VERIFICATION_KEYS,
            ORIGINAL_GENERATION_VERIFICATION_KEYS,
            "R-ORIGINAL-GENERATION-SCHEMA",
        )
        if not isinstance(record, dict):
            continue
        generation_id = report.canonical(record, "generation", ctx, "R-ORIGINAL-GENERATION-SCHEMA")
        verifier_id = report.canonical(record, "verifier", ctx, "R-ORIGINAL-GENERATION-SCHEMA")
        platform = report.canonical(record, "platform", ctx, "R-ORIGINAL-GENERATION-SCHEMA")
        rejection_case = report.canonical(record, "rejection_case", ctx, "R-ORIGINAL-GENERATION-SCHEMA")
        if verifier_id and verifier_id != ORIGINAL_GENERATION_VERIFIER:
            report.add(
                f"{ctx}: `verifier` must be the frozen original-generation verifier "
                f"{ORIGINAL_GENERATION_VERIFIER!r}",
                "R-ORIGINAL-GENERATION-SCHEMA",
            )
        observed_verifier_rows.append((generation_id, verifier_id, platform, rejection_case))
        reason = report.string(record, "observed_reason", ctx, "R-ORIGINAL-GENERATION-SCHEMA")
        rule = rejection_table.get(rejection_case)
        if rule is None:
            report.add(f"{ctx}: the rejection case is not a frozen rejection case", "R-REJECTION-APPLICABILITY")
        else:
            lowered = reason.lower()
            for needle in rule.get("must_include") or []:
                if isinstance(needle, str) and needle.lower() not in lowered:
                    report.add(
                        f"{ctx}: the observed reason does not mention the frozen reason {needle!r}",
                        "R-REJECTION-REASON",
                    )
            for needle in rule.get("must_not_include") or []:
                if isinstance(needle, str) and needle.lower() in lowered:
                    report.add(
                        f"{ctx}: the observed reason repeats forbidden stale advice {needle!r}",
                        "R-REJECTION-STALE-ADVICE",
                    )
        if record.get("zero_write") is not True:
            report.add(
                f"{ctx}: `zero_write` must be exactly true for a frozen rejection observation",
                "R-REJECTION-ZERO-WRITE",
            )
        report.evidence(record, "evidence_ref", ctx, "R-ORIGINAL-GENERATION-SCHEMA")
    expected_verifier_rows = sorted(
        (
            str(row.get("generation")),
            str(row.get("component")),
            str(row.get("platform")),
            str(row.get("rejection_case")),
        )
        for row in applicability_rows
        if str(row.get("component")) == ORIGINAL_GENERATION_VERIFIER
    )
    compare_multiset(
        report,
        expected_verifier_rows,
        sorted(observed_verifier_rows),
        "original-generation verifier rejection applicability",
        "R-REJECTION-APPLICABILITY",
    )

    report.metrics["attempts"] = len(attempts)
    report.metrics["original_generation_verifications"] = len(verifications)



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
    report = Report(CARD, f"install:{mode}")
    if not own_card_declared(report, plan):
        return report
    receipts_ok, credentials_ok, parsed = complete_plan_gate(report, plan, card_fixtures, policy_fixture, live)
    fixture = card_fixtures.get(CARD)
    if fixture is None:
        report.add("the frozen SQR-235 fixture could not be loaded (fail closed)", "R-FIXTURE-MISSING")
        return report
    add_problems(report, validate_card_fixture(fixture), "R-FIXTURE-CARD")
    add_problems(report, validate_receipt_fixture_mode_sets(fixture, CARD, policy_fixture), "R-FIXTURE-MODES")
    evaluate_install(report, fixture, plan, mode)
    report.metrics["phase"] = parsed["phase"]
    report.metrics["credentials_ok"] = credentials_ok
    report.metrics["receipts_ok"] = receipts_ok
    report.metrics["acceptance"] = "live-acceptance" if live else "offline-replay"
    return report


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="sqr235_install.py",
        description="Verify signed-install process verification and protected change sets (SQR-235).",
    )
    parser.add_argument("--manual", action="store_true", help="manual in-place swap attempts on the original machine")
    parser.add_argument("--active", action="store_true", help="script-install groups (reuses the manual contract)")
    parser.add_argument("--offline-replay", dest="offline_replay", action="store_true", help="synthetic offline replay (never a release acceptance verdict)")
    parser.add_argument("--live-acceptance", dest="live_acceptance", action="store_true", help="live release acceptance; fails closed without authenticated provenance")
    parser.add_argument("--plan", help="trust plan JSON (libra-sqr-trust-plan/1); '-' reads stdin")
    parser.add_argument("--fixture", default=str(DEFAULT_FIXTURE))
    parser.add_argument("--json", action="store_true")
    return parser


def run(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    modes = [mode for mode, selected in (("manual", args.manual), ("active", args.active)) if selected]
    if not modes:
        print("usage error: choose --manual and/or --active", file=sys.stderr)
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
