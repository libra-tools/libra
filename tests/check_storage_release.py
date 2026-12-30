#!/usr/bin/env python3
"""SQR-74 release guard: block build-capability drift before the first public upload.

This module is the *public guard* that every public exit of the release
pipeline must run before it uploads anything (SQR-74 / plan-20261227).  It is
read-only with respect to the repository and the network: the only file it
ever writes is the receipt file named by ``--receipt-out``.

Two admission modes, never interchangeable
------------------------------------------
``--mode production`` (the default)
    Fail-closed public admission.  It requires three **independently supplied**
    inputs that are *not* part of the candidate evidence:

    * ``--approval-manifest FILE`` -- a controller-issued manifest that pins the
      release identity (tag / tree / attempt / phase / attempt start), the
      backend revision, the approved artifact digests and sizes, the approved
      installer digests, the permit scope, the authoritative publication waves
      and the managed inventory identity, digest and host count;
    * ``--managed-gap FILE`` -- the authenticated installed-base roster;
    * ``--controller-approval FILE`` -- the *external protected* controller
      approval reference that binds the manifest digest, the roster digest, the
      expected host count, the authoritative attempt window, the authoritative
      completed publications, the profile-qualification prerequisite receipts,
      the approved per-scope dependency closures, the canonical digest of the
      accepted handover receipt set and the per-piece installer GO decisions.
      Because this guard cannot perform the release-day signature verification
      itself (deferred to ``DEP-SQR-*``), the reference must additionally be
      attested out of band by the protected environment through **both**
      ``SQR74_CONTROLLER_APPROVAL_REF`` *and*
      ``SQR74_CONTROLLER_APPROVAL_DIGEST`` (the external, lowercase 64-hex
      SHA-256 of the canonical JSON of the approval document).  The reference
      alone never authenticates the approval's *contents*: production admission
      fails closed when either variable is missing, malformed, or when
      ``canonical_sha256(controller_approval) != SQR74_CONTROLLER_APPROVAL_DIGEST``.
      The external digest binding completes the local trust-anchor contract;
      real cryptographic signature verification stays deferred to ``DEP-SQR-*``.

    The checked-in replay fixtures are refused by *content* (``replay_only`` /
    ``synthetic`` markers) and by the frozen
    :data:`CHECKED_IN_SAMPLE_ROSTER_DIGEST`, so relocating a sample file -- or
    making it unreadable -- cannot turn it into a production input.  ``--now``
    is refused in production: every expiry is evaluated against the trusted
    system UTC clock, and both an expired and a future-issued input are rejected.

``--mode replay``
    Deterministic fixture replay used by the second gate.  It loads the frozen
    replay manifest and roster from the owned fixtures, and every verdict it
    produces carries ``admission: "synthetic-replay"``,
    ``production_authorized: false`` and an empty ``authorized_public_uploads``.
    A replay verdict can never be mistaken for a production authorization.
    ``--now`` and ``SQR74_NOW`` are only accepted here (and in the isolated
    ``--synthetic-handover`` test mode).

Modes
-----
``--gate --bundle FILE``
    Evaluate one approval bundle against the frozen SQR-74 policy and report,
    per public exit, whether the exit may upload.  The evaluation is
    all-or-nothing: a single finding anywhere in the round rejects **every**
    exit, so ``public_uploads`` is either the full set of requested,
    not-yet-public exits or ``0``.  Only *requested* and *unpublished* exits can
    ever be approved.

``--release-profiles [--negative-control] [--require-wiring]``
    Audit the real ``.github/workflows/release.yml`` through the frozen recipe
    contract (``tests/release_recipe_contract.py``), check that the enabled
    phase recipe is exactly the contract's frozen two-channel recipe, that every
    enabled feature exists in ``Cargo.toml``, that the guard's four platforms
    are the workflow's four matrix legs, that the artifact version and the
    dependency closure observed in the repository are self-consistent, and --
    with ``--require-wiring`` -- that every public exit runs an *executable*,
    failure-propagating guard step before its first upload.  ``--negative-control``
    additionally drives every phase with deliberately deviating samples (asserting the exact
    expected finding codes) and drives the **complete public gate** across all
    eight platform/channel combinations.

    ``--profile-evidence FILE`` is repeatable and is routed by its own declared
    scope, while the *required* scope is selected independently through
    ``--profile-scope PHASE/CHANNEL/PLATFORM`` (all eight enabled combinations by
    default).  ``--approved-closure FILE`` supplies the controller-approved
    dependency closure per scope, but it is only accepted when it is bound to the
    digest-pinned ``controller_approval["approved_profile_closures"]``; the
    evidence closure must equal it exactly.  ``--require-profile-evidence`` makes
    the complete evidence, ``--approval-manifest`` and ``--controller-approval``
    mandatory, validates the manifest and the controller approval in full, and
    (in production) requires ``SQR74_CONTROLLER_APPROVAL_DIGEST``.  A
    caller-selected ``--now`` / ``SQR74_NOW`` is refused there, **even when
    ``--negative-control`` is also passed**: deterministic negative-control
    execution is mutually exclusive with strict production evidence, so the
    synthetic control clock can never govern real production freshness.

``--verify-handover [-- CMD...]``
    Verify the upgrade signature-vector handover against a pinned backend
    checkout, run the *approved* comparison command, consume the per-comparison
    evidence the command emits (proving each named comparison ran exactly once,
    was not skipped and was not filtered) and emit exactly one ``transition``
    and one ``channel`` receipt.  ``--mode replay`` **always** marks the emitted
    receipts ``synthetic``; ``--mode production`` runs the complete controller
    admission checks -- including ``SQR74_CONTROLLER_APPROVAL_DIGEST`` and
    ``require_trusted_clock()`` -- and compares the local client *and* backend
    fixture digests with the admitted manifest's approved values **before** the
    comparison is allowed to run, so a matching client/backend pair that is not
    the controller-approved fixture revision never produces receipts.

``--check-handover-receipts FILE``
    Re-verify an emitted receipt set with the same strict validator.  The
    required backend revision is derived from the admitted
    ``manifest["backend"]["cf_sha"]``; **every** configured revision (the
    command line *and* the environment) is validated independently, so a
    matching one can never mask a disagreeing one.  A mismatching or malformed
    top-level receipt-set attempt and a contradictory receipt-set classification
    are both refused, exactly as the public ``_handover_findings()`` path
    refuses them.  In production the accepted receipt set must additionally
    match the controller-bound ``handover_receipt_set_digest``.

``--installer-cases``
    Drive the shared-installer failure matrix as a *stateful* two-version,
    two-script sequence with real isolated file reads, captured publication
    attempts, a mixed-state transition and individual receipt removal.

``--verify-objects --bundle FILE --object-dir DIR [--channel C] [--expect-tag T]``
    Cold-fetch cross-check used by ``tests/harness/release_cdn_gate.sh``: the
    bytes actually fetched from the public CDN must equal the approved digests
    of the same round, and the round itself must still evaluate cleanly.  The
    final verdict is computed *after* every object and tag check; any finding
    zeroes the upload count and binds the digest to the channel, the tag, the
    observed object results and the findings.  Authorization is *channel
    scoped*: an exit is only reported (and only authorized) when the bytes of
    its own channel were verified by this operation, so a stable-only fetch can
    never report or authorize a beta upload.

Exit codes: 0 = ok, 2 = usage error, 3 = rejected (fail closed), 4 = input
error (missing / unreadable / malformed input).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
# Never leave a __pycache__ entry behind in the repository when this guard is
# imported (the release pipeline runs it from a read-only checkout).
sys.dont_write_bytecode = True
if not __debug__:
    # Refuse optimized execution: ``-O`` / ``-OO`` strip every ``assert`` from
    # the frozen contract module this guard delegates to, so an optimized run
    # could report a clean admission without enforcing anything.
    sys.stderr.write(
        "REFUSED: tests/check_storage_release.py must not run under optimized Python (-O/-OO); "
        "the frozen release contract's assertions are stripped and any reported admission would be meaningless.\n"
    )
    raise SystemExit(97)
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import release_recipe_contract as contract  # noqa: E402

EXIT_OK, EXIT_USAGE, EXIT_REJECTED, EXIT_INPUT = 0, 2, 3, 4

SCHEMA_BUNDLE = "sqr74-approval-bundle/2"
SCHEMA_MANIFEST = "sqr74-approval-manifest/2"
SCHEMA_CONTROLLER_APPROVAL = "sqr74-controller-approval/1"
SCHEMA_GO_CASES = "sqr74-go-cases/2"
SCHEMA_MANAGED_GAP = "sqr74-managed-gap/2"
SCHEMA_VERDICT = "sqr74-gate-verdict/2"
SCHEMA_HANDOVER_RECEIPTS = "sqr74-handover-receipts/2"
SCHEMA_PROFILE_EVIDENCE = "sqr74-profile-evidence/2"
SCHEMA_APPROVED_CLOSURE = "sqr74-approved-closure/1"
SCHEMA_REPORT = "sqr74-guard-report/2"

POLICY_GENERATION = "sqr74-policy-1"

#: The only controller identity and key ids a production manifest may carry.
CONTROLLER_ID = "sqr74-release-controller"
CONTROLLER_KEY_IDS = ("sqr74-controller-key-1",)

#: The environment variable the *protected release environment* must set to
#: attest, out of band, that it verified the controller approval reference.
#: Candidate-supplied data can never set this: it lives outside the bundle, the
#: manifest and the roster, and a receipt without a matching attestation is
#: refused.  Real signature verification stays a release-day controller duty
#: (DEP-SQR-*); this guard refuses anything it cannot tie to that attestation.
CONTROLLER_ATTESTATION_ENV = "SQR74_CONTROLLER_APPROVAL_REF"

#: The environment variable the *protected release environment* must set to
#: the canonical SHA-256 digest (64 lowercase hex) of the exact controller
#: approval document it verified.  ``SQR74_CONTROLLER_APPROVAL_REF`` alone only
#: names *which* approval is claimed; it never authenticates the approval's
#: contents, so a candidate can otherwise re-serialise a different manifest /
#: roster / publication ledger under an unchanged reference.  The external
#: digest closes that hole: production admission requires
#: ``canonical_sha256(controller_approval) == SQR74_CONTROLLER_APPROVAL_DIGEST``.
#: Real signature verification stays a release-day controller duty
#: (``DEP-SQR-*``); this digest binding completes the local trust anchor.
CONTROLLER_DIGEST_ENV = "SQR74_CONTROLLER_APPROVAL_DIGEST"

#: Keys of one authoritative completed-publication record inside the
#: digest-pinned controller approval.  A candidate bundle can never establish
#: completion; only these controller-bound records can.
COMPLETED_PUBLICATION_KEYS = (
    "exit",
    "release_tag",
    "tree_sha",
    "attempt",
    "artifact_digest",
    "completed_at",
)

#: Keys of one profile-qualification prerequisite receipt inside the
#: digest-pinned controller approval.
PROFILE_QUALIFICATION_KEYS = (
    "scope",
    "release_tag",
    "tree_sha",
    "attempt",
    "evidence_digest",
    "qualified_at",
)

#: Keys of the empty-inventory policy.  It lives *only* inside the
#: digest-pinned controller approval; a manifest-local copy is refused.
EMPTY_INVENTORY_POLICY_KEYS = (
    "authorized",
    "authorizer",
    "reason",
    "policy_generation",
    "inventory_id",
    "roster_generation",
    "expires_at",
)

#: Keys of one authoritative **per-piece installer GO decision** inside the
#: digest-pinned controller approval.  A candidate bundle can never establish
#: which installer script a GO was issued for, which artifact digest it
#: approves, which permit / attempt it belongs to, when it expires or whether it
#: has been withdrawn: every one of those fields is bound here instead.
INSTALLER_GO_DECISION_KEYS = (
    "piece",
    "version",
    "artifact_digest",
    "permit_id",
    "approval_id",
    "attempt",
    "expires_at",
    "withdrawn",
    "receipt_categories",
)

#: The frozen canonical content digest (ignoring the ``replay_only`` marker) of
#: the checked-in demonstration roster ``tests/fixtures/sqr74_managed_gap.json``.
#:
#: Production admission refuses any roster whose content digest equals this
#: value, so relabelling the sample can never qualify it as the authenticated
#: SQR-169 installed base.  The constant is **frozen in the guard policy**
#: rather than recomputed from the fixture at run time: a partial checkout, a
#: packaging omission or an unreadable fixture must never silently disable a
#: mandatory production provenance check.  ``tests/test_check_storage_release.py``
#: asserts that the checked-in fixture still digests to exactly this value.
CHECKED_IN_SAMPLE_ROSTER_DIGEST = "44f04d24d8acb3a5e52e7c456d944fecd5ab7da4eb117dede453186b1bcbf139"

#: The only executing shells a wired guard step may run under.  An omitted
#: ``shell:`` (step-level and job-level) inherits the runner default and is
#: accepted; any other value -- in particular a non-executing one such as
#: ``echo {0}`` -- can print the generated script location and return success
#: without ever evaluating the guard, so it is refused.
GUARD_APPROVED_SHELLS = ("bash", "sh", "pwsh")

#: The exact script paths a wired guard command may invoke.  ``endswith`` is
#: never enough: ``other/tests/check_storage_release.py`` would satisfy it.
GUARD_APPROVED_SCRIPT_PATHS = ("tests/check_storage_release.py", "./tests/check_storage_release.py")

#: The verification methods a controller approval reference may name.  The
#: guard cannot perform the cryptography itself (deferred to DEP-SQR-*), so it
#: only accepts a reference that the protected environment attests to.
CONTROLLER_VERIFICATION_METHODS = (
    "external-controller-signature",
    "controller-attested-receipt",
)

GO_CASES_FIXTURE = HERE / "fixtures" / "sqr74_go_cases.json"
MANAGED_GAP_FIXTURE = HERE / "fixtures" / "sqr74_managed_gap.json"
FIXTURES_DIR = HERE / "fixtures"

# --------------------------------------------------------------------------- #
# Frozen policy
# --------------------------------------------------------------------------- #

#: The four release platforms and the Rust target each one must be built for.
#: Cross-checked against the frozen workflow matrix in ``--release-profiles``.
PLATFORMS = {
    "linux-amd64": "x86_64-unknown-linux-gnu",
    "linux-arm64": "aarch64-unknown-linux-gnu",
    "darwin-arm64": "aarch64-apple-darwin",
    "windows-amd64": "x86_64-pc-windows-msvc",
}

CHANNELS = ("stable", "beta")

#: Features that may never appear in a released binary, whatever the phase.
FORBIDDEN_FEATURES = ("test-upgrade", "test-bridge-hooks", "test-live-ai", "test-live-cloud", "test-live-agent")

#: Every feature name any phase sample may legitimately mention.  A build that
#: names something outside this universe is an unknown feature, not an extra
#: approved one, and is reported separately.
FEATURE_UNIVERSE = (
    "storage-sqlite",
    "storage-redb",
    "storage-queue",
    "stable-channel",
    "redb-default",
    "gui",
    "keyring",
    "fastcdc",
    "worktree-fuse",
    "otlp",
    "subagent-scaffold",
)

#: Phase table.  Only ``bridge`` is enabled today; the remaining phases are
#: pre-verification samples whose recipes MUST be re-frozen by their owning
#: card before the phase can be enabled (see ``--release-profiles``).
PHASES = {
    "bridge": {
        "status": "enabled",
        "owner": "SQR-74",
        "note": "current frozen recipe; must equal release_recipe_contract.CHANNELS",
        "recipes": {
            "stable": ["storage-sqlite", "keyring"],
            "beta": ["storage-sqlite", "storage-redb", "storage-queue", "keyring"],
        },
    },
    "switch-default": {
        "status": "pre-verification",
        "owner": "SQR-43",
        "note": "plan-20261227 four-configuration table; re-freeze before enabling",
        "recipes": {
            "stable": [
                "storage-sqlite",
                "storage-redb",
                "storage-queue",
                "stable-channel",
                "redb-default",
                "gui",
                "keyring",
            ],
            "beta": ["storage-sqlite", "storage-redb", "storage-queue", "gui", "keyring"],
        },
    },
    "forbid-create": {
        "status": "pre-verification",
        "owner": "SQR-43",
        "note": "creation-forbidding phase; recipe derived from switch-default, re-freeze before enabling",
        "recipes": {
            "stable": [
                "storage-sqlite",
                "storage-redb",
                "storage-queue",
                "stable-channel",
                "redb-default",
                "gui",
                "keyring",
            ],
            "beta": ["storage-sqlite", "storage-redb", "storage-queue", "gui", "keyring"],
        },
    },
    "pure-redb-import": {
        "status": "pre-verification",
        "owner": "SQR-49",
        "note": "pure Redb plus authorised offline import; re-freeze before enabling",
        "recipes": {
            "stable": ["storage-redb", "storage-queue", "keyring"],
            "beta": ["storage-redb", "storage-queue", "keyring"],
        },
    },
}

ENABLED_PHASE = "bridge"

#: Public exits of the release pipeline.  ``action_kind`` is the *only* permit
#: kind that authorises the exit; ``requires_published`` encodes the shared
#: installer release ordering.
PUBLIC_EXITS = {
    "binary-upload-stable": {
        "action_kind": "release-publish",
        "channel": "stable",
        "requires_published": (),
    },
    "binary-upload-beta": {
        "action_kind": "release-publish",
        "channel": "beta",
        "requires_published": (),
    },
    "installer-upload": {
        "action_kind": "installer-publish",
        "channel": None,
        "requires_published": ("binary-upload-stable", "binary-upload-beta"),
    },
    "homebrew-tap": {
        "action_kind": "homebrew-publish",
        "channel": None,
        "requires_published": ("binary-upload-stable",),
    },
}

#: The authoritative publication waves.  A prerequisite may only be satisfied by
#: an already *completed* publication or by an exit of a strictly earlier wave
#: that this round also releases — never by the order of ``requested_exits``.
PUBLICATION_WAVES = (
    ("binary-upload-stable", "binary-upload-beta"),
    ("installer-upload", "homebrew-tap"),
)

#: Push / trigger style permits.  They never authorise a public upload, even
#: when they bind exactly the approved tree and digest.
PUSH_OR_TRIGGER_KINDS = (
    "tag-create",
    "gh-release-create",
    "candidate-push",
    "workflow-trigger",
    "source-go",
)

#: Evidence every platform record must carry, and the extra item Windows needs.
REQUIRED_EVIDENCE = ("mcp-format-probe",)
PLATFORM_EVIDENCE = {"windows-amd64": ("windows-dual-name-compare",)}

#: The oldest installer that may be published.  Bumped in lockstep with the
#: release; ``sqr74_`` pins it in tests/test_check_storage_release.py.
INSTALLER_VERSION_FLOOR = "v0.30.812"

#: Deterministic receipt categories every installer piece approval must carry.
#: Removing any single category from a piece is a rejection.
INSTALLER_RECEIPT_CATEGORIES = (
    "baseline-lock",
    "channel-layout",
    "version-pin",
    "signed-manifest",
)

#: Installer piece key -> the object name it is published under.
INSTALLER_PIECES = {"install_sh": "install.sh", "install_ps1": "install.ps1"}

HANDOVER_KINDS = ("transition", "channel")
HANDOVER_FIXTURES = {
    "transition": "tests/data/up01-transition-vectors-v1.json",
    "channel": "tests/data/up01-channel-vectors-v1.json",
}
BACKEND_FIXTURES = {
    "transition": "tests/fixtures/up01-transition-vectors-v1.json",
    "channel": "tests/fixtures/up01-channel-vectors-v1.json",
}

#: The *only* comparison invocation a non-synthetic handover receipt may
#: record: the exact SQR-74 verification command of the task card, including
#: the ``test-upgrade`` feature, the selected storage features, no default
#: features, zero retries, failure on zero tests and immediate success output.
#: Anything else -- an abbreviated command, ``--retries 2``, a missing
#: ``--no-tests=fail`` or a reordered flag -- is refused.
PRESCRIBED_HANDOVER_ARGV = (
    "cargo",
    "nextest",
    "run",
    "--no-tests=fail",
    "--retries",
    "0",
    "--success-output",
    "immediate",
    "-p",
    "libra",
    "--no-default-features",
    "--features",
    "storage-sqlite,storage-redb,storage-queue,test-upgrade",
    "--test",
    "upgrade_publish_contract_test",
)
#: Kept as the historical name used by the policy digest and the receipts.
APPROVED_HANDOVER_ARGV = PRESCRIBED_HANDOVER_ARGV
#: Flags that could skip, filter or list instead of run the comparison.  The
#: prescribed command contains none of them; they are re-checked defensively so
#: a future widening of the contract cannot silently admit a filtering flag.
FORBIDDEN_HANDOVER_FLAGS = (
    "-E",
    "--filter-expr",
    "--exact",
    "--skip",
    "--ignored",
    "--no-run",
    "--list",
    "--partition",
)
#: Every mandatory option of the prescribed command and the value it must
#: carry.  Used to produce an actionable finding instead of a bare mismatch.
MANDATORY_HANDOVER_OPTIONS = (
    ("--no-tests=fail", None),
    ("--retries", "0"),
    ("--success-output", "immediate"),
    ("-p", "libra"),
    ("--no-default-features", None),
    ("--features", "storage-sqlite,storage-redb,storage-queue,test-upgrade"),
    ("--test", "upgrade_publish_contract_test"),
)

#: The stdout marker the wrapped comparison must emit, once per named
#: comparison, proving it actually ran.
HANDOVER_EVIDENCE_MARKER = "SQR74_HANDOVER_EVIDENCE"
HANDOVER_EVIDENCE_RE = re.compile(r"^\s*" + HANDOVER_EVIDENCE_MARKER + r"\s+(\{.*\})\s*$")

MANAGED_REQUIRED_PIECES = (
    "lock-receipt",
    "preservation-receipt",
    "handover-receipt",
    "support-handover",
)
MANAGED_LOCK_STATES = ("locked", "retired")
MANAGED_WEAKER_LOCK_STATES = ("unlocked", "advisory", "unknown")
MANAGED_HOST_FIELDS = ("host_id", "channel", "installed_version", "lock_state", "strategy_generation")
MANAGED_FORBIDDEN_FIELDS = ("hostname", "account", "path", "transcript", "credential")

SHA256_RE = re.compile(r"\A[0-9a-f]{64}\Z")
SHA1_RE = re.compile(r"\A[0-9a-f]{40}\Z")
SEMVER_RE = re.compile(r"\Av?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)\Z")
UTC_RE = re.compile(r"\A\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z\Z")
OBJECT_NAME_RE = re.compile(r"\Alibra-[a-z0-9]+(?:-[a-z0-9]+)*\Z")
IDENTIFIER_RE = re.compile(r"\A[A-Za-z0-9][A-Za-z0-9._-]{0,127}\Z")
INSTALL_SH_VERSION_RE = re.compile(r'^DEFAULT_VERSION="([^"]+)"', re.M)
INSTALL_PS1_VERSION_RE = re.compile(r'^\$DefaultVersion\s*=\s*"([^"]+)"', re.M)
CARGO_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.M)
LOCK_PACKAGE_RE = re.compile(r'^name\s*=\s*"([^"]+)"\s*$')
LOCK_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"\s*$')

#: The guard step every public exit must run, and the tokens its ``run:`` must
#: contain.  A textual mention anywhere else in the workflow never counts.
REQUIRED_GUARD_STEP = "SQR-74 release guard"
REQUIRED_GUARD_TOKENS = (
    "tests/check_storage_release.py",
    "--gate",
    "--bundle",
    "--approval-manifest",
    "--managed-gap",
    "--controller-approval",
)
FORBIDDEN_GUARD_TOKENS = ("--mode replay", "--replay", "--synthetic-handover")

#: The single-command wiring contract.  The guard step's ``run:`` script must
#: reduce -- after blank lines and ``#`` comment lines are stripped -- to
#: **exactly one** unconditional executable command line.  That one command is
#: parsed with :func:`shlex.split` and must be a python interpreter invoking
#: this guard with an exact allowlist of production flags and approved input
#: expressions.  Anything else (an earlier ``exit 0``, a second statement, a
#: chained / redirected / suppressed invocation, ``--help``, ``--mode replay``,
#: ``--mode=replay``, ``--now``) can complete successfully without ever
#: enforcing the bundle, so it is rejected.
GUARD_SCRIPT_PATH = "tests/check_storage_release.py"
#: Flags that take exactly one value and must each appear exactly once.
GUARD_VALUE_FLAGS = (
    "--bundle",
    "--approval-manifest",
    "--managed-gap",
    "--controller-approval",
    "--mode",
)
#: Flags that must appear exactly once (a superset of the value flags).
GUARD_REQUIRED_FLAGS = (
    "--gate",
    "--bundle",
    "--approval-manifest",
    "--managed-gap",
    "--controller-approval",
    "--mode",
)
#: Additional flags a wired guard invocation may carry.
GUARD_OPTIONAL_FLAGS = ("--json",)
#: Flags that can never appear in a wired guard command, named explicitly so
#: the finding is actionable instead of a bare "unrecognized argument".
GUARD_FORBIDDEN_FLAGS = ("--help", "-h", "--now", "--mode=replay", "--mode=production", "-O", "-OO")
#: Interpreter flags a wired guard command may carry before the script path.
GUARD_INTERPRETER_FLAGS = ("-B", "-u", "-E", "-s")
#: Shell constructs that chain, redirect or swallow the guard's exit status.
GUARD_FORBIDDEN_SHELL_TOKENS = (";", "&", "|", "`", "$(", "<", ">")
#: An approved input expression: an environment-variable reference or a plain
#: path.  Checked-in fixtures are never an approved production input.
GUARD_APPROVED_INPUT_RE = re.compile(r"\A(?:\$\{[A-Z][A-Z0-9_]*\}|\$[A-Z][A-Z0-9_]*|[A-Za-z0-9_./-]+)\Z")
#: The only ``--mode`` value a wired guard command may pass.
GUARD_REQUIRED_MODE = "production"

#: Shell constructs that make a guard invocation non-executing or that suppress
#: its failure.  A step containing any of them never counts as wiring, and a
#: step that invokes the guard through one of them is rejected explicitly.
NON_EXECUTING_GUARD_PREFIXES = ("echo", "printf", ":", "true", "false", "comment", "#")
FAILURE_SUPPRESSING_FORMS = (
    "|| true",
    "; true",
    "&& true",
    "|| :",
    "; :",
    "|| exit 0",
    "; exit 0",
    "set +e",
    "set +o errexit",
)

#: Real workflow surfaces each public exit maps onto.
PUBLIC_EXIT_STEPS = {
    "binary-upload-stable": (
        "build-and-upload",
        "Upload dual-channel release objects via the credential broker",
    ),
    "binary-upload-beta": (
        "build-and-upload",
        "Upload dual-channel release objects via the credential broker",
    ),
    "installer-upload": (
        "upload-install-scripts",
        "Upload install.sh and install.ps1 via the credential broker",
    ),
    "homebrew-tap": ("update-homebrew-tap", "Update Homebrew tap"),
}

#: Jobs each public-exit job must depend on.
PUBLIC_EXIT_NEEDS = {
    "build-and-upload": ("windows-regression-test", "build-candidates"),
    "upload-install-scripts": ("build-and-upload",),
    "update-homebrew-tap": ("build-and-upload",),
}


class InputError(Exception):
    """A required input is missing, unreadable or malformed (exit 4)."""


class Rejected(Exception):
    """Fail-closed rejection (exit 3)."""


# --------------------------------------------------------------------------- #
# Canonical serialisation / hashing / parsing
# --------------------------------------------------------------------------- #


def canonical(obj: Any) -> str:
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False)


def digest_obj(obj: Any) -> str:
    return hashlib.sha256(canonical(obj).encode("utf-8")).hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    try:
        return sha256_bytes(path.read_bytes())
    except FileNotFoundError as exc:
        raise InputError(f"missing file: {path}") from exc
    except OSError as exc:
        raise InputError(f"unreadable file: {path}: {exc}") from exc


def read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError as exc:
        raise InputError(f"missing file: {path}") from exc
    except OSError as exc:
        raise InputError(f"unreadable file: {path}: {exc}") from exc


def is_sha256(value: Any) -> bool:
    return isinstance(value, str) and SHA256_RE.fullmatch(value) is not None


def controller_approval_digest(approval: Any) -> str:
    """Canonical SHA-256 of the complete controller approval document.

    This is the value the protected release environment must publish through
    ``SQR74_CONTROLLER_APPROVAL_DIGEST``.  It binds *every* field of the
    approval -- the manifest digest, the roster digest, the expected host count,
    the attempt window, the authoritative completed publications, the profile
    qualifications and the approved closures -- so re-serialising any of them
    under an unchanged ``SQR74_CONTROLLER_APPROVAL_REF`` is detected.
    """
    return digest_obj(approval)


def handover_receipt_set_digest(receipts: Any) -> str:
    """Canonical SHA-256 of the submitted handover receipt set.

    This is the *execution evidence* the digest-pinned controller approval binds
    through ``handover_receipt_set_digest``.  Because the digest covers every
    receipt field -- the classification, the fixture identities and digests, the
    comparison command, the exit code, the per-comparison evidence and the
    observation instant -- altering any of them under an unchanged controller
    approval is detected, and a receipt set whose top-level classification
    contradicts the controller record can never be admitted.
    """
    return digest_obj(receipts)


def is_sha1(value: Any) -> bool:
    return isinstance(value, str) and SHA1_RE.fullmatch(value) is not None


def is_identifier(value: Any) -> bool:
    return isinstance(value, str) and IDENTIFIER_RE.fullmatch(value) is not None


def is_positive_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 1


def is_non_negative_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def parse_utc(text: Any) -> datetime:
    if not isinstance(text, str) or not UTC_RE.fullmatch(text):
        raise ValueError(f"{text!r} is not canonical UTC (YYYY-MM-DDThh:mm:ssZ)")
    return datetime.strptime(text, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)


def format_utc(moment: datetime) -> str:
    return moment.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def semver_tuple(text: Any) -> Tuple[int, int, int]:
    if not isinstance(text, str):
        raise ValueError(f"{text!r} is not a major.minor.patch version")
    match = SEMVER_RE.fullmatch(text)
    if not match:
        raise ValueError(f"{text!r} is not a major.minor.patch version")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def cargo_package_version(text: str) -> str:
    """Version of the root package (``[package]`` or ``[workspace.package]``)."""
    sections: Dict[str, str] = {}
    current = ""
    for line in text.splitlines():
        if re.match(r"^\[[^\]]+\]\s*$", line):
            current = line.strip()[1:-1].strip()
            sections.setdefault(current, "")
            continue
        if current:
            sections[current] += line + "\n"
    package = CARGO_VERSION_RE.search(sections.get("package", ""))
    workspace = CARGO_VERSION_RE.search(sections.get("workspace.package", ""))
    if package:
        return package.group(1)
    if workspace and re.search(r"^version\.workspace\s*=\s*true", sections.get("package", ""), re.M):
        return workspace.group(1)
    raise InputError("Cargo.toml has no version in [package] or [workspace.package]")


def install_sh_version(text: str) -> str:
    match = INSTALL_SH_VERSION_RE.search(text)
    if not match:
        raise InputError('install.sh has no DEFAULT_VERSION="vX.Y.Z"')
    return match.group(1)


def install_ps1_version(text: str) -> str:
    match = INSTALL_PS1_VERSION_RE.search(text)
    if not match:
        raise InputError('install.ps1 has no $DefaultVersion = "vX.Y.Z"')
    return match.group(1)


def cargo_lock_packages(text: str) -> Dict[str, List[str]]:
    """Every ``[[package]]`` name -> the versions resolved in Cargo.lock."""
    packages: Dict[str, List[str]] = {}
    name: Optional[str] = None
    for line in text.splitlines():
        stripped = line.strip()
        if stripped == "[[package]]":
            name = None
            continue
        if name is None:
            match = LOCK_PACKAGE_RE.match(stripped)
            if match:
                name = match.group(1)
                packages.setdefault(name, [])
            continue
        match = LOCK_VERSION_RE.match(stripped)
        if match:
            packages[name].append(match.group(1))
            name = None
    return packages


def _reject_duplicate_keys(pairs: Sequence[Tuple[str, Any]]) -> Dict[str, Any]:
    result: Dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key {key!r}")
        result[key] = value
    return result


def _reject_nonfinite(name: str) -> Any:
    raise ValueError(f"nonfinite JSON constant {name!r} is not allowed")


def _finite_float(text: str) -> float:
    """Parse a JSON number, refusing a literal that overflows to +-inf."""
    value = float(text)
    if value != value or value in (float("inf"), float("-inf")):
        raise ValueError(f"non-finite JSON number {text!r} is not allowed")
    return value


def strict_json_loads(text: str) -> Any:
    """The single strict JSON policy of this guard.

    Duplicate keys, the ``NaN``/``Infinity`` constants and numeric literals
    that overflow the finite float range are all refused, so every consumer
    (bundles, manifests, rosters *and* handover evidence lines) interprets an
    input identically.
    """
    return json.loads(
        text,
        object_pairs_hook=_reject_duplicate_keys,
        parse_constant=_reject_nonfinite,
        parse_float=_finite_float,
    )


def load_json(path: Path, schema: Optional[str] = None) -> Any:
    text = read_text(path)
    try:
        doc = strict_json_loads(text)
    except ValueError as exc:
        raise InputError(f"{path} is not valid JSON: {exc}") from exc
    if schema is not None:
        if not isinstance(doc, dict) or doc.get("schema") != schema:
            raise InputError(f"{path} schema mismatch: expected {schema!r}")
    return doc


def policy_digest() -> str:
    """Canonical digest of every frozen policy constant this guard enforces."""
    return digest_obj(
        {
            "policy_generation": POLICY_GENERATION,
            "controller": CONTROLLER_ID,
            "controller_key_ids": list(CONTROLLER_KEY_IDS),
            "platforms": PLATFORMS,
            "channels": list(CHANNELS),
            "forbidden_features": list(FORBIDDEN_FEATURES),
            "feature_universe": list(FEATURE_UNIVERSE),
            "phases": PHASES,
            "enabled_phase": ENABLED_PHASE,
            "public_exits": {
                name: {
                    "action_kind": policy["action_kind"],
                    "channel": policy["channel"],
                    "requires_published": list(policy["requires_published"]),
                }
                for name, policy in PUBLIC_EXITS.items()
            },
            "publication_waves": [list(group) for group in PUBLICATION_WAVES],
            "push_or_trigger_kinds": list(PUSH_OR_TRIGGER_KINDS),
            "required_evidence": list(REQUIRED_EVIDENCE),
            "platform_evidence": {name: list(items) for name, items in PLATFORM_EVIDENCE.items()},
            "installer_version_floor": INSTALLER_VERSION_FLOOR,
            "installer_receipt_categories": list(INSTALLER_RECEIPT_CATEGORIES),
            "handover_kinds": list(HANDOVER_KINDS),
            "handover_fixtures": HANDOVER_FIXTURES,
            "backend_fixtures": BACKEND_FIXTURES,
            "approved_handover_argv": list(APPROVED_HANDOVER_ARGV),
            "mandatory_handover_options": [list(item) for item in MANDATORY_HANDOVER_OPTIONS],
            "forbidden_handover_flags": list(FORBIDDEN_HANDOVER_FLAGS),
            "controller_verification_methods": list(CONTROLLER_VERIFICATION_METHODS),
            "controller_attestation_env": CONTROLLER_ATTESTATION_ENV,
            "controller_digest_env": CONTROLLER_DIGEST_ENV,
            "completed_publication_keys": list(COMPLETED_PUBLICATION_KEYS),
            "profile_qualification_keys": list(PROFILE_QUALIFICATION_KEYS),
            "empty_inventory_policy_keys": list(EMPTY_INVENTORY_POLICY_KEYS),
            "installer_go_decision_keys": list(INSTALLER_GO_DECISION_KEYS),
            "checked_in_sample_roster_digest": CHECKED_IN_SAMPLE_ROSTER_DIGEST,
            "guard_approved_shells": list(GUARD_APPROVED_SHELLS),
            "guard_approved_script_paths": list(GUARD_APPROVED_SCRIPT_PATHS),
            "handover_receipt_keys": list(HANDOVER_RECEIPT_KEYS),
            "managed_required_pieces": list(MANAGED_REQUIRED_PIECES),
            "managed_lock_states": list(MANAGED_LOCK_STATES),
            "managed_host_fields": list(MANAGED_HOST_FIELDS),
            "managed_forbidden_fields": list(MANAGED_FORBIDDEN_FIELDS),
            "required_guard_step": REQUIRED_GUARD_STEP,
            "required_guard_tokens": list(REQUIRED_GUARD_TOKENS),
            "forbidden_guard_tokens": list(FORBIDDEN_GUARD_TOKENS),
            "guard_script_path": GUARD_SCRIPT_PATH,
            "guard_value_flags": list(GUARD_VALUE_FLAGS),
            "guard_required_flags": list(GUARD_REQUIRED_FLAGS),
            "guard_optional_flags": list(GUARD_OPTIONAL_FLAGS),
            "guard_forbidden_flags": list(GUARD_FORBIDDEN_FLAGS),
            "guard_interpreter_flags": list(GUARD_INTERPRETER_FLAGS),
            "guard_forbidden_shell_tokens": list(GUARD_FORBIDDEN_SHELL_TOKENS),
            "guard_required_mode": GUARD_REQUIRED_MODE,
            "non_executing_guard_prefixes": list(NON_EXECUTING_GUARD_PREFIXES),
            "failure_suppressing_forms": list(FAILURE_SUPPRESSING_FORMS),
        }
    )


# --------------------------------------------------------------------------- #
# Findings
# --------------------------------------------------------------------------- #


def finding(code: str, detail: str, exit_name: Optional[str] = None) -> Dict[str, Any]:
    item: Dict[str, Any] = {"code": code, "detail": detail}
    if exit_name is not None:
        item["exit"] = exit_name
    return item


def _require_keys(obj: Any, required: Sequence[str], where: str, out: List[Dict[str, Any]], code: str = "bundle-schema") -> bool:
    if not isinstance(obj, dict):
        out.append(finding(code, f"{where} is not an object"))
        return False
    missing = [key for key in required if key not in obj]
    if missing:
        out.append(finding(code, f"{where} is missing {missing}"))
        return False
    return True


def _check_timestamp(
    value: Any,
    where: str,
    code: str,
    out: List[Dict[str, Any]],
    exit_name: Optional[str] = None,
) -> Optional[datetime]:
    try:
        return parse_utc(value)
    except ValueError as exc:
        out.append(finding(code, f"{where}: {exc}", exit_name))
        return None


# --------------------------------------------------------------------------- #
# Recipe checking (frozen, phase aware)
# --------------------------------------------------------------------------- #


def phase_recipe(phase: str, channel: str) -> List[str]:
    if not isinstance(phase, str) or not isinstance(channel, str):
        raise InputError(f"unknown phase/channel combination: {phase!r}/{channel!r}")
    try:
        return list(PHASES[phase]["recipes"][channel])
    except KeyError as exc:
        raise InputError(f"unknown phase/channel combination: {phase}/{channel}") from exc


def recipe_findings(
    build: Any,
    *,
    phase: str,
    channel: str,
    platform: str,
    exit_name: Optional[str] = None,
) -> List[Dict[str, Any]]:
    """Return every deviation of one build record from the frozen phase recipe."""
    out: List[Dict[str, Any]] = []
    approved = phase_recipe(phase, channel)
    if not isinstance(build, dict):
        return [finding("recipe-build-malformed", f"{platform}/{channel}: build record is not an object", exit_name)]

    if build.get("bin") != "libra":
        out.append(finding("recipe-bin", f"{platform}/{channel}: expected --bin libra, got {build.get('bin')!r}", exit_name))
    expected_target = PLATFORMS.get(platform)
    if build.get("target") != expected_target:
        out.append(
            finding(
                "recipe-target",
                f"{platform}/{channel}: expected --target {expected_target}, got {build.get('target')!r}",
                exit_name,
            )
        )
    if build.get("target_dir") != f"target-{channel}":
        out.append(
            finding(
                "recipe-target-dir",
                f"{platform}/{channel}: expected --target-dir target-{channel}, got {build.get('target_dir')!r}",
                exit_name,
            )
        )
    for flag in ("locked", "release", "no_default_features"):
        if build.get(flag) is not True:
            out.append(finding("recipe-flag-missing", f"{platform}/{channel}: build must set {flag}=true", exit_name))
    if build.get("all_features") is not False:
        out.append(finding("recipe-all-features", f"{platform}/{channel}: --all-features is forbidden", exit_name))

    features = build.get("features")
    if not isinstance(features, list) or any(not isinstance(item, str) for item in features):
        out.append(finding("recipe-features-malformed", f"{platform}/{channel}: features must be a list of names", exit_name))
        return out
    if not features:
        out.append(finding("recipe-features-empty", f"{platform}/{channel}: --features list is empty", exit_name))
        return out
    seen = set()
    for name in features:
        if name in seen:
            out.append(finding("recipe-feature-duplicate", f"{platform}/{channel}: duplicate feature {name!r}", exit_name))
        seen.add(name)
    for name in features:
        if name in FORBIDDEN_FEATURES:
            out.append(finding("recipe-feature-forbidden", f"{platform}/{channel}: {name!r} may never ship", exit_name))
        elif name not in FEATURE_UNIVERSE:
            out.append(finding("recipe-feature-unknown", f"{platform}/{channel}: unknown feature {name!r}", exit_name))
    for name in sorted(set(features) - set(approved)):
        if name not in FORBIDDEN_FEATURES and name in FEATURE_UNIVERSE:
            out.append(
                finding(
                    "recipe-feature-extra",
                    f"{platform}/{channel}: {name!r} is outside the {phase} approved set {sorted(approved)}",
                    exit_name,
                )
            )
    for name in sorted(set(approved) - set(features)):
        out.append(
            finding(
                "recipe-feature-missing",
                f"{platform}/{channel}: {name!r} from the {phase} approved set is missing",
                exit_name,
            )
        )
    return out


def deviating_builds(phase: str, channel: str, platform: str = "linux-amd64") -> List[Dict[str, Any]]:
    """Deliberately deviating samples for one phase/channel (negative control).

    Every sample is built from a *clean* baseline and declares the exact set of
    finding codes it must produce, so a removed check cannot stay green.
    """
    approved = phase_recipe(phase, channel)

    def base() -> Dict[str, Any]:
        return {
            "bin": "libra",
            "target": PLATFORMS[platform],
            "target_dir": f"target-{channel}",
            "locked": True,
            "release": True,
            "no_default_features": True,
            "all_features": False,
            "features": list(approved),
        }

    samples: List[Dict[str, Any]] = []

    def add(label: str, build: Dict[str, Any], expect_codes: Sequence[str]) -> None:
        samples.append({"sample": label, "build": build, "expect_codes": sorted(set(expect_codes))})

    for name in approved:
        build = base()
        build["features"] = [item for item in approved if item != name]
        add(f"missing-feature:{name}", build, ["recipe-feature-missing"])
    build = base()
    build["features"] = list(approved) + ["test-upgrade"]
    add("extra-feature:test-upgrade", build, ["recipe-feature-forbidden"])
    build = base()
    build["features"] = list(approved) + ["sqr74-not-a-real-feature"]
    add("unknown-feature", build, ["recipe-feature-unknown"])
    if "storage-sqlite" not in approved:
        build = base()
        build["features"] = list(approved) + ["storage-sqlite"]
        add("extra-feature:storage-sqlite", build, ["recipe-feature-extra"])
    build = base()
    build["features"] = []
    add("empty-features", build, ["recipe-features-empty"])
    build = base()
    build["features"] = list(approved) + [approved[0]]
    add("duplicate-feature", build, ["recipe-feature-duplicate"])
    for flag in ("locked", "release", "no_default_features"):
        build = base()
        build[flag] = False
        add(f"flag-missing:{flag}", build, ["recipe-flag-missing"])
    build = base()
    build["all_features"] = True
    add("all-features", build, ["recipe-all-features"])
    build = base()
    build["target_dir"] = "target-other"
    add("wrong-target-dir", build, ["recipe-target-dir"])
    build = base()
    build["target"] = "x86_64-unknown-linux-musl"
    add("wrong-target", build, ["recipe-target"])
    build = base()
    build["bin"] = "libra-helper"
    add("wrong-bin", build, ["recipe-bin"])
    build = base()
    build["features"] = "$CHANNEL_FEATURES"
    add("unresolved-features", build, ["recipe-features-malformed"])

    labels = [item["sample"] for item in samples]
    if len(labels) != len(set(labels)):  # pragma: no cover - defensive
        raise InputError(f"duplicate negative-control sample in {phase}/{channel}: {labels}")
    return samples


def baseline_build(phase: str, channel: str, platform: str = "linux-amd64") -> Dict[str, Any]:
    return {
        "bin": "libra",
        "target": PLATFORMS[platform],
        "target_dir": f"target-{channel}",
        "locked": True,
        "release": True,
        "no_default_features": True,
        "all_features": False,
        "features": phase_recipe(phase, channel),
    }


# --------------------------------------------------------------------------- #
# Phase-specific profile evidence (dependency closure / build identity)
# --------------------------------------------------------------------------- #


def scope_key(phase: str, channel: str, platform: str) -> str:
    return f"{phase}/{channel}/{platform}"


def required_profile_scopes(scope_argument: Optional[str]) -> Tuple[List[Tuple[str, str, str]], List[Dict[str, Any]]]:
    """Select the required evidence scope independently of any evidence document."""
    out: List[Dict[str, Any]] = []
    if scope_argument:
        parts = scope_argument.split("/")
        if len(parts) != 3 or parts[0] not in PHASES or parts[1] not in CHANNELS or parts[2] not in PLATFORMS:
            out.append(
                finding(
                    "profile-scope-unknown",
                    f"--profile-scope {scope_argument!r} is not a known PHASE/CHANNEL/PLATFORM combination",
                )
            )
            return [], out
        return [(parts[0], parts[1], parts[2])], out
    return [(ENABLED_PHASE, channel, platform) for channel in CHANNELS for platform in PLATFORMS], out


def profile_evidence_findings(
    doc: Any,
    *,
    phase: str,
    channel: str,
    platform: str,
    observed: Dict[str, Any],
    now: datetime,
    approved_closure: Optional[Sequence[str]] = None,
    require_approved_closure: bool = False,
    release_approval: Optional[Dict[str, Any]] = None,
) -> List[Dict[str, Any]]:
    """Validate one frozen phase-specific evidence document.

    The required scope (``phase``/``channel``/``platform``) is selected by the
    caller, never by the document.  The dependency closure must equal the
    controller-approved closure for that scope exactly -- a subset of
    ``Cargo.lock`` (for example a root-only closure) is refused.
    """
    out: List[Dict[str, Any]] = []
    where = scope_key(phase, channel, platform)
    if not _require_keys(
        doc,
        (
            "schema",
            "phase",
            "channel",
            "platform",
            "artifact_version",
            "dependency_closure",
            "build_identity",
            "stage_approval",
            "release_approval",
            "synthetic",
        ),
        where,
        out,
        code="profile-evidence-schema",
    ):
        return out
    if doc["schema"] != SCHEMA_PROFILE_EVIDENCE:
        out.append(finding("profile-evidence-schema", f"{where}: schema must be {SCHEMA_PROFILE_EVIDENCE!r}"))
    if doc["phase"] != phase or doc["channel"] != channel or doc["platform"] != platform:
        out.append(
            finding(
                "profile-evidence-scope",
                f"{where}: evidence is scoped to {doc['phase']}/{doc['channel']}/{doc['platform']}",
            )
        )
    if not isinstance(doc["channel"], str) or doc["channel"] not in CHANNELS:
        out.append(finding("profile-scope-unknown", f"{where}: evidence names unknown channel {doc['channel']!r}"))
    if not isinstance(doc["platform"], str) or doc["platform"] not in PLATFORMS:
        out.append(finding("profile-scope-unknown", f"{where}: evidence names unknown platform {doc['platform']!r}"))
    if not isinstance(doc["phase"], str) or doc["phase"] not in PHASES:
        out.append(finding("profile-scope-unknown", f"{where}: evidence names unknown phase {doc['phase']!r}"))
    synthetic = doc["synthetic"]
    if not isinstance(synthetic, bool):
        out.append(finding("profile-evidence-schema", f"{where}: synthetic must be a boolean"))
    elif PHASES[phase]["status"] == "enabled" and synthetic:
        out.append(
            finding(
                "profile-evidence-synthetic-not-allowed",
                f"{where}: the enabled phase may not be approved by synthetic evidence",
            )
        )
    if doc["artifact_version"] != observed["artifact_version"]:
        out.append(
            finding(
                "profile-artifact-version-mismatch",
                f"{where}: evidence names {doc['artifact_version']!r}, the repository builds "
                f"{observed['artifact_version']!r}",
            )
        )

    approval = doc["release_approval"]
    if not _require_keys(
        approval,
        ("approval_id", "tag", "attempt", "tree_sha", "manifest_approval_digest"),
        f"{where}.release_approval",
        out,
        code="profile-evidence-schema",
    ):
        return out
    if not is_identifier(approval["approval_id"]):
        out.append(finding("profile-release-approval-malformed", f"{where}: release_approval.approval_id must be an identifier"))
    try:
        semver_tuple(approval["tag"])
    except ValueError as exc:
        out.append(finding("profile-release-approval-malformed", f"{where}: release_approval.tag: {exc}"))
    if not is_positive_int(approval["attempt"]):
        out.append(finding("profile-release-approval-malformed", f"{where}: release_approval.attempt must be a positive integer"))
    if not is_sha1(approval["tree_sha"]):
        out.append(finding("profile-release-approval-malformed", f"{where}: release_approval.tree_sha must be a 40-hex object id"))
    if not is_sha256(approval["manifest_approval_digest"]):
        out.append(
            finding(
                "profile-release-approval-malformed",
                f"{where}: release_approval.manifest_approval_digest must be 64-hex",
            )
        )
    if approval["tag"] != doc["artifact_version"]:
        out.append(
            finding(
                "profile-release-approval-unbound",
                f"{where}: the release approval names tag {approval['tag']!r} but the evidence builds "
                f"{doc['artifact_version']!r}",
            )
        )
    if release_approval is not None:
        manifest_release = release_approval.get("release") if isinstance(release_approval.get("release"), dict) else {}
        if approval["manifest_approval_digest"] != release_approval.get("approval_digest"):
            out.append(
                finding(
                    "profile-release-approval-unbound",
                    f"{where}: the evidence binds manifest digest {approval['manifest_approval_digest']} but the "
                    f"approval manifest carries {release_approval.get('approval_digest')!r}",
                )
            )
        if approval["tag"] != manifest_release.get("tag") or approval["attempt"] != manifest_release.get("attempt"):
            out.append(
                finding(
                    "profile-release-approval-unbound",
                    f"{where}: the evidence names {approval['tag']!r}/{approval['attempt']!r} but the approval "
                    f"manifest names {manifest_release.get('tag')!r}/{manifest_release.get('attempt')!r}",
                )
            )
        # The authoritative release identity is the supplied manifest's own
        # tree, not the evidence's self-asserted revision.
        if approval["tree_sha"] != manifest_release.get("tree_sha"):
            out.append(
                finding(
                    "profile-release-approval-unbound",
                    f"{where}: the evidence's release approval names tree {approval['tree_sha']!r} but the "
                    f"supplied approval manifest releases {manifest_release.get('tree_sha')!r}",
                )
            )

    closure = doc["dependency_closure"]
    if not _require_keys(closure, ("lock_sha256", "packages"), f"{where}.dependency_closure", out, code="profile-evidence-schema"):
        return out
    if closure["lock_sha256"] != observed["lock_sha256"]:
        out.append(
            finding(
                "profile-dependency-closure-mismatch",
                f"{where}: evidence pins Cargo.lock {closure['lock_sha256']!r}, the repository resolves "
                f"{observed['lock_sha256']!r}",
            )
        )
    packages = closure["packages"]
    if not isinstance(packages, list) or not packages or any(not isinstance(item, str) for item in packages):
        out.append(finding("profile-evidence-schema", f"{where}: dependency_closure.packages must be a non-empty list of names"))
    else:
        if len(set(packages)) != len(packages):
            out.append(finding("profile-evidence-schema", f"{where}: dependency_closure.packages contains duplicates"))
        known = observed["lock_packages"]
        for item in packages:
            name, _, version = item.partition("@")
            if name not in known or version not in known[name]:
                out.append(
                    finding(
                        "profile-dependency-package-unknown",
                        f"{where}: {item!r} is not resolved by the repository Cargo.lock",
                    )
                )
        if approved_closure is None:
            if require_approved_closure:
                out.append(
                    finding(
                        "profile-approved-closure-missing",
                        f"{where}: no controller-approved dependency closure was supplied for this scope",
                    )
                )
        elif sorted(packages) != sorted(approved_closure):
            out.append(
                finding(
                    "profile-dependency-closure-not-exact",
                    f"{where}: the evidence closure {sorted(packages)} is not exactly the approved closure "
                    f"{sorted(approved_closure)}",
                )
            )

    identity = doc["build_identity"]
    if not _require_keys(
        identity,
        ("git_sha", "tree_sha", "rustc_version", "target"),
        f"{where}.build_identity",
        out,
        code="profile-evidence-schema",
    ):
        return out
    if not is_sha1(identity["git_sha"]):
        out.append(finding("profile-build-identity-malformed", f"{where}: build_identity.git_sha is not a 40-hex object id"))
    if not is_sha1(identity["tree_sha"]):
        out.append(finding("profile-build-identity-malformed", f"{where}: build_identity.tree_sha is not a 40-hex object id"))
    if is_sha1(identity["git_sha"]) and is_sha1(identity["tree_sha"]) and identity["git_sha"] != identity["tree_sha"]:
        out.append(
            finding(
                "profile-build-identity-unbound",
                f"{where}: build_identity.git_sha {identity['git_sha']} != build_identity.tree_sha "
                f"{identity['tree_sha']}",
            )
        )
    if is_sha1(identity["tree_sha"]) and identity["tree_sha"] != approval["tree_sha"]:
        out.append(
            finding(
                "profile-build-identity-unbound",
                f"{where}: build_identity.tree_sha {identity['tree_sha']} != the approved tree "
                f"{approval['tree_sha']}",
            )
        )
    if release_approval is not None and is_sha1(identity["tree_sha"]):
        manifest_release = release_approval.get("release") if isinstance(release_approval.get("release"), dict) else {}
        if identity["tree_sha"] != manifest_release.get("tree_sha"):
            out.append(
                finding(
                    "profile-build-identity-unbound",
                    f"{where}: the build identity names tree {identity['tree_sha']} but the supplied approval "
                    f"manifest releases {manifest_release.get('tree_sha')!r}",
                )
            )
    try:
        semver_tuple(identity["rustc_version"])
    except ValueError as exc:
        out.append(finding("profile-build-identity-malformed", f"{where}: build_identity.rustc_version: {exc}"))
    if identity["target"] != PLATFORMS.get(platform):
        out.append(
            finding(
                "profile-build-identity-mismatch",
                f"{where}: build_identity.target {identity['target']!r} != {PLATFORMS.get(platform)!r}",
            )
        )

    stage = doc["stage_approval"]
    if not _require_keys(stage, ("stage", "approved_by", "expires_at"), f"{where}.stage_approval", out, code="profile-evidence-schema"):
        return out
    if stage["stage"] != PHASES[phase]["status"]:
        out.append(
            finding(
                "profile-stage-approval-mismatch",
                f"{where}: stage approval names {stage['stage']!r}, the phase is {PHASES[phase]['status']!r}",
            )
        )
    if not isinstance(stage["approved_by"], str) or not stage["approved_by"].strip():
        out.append(finding("profile-evidence-schema", f"{where}: stage_approval.approved_by must be a non-empty string"))
    expires = _check_timestamp(stage["expires_at"], f"{where}.stage_approval", "profile-evidence-schema", out)
    if expires is not None and now > expires:
        out.append(
            finding("profile-stage-approval-expired", f"{where}: the stage approval expired at {stage['expires_at']}")
        )
    return out


def synthetic_approved_closure(observed: Dict[str, Any]) -> List[str]:
    """A deterministic two-entry approved closure derived from the repository lock."""
    entries = [observed["closure_sample"]]
    for name in sorted(observed["lock_packages"]):
        if name == "libra":
            continue
        versions = observed["lock_packages"][name]
        if versions:
            entries.append(f"{name}@{versions[0]}")
            break
    return entries


def synthetic_profile_evidence(
    *,
    phase: str,
    channel: str,
    platform: str,
    observed: Dict[str, Any],
    now: datetime,
    packages: Optional[Sequence[str]] = None,
    tree_sha: str = "0" * 40,
    manifest_approval_digest: str = "0" * 64,
) -> Dict[str, Any]:
    """The baseline (accepting) synthetic evidence document for one scope."""
    return {
        "schema": SCHEMA_PROFILE_EVIDENCE,
        "phase": phase,
        "channel": channel,
        "platform": platform,
        "artifact_version": observed["artifact_version"],
        "dependency_closure": {
            "lock_sha256": observed["lock_sha256"],
            "packages": list(packages) if packages is not None else synthetic_approved_closure(observed),
        },
        "build_identity": {
            "git_sha": tree_sha,
            "tree_sha": tree_sha,
            "rustc_version": "1.99.0",
            "target": PLATFORMS[platform],
        },
        "release_approval": {
            "approval_id": "sqr74-synthetic-approval",
            "tag": observed["artifact_version"],
            "attempt": 1,
            "tree_sha": tree_sha,
            "manifest_approval_digest": manifest_approval_digest,
        },
        "stage_approval": {
            "stage": PHASES[phase]["status"],
            "approved_by": "sqr74-synthetic-controller",
            "expires_at": format_utc(now + timedelta(days=7)),
        },
        "synthetic": True,
    }


def deviating_profile_evidence(
    *,
    phase: str,
    channel: str,
    platform: str,
    observed: Dict[str, Any],
    now: datetime,
) -> List[Dict[str, Any]]:
    """Deliberately deviating evidence samples, each from a clean baseline."""
    out: List[Dict[str, Any]] = []
    # The enabled phase may never be approved by synthetic evidence, so every
    # deviating synthetic sample of that phase must also report it.
    prefix = ["profile-evidence-synthetic-not-allowed"] if PHASES[phase]["status"] == "enabled" else []
    approved = synthetic_approved_closure(observed)

    def add(label: str, mutate, expect_codes: Sequence[str], include_prefix: bool = True) -> None:
        doc = synthetic_profile_evidence(phase=phase, channel=channel, platform=platform, observed=observed, now=now)
        mutate(doc)
        expected = list(expect_codes) + (prefix if include_prefix else [])
        out.append({"sample": label, "document": doc, "expect_codes": sorted(set(expected))})

    def set_version(doc: Dict[str, Any]) -> None:
        doc["artifact_version"] = "v0.0.1"

    def set_lock(doc: Dict[str, Any]) -> None:
        doc["dependency_closure"]["lock_sha256"] = "1" * 64

    def set_package(doc: Dict[str, Any]) -> None:
        doc["dependency_closure"]["packages"] = ["sqr74-not-a-real-crate@0.0.0"]

    def root_only_closure(doc: Dict[str, Any]) -> None:
        doc["dependency_closure"]["packages"] = [observed["closure_sample"]]

    def set_target(doc: Dict[str, Any]) -> None:
        doc["build_identity"]["target"] = "x86_64-unknown-linux-musl"

    def set_git_sha(doc: Dict[str, Any]) -> None:
        doc["build_identity"]["git_sha"] = "not-an-object-id"

    def unbind_git_sha(doc: Dict[str, Any]) -> None:
        doc["release_approval"]["tree_sha"] = "1" * 40

    def drift_build_tree(doc: Dict[str, Any]) -> None:
        doc["build_identity"]["tree_sha"] = "1" * 40

    def unknown_channel(doc: Dict[str, Any]) -> None:
        doc["channel"] = "nightly"

    def set_stage(doc: Dict[str, Any]) -> None:
        doc["stage_approval"]["stage"] = "enabled" if PHASES[phase]["status"] != "enabled" else "pre-verification"

    def set_expiry(doc: Dict[str, Any]) -> None:
        doc["stage_approval"]["expires_at"] = format_utc(now - timedelta(days=1))

    def drop_field(doc: Dict[str, Any]) -> None:
        del doc["build_identity"]

    add("artifact-version-drift", set_version, ["profile-artifact-version-mismatch", "profile-release-approval-unbound"])
    add("dependency-closure-drift", set_lock, ["profile-dependency-closure-mismatch"])
    add(
        "dependency-package-unknown",
        set_package,
        ["profile-dependency-package-unknown", "profile-dependency-closure-not-exact"],
    )
    add(
        "root-only-dependency-closure",
        root_only_closure,
        ["profile-dependency-closure-not-exact"],
    )
    add("build-target-drift", set_target, ["profile-build-identity-mismatch"])
    add("build-identity-malformed", set_git_sha, ["profile-build-identity-malformed"])
    add("build-identity-unbound", unbind_git_sha, ["profile-build-identity-unbound"])
    add("build-identity-tree-drift", drift_build_tree, ["profile-build-identity-unbound"])
    add("unknown-channel", unknown_channel, ["profile-evidence-scope", "profile-scope-unknown"])
    add("stage-approval-mismatch", set_stage, ["profile-stage-approval-mismatch"])
    add("stage-approval-expired", set_expiry, ["profile-stage-approval-expired"])
    add("evidence-schema-incomplete", drop_field, ["profile-evidence-schema"], include_prefix=False)
    return out


# --------------------------------------------------------------------------- #
# Mutation application (shared with the second gate)
# --------------------------------------------------------------------------- #


def _resolve_parent(doc: Any, path: Sequence[Any]) -> Tuple[Any, Any]:
    node = doc
    for element in path[:-1]:
        node = _child(node, element)
    return node, path[-1]


def _child(node: Any, element: Any) -> Any:
    if isinstance(node, list):
        return node[_index_of(node, element)]
    if isinstance(node, dict):
        if not isinstance(element, str):
            raise InputError(f"object key expected, got {element!r}")
        if element not in node:
            raise InputError(f"unknown key {element!r}")
        return node[element]
    raise InputError("cannot descend into a scalar")


def _index_of(node: List[Any], element: Any) -> int:
    if isinstance(element, dict) and "select" in element:
        wanted = element["select"]
        if not isinstance(wanted, dict):
            raise InputError(f"malformed select {element!r}")
        for index, item in enumerate(node):
            if isinstance(item, dict) and all(item.get(key) == value for key, value in wanted.items()):
                return index
        raise InputError(f"no list element matches {canonical(wanted)}")
    if isinstance(element, int) and not isinstance(element, bool):
        if -len(node) <= element < len(node):
            return element % len(node)
        raise InputError(f"list index {element} out of range")
    raise InputError(f"unsupported list element {element!r}")


def apply_mutation(doc: Any, mutation: Dict[str, Any]) -> Any:
    """Apply one declarative mutation and return the mutated document."""
    if not isinstance(mutation, dict) or "op" not in mutation:
        raise InputError(f"malformed mutation: {mutation!r}")
    op = mutation["op"]
    path = mutation.get("path")
    if not isinstance(path, list) or not path:
        raise InputError(f"mutation {op!r} needs a non-empty path")
    if "value" not in mutation and op in ("set", "append"):
        raise InputError(f"mutation {op!r} needs a value")
    if op == "set":
        parent, key = _resolve_parent(doc, path)
        if isinstance(parent, list):
            parent[_index_of(parent, key)] = mutation["value"]
        elif isinstance(parent, dict):
            if not isinstance(key, str):
                raise InputError(f"object key expected, got {key!r}")
            parent[key] = mutation["value"]
        else:
            raise InputError("cannot set on a scalar")
    elif op == "remove":
        parent, key = _resolve_parent(doc, path)
        if isinstance(parent, list):
            del parent[_index_of(parent, key)]
        elif isinstance(parent, dict):
            if not isinstance(key, str):
                raise InputError(f"object key expected, got {key!r}")
            if key not in parent:
                raise InputError(f"cannot remove unknown key {key!r}")
            del parent[key]
        else:
            raise InputError("cannot remove from a scalar")
    elif op == "append":
        parent, key = _resolve_parent(doc, path)
        target = _child(parent, key)
        if not isinstance(target, list):
            raise InputError("append needs a list target")
        target.append(mutation["value"])
    elif op == "duplicate":
        parent, key = _resolve_parent(doc, path)
        target = _child(parent, key)
        if not isinstance(target, list):
            raise InputError("duplicate needs a list target")
        source = mutation.get("index", -1)
        if not isinstance(source, int) or isinstance(source, bool):
            raise InputError(f"duplicate index {source!r} is unusable")
        try:
            target.append(json.loads(canonical(target[source])))
        except (IndexError, TypeError) as exc:
            raise InputError(f"duplicate index {source!r} is unusable") from exc
    else:
        raise InputError(f"unsupported mutation op {op!r}")
    return doc


# --------------------------------------------------------------------------- #
# Approval manifest (the independently trusted input)
# --------------------------------------------------------------------------- #


def manifest_findings(manifest: Any, *, now: datetime, mode: str) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    if not _require_keys(
        manifest,
        (
            "schema",
            "synthetic",
            "replay_only",
            "controller",
            "controller_key_id",
            "policy_generation",
            "issued_at",
            "expires_at",
            "release",
            "backend",
            "handover_fixtures",
            "artifacts",
            "installers",
            "permit_scope",
            "publication_waves",
            "managed_inventory",
            "approval_digest",
        ),
        "approval manifest",
        out,
        code="approval-manifest-schema",
    ):
        return out
    if manifest["schema"] != SCHEMA_MANIFEST:
        out.append(finding("approval-manifest-schema", f"manifest schema must be {SCHEMA_MANIFEST!r}"))
    if manifest["controller"] != CONTROLLER_ID:
        out.append(
            finding(
                "approval-manifest-controller",
                f"manifest controller {manifest['controller']!r} != {CONTROLLER_ID!r}",
            )
        )
    if manifest["controller_key_id"] not in CONTROLLER_KEY_IDS:
        out.append(
            finding(
                "approval-manifest-controller",
                f"manifest controller key {manifest['controller_key_id']!r} is not a pinned key id",
            )
        )
    if manifest["policy_generation"] != POLICY_GENERATION:
        out.append(
            finding(
                "approval-manifest-policy-generation",
                f"manifest policy generation {manifest['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )
    synthetic = manifest["synthetic"]
    if not isinstance(synthetic, bool):
        out.append(finding("approval-manifest-schema", "manifest synthetic must be a boolean"))
    elif mode == "production" and synthetic:
        out.append(
            finding(
                "approval-manifest-synthetic",
                "production admission refuses a synthetic approval manifest",
            )
        )
    elif mode == "replay" and not synthetic:
        out.append(
            finding(
                "approval-manifest-not-replay",
                "replay mode requires the frozen synthetic replay manifest",
            )
        )
    # The checked-in replay manifest is refused by *content*, not by its path:
    # relocating the sample file to a temporary directory must not turn it into
    # a production approval.
    replay_only = manifest["replay_only"]
    if not isinstance(replay_only, bool):
        out.append(finding("approval-manifest-schema", "manifest replay_only must be a boolean"))
    elif mode == "production" and replay_only:
        out.append(
            finding(
                "approval-manifest-replay-sample",
                "production admission refuses a manifest marked replay_only, wherever the file lives",
            )
        )
    elif mode == "replay" and not replay_only:
        out.append(
            finding(
                "approval-manifest-not-replay",
                "replay mode requires the frozen replay manifest",
            )
        )
    issued = _check_timestamp(manifest["issued_at"], "manifest issued_at", "approval-manifest-timestamp", out)
    expires = _check_timestamp(manifest["expires_at"], "manifest expires_at", "approval-manifest-timestamp", out)
    if issued is not None and expires is not None and expires <= issued:
        out.append(finding("approval-manifest-timestamp", "manifest expires_at must be after issued_at"))
    if issued is not None and issued > now:
        out.append(
            finding(
                "approval-manifest-not-yet-valid",
                f"the approval manifest is issued at {manifest['issued_at']}, after the evaluation instant "
                f"{format_utc(now)}; future-issued evidence never authorises a release",
            )
        )
    if expires is not None and now > expires:
        out.append(finding("approval-manifest-expired", f"the approval manifest expired at {manifest['expires_at']}"))

    body = {key: value for key, value in manifest.items() if key != "approval_digest"}
    if not is_sha256(manifest["approval_digest"]):
        out.append(finding("approval-manifest-digest-malformed", "approval_digest must be 64-hex"))
    elif manifest["approval_digest"] != digest_obj(body):
        out.append(
            finding(
                "approval-manifest-digest-mismatch",
                "approval_digest does not bind the manifest body",
            )
        )

    release = manifest["release"]
    if not _require_keys(
        release,
        ("tag", "tree_sha", "attempt", "phase", "attempt_started_at"),
        "manifest.release",
        out,
        code="approval-manifest-schema",
    ):
        return out
    if not isinstance(release["phase"], str) or release["phase"] not in PHASES:
        out.append(finding("approval-manifest-release", f"unknown release phase {release['phase']!r}"))
    if not is_sha1(release["tree_sha"]):
        out.append(finding("approval-manifest-release", "release.tree_sha must be a 40-hex object id"))
    if not is_positive_int(release["attempt"]):
        out.append(finding("approval-manifest-release", "release.attempt must be a positive integer"))
    try:
        semver_tuple(release["tag"])
    except ValueError as exc:
        out.append(finding("approval-manifest-release", f"release.tag: {exc}"))
    # The controller -- not the candidate bundle -- owns the attempt window.
    started = _check_timestamp(
        release["attempt_started_at"], "manifest.release.attempt_started_at", "approval-manifest-timestamp", out
    )
    if started is not None and issued is not None and started < issued:
        out.append(
            finding(
                "approval-manifest-timestamp",
                f"release.attempt_started_at {release['attempt_started_at']} predates the manifest issuance "
                f"{manifest['issued_at']}",
            )
        )
    if started is not None and started > now:
        out.append(
            finding(
                "approval-manifest-not-yet-valid",
                f"the approved attempt starts at {release['attempt_started_at']}, after the evaluation instant "
                f"{format_utc(now)}",
            )
        )

    backend = manifest["backend"]
    if not _require_keys(backend, ("cf_sha",), "manifest.backend", out, code="approval-manifest-schema"):
        return out
    if not is_sha1(backend["cf_sha"]):
        out.append(finding("approval-manifest-backend", "backend.cf_sha must be a 40-hex object id"))

    fixtures = manifest["handover_fixtures"]
    if not isinstance(fixtures, dict):
        out.append(finding("approval-manifest-schema", "manifest.handover_fixtures must be an object"))
    else:
        for kind in HANDOVER_KINDS:
            entry = fixtures.get(kind)
            if not _require_keys(entry, ("client", "backend", "sha256"), f"manifest.handover_fixtures.{kind}", out, code="approval-manifest-schema"):
                continue
            if entry["client"] != HANDOVER_FIXTURES[kind] or entry["backend"] != BACKEND_FIXTURES[kind]:
                out.append(
                    finding(
                        "approval-manifest-fixture",
                        f"{kind}: manifest pins {entry['client']!r}/{entry['backend']!r}, the policy pins "
                        f"{HANDOVER_FIXTURES[kind]!r}/{BACKEND_FIXTURES[kind]!r}",
                    )
                )
            if not is_sha256(entry["sha256"]):
                out.append(finding("approval-manifest-fixture", f"{kind}: sha256 must be 64-hex"))

    artifacts = manifest["artifacts"]
    if not isinstance(artifacts, list):
        out.append(finding("approval-manifest-schema", "manifest.artifacts must be a list"))
    else:
        seen = set()
        for index, artifact in enumerate(artifacts):
            where = f"manifest.artifacts[{index}]"
            if not _require_keys(artifact, ("platform", "channel", "sha256", "size"), where, out, code="approval-manifest-schema"):
                continue
            platform, channel = artifact["platform"], artifact["channel"]
            if not isinstance(platform, str) or platform not in PLATFORMS:
                out.append(finding("approval-manifest-artifact", f"{where}: unknown platform {platform!r}"))
                continue
            if not isinstance(channel, str) or channel not in CHANNELS:
                out.append(finding("approval-manifest-artifact", f"{where}: unknown channel {channel!r}"))
                continue
            if (platform, channel) in seen:
                out.append(finding("approval-manifest-artifact", f"{where}: duplicate {platform}/{channel}"))
                continue
            seen.add((platform, channel))
            if not is_sha256(artifact["sha256"]):
                out.append(finding("approval-manifest-artifact", f"{where}: sha256 must be 64-hex"))
            if not is_positive_int(artifact["size"]):
                out.append(finding("approval-manifest-artifact", f"{where}: size must be a positive integer"))
        for platform in PLATFORMS:
            for channel in CHANNELS:
                if (platform, channel) not in seen:
                    out.append(
                        finding("approval-manifest-artifact-missing", f"the manifest approves no {platform}/{channel} artifact")
                    )

    installers = manifest["installers"]
    if not isinstance(installers, dict):
        out.append(finding("approval-manifest-schema", "manifest.installers must be an object"))
    else:
        for filename in INSTALLER_PIECES.values():
            entry = installers.get(filename)
            if not _require_keys(entry, ("version", "sha256"), f"manifest.installers.{filename}", out, code="approval-manifest-schema"):
                continue
            try:
                semver_tuple(entry["version"])
            except ValueError as exc:
                out.append(finding("approval-manifest-installer", f"{filename}: {exc}"))
            if not is_sha256(entry["sha256"]):
                out.append(finding("approval-manifest-installer", f"{filename}: sha256 must be 64-hex"))

    scope = manifest["permit_scope"]
    if not isinstance(scope, dict):
        out.append(finding("approval-manifest-schema", "manifest.permit_scope must be an object"))
    else:
        for name, policy in PUBLIC_EXITS.items():
            entry = scope.get(name)
            if not _require_keys(entry, ("action_kind", "channel", "permit_id", "expires_at"), f"manifest.permit_scope.{name}", out, code="approval-manifest-schema"):
                continue
            if entry["action_kind"] != policy["action_kind"]:
                out.append(finding("approval-manifest-permit-scope", f"{name}: action_kind {entry['action_kind']!r}"))
            if entry["channel"] != policy["channel"]:
                out.append(finding("approval-manifest-permit-scope", f"{name}: channel {entry['channel']!r}"))
            if not is_identifier(entry["permit_id"]):
                out.append(finding("approval-manifest-permit-scope", f"{name}: permit_id must be an identifier"))
            _check_timestamp(entry["expires_at"], f"manifest.permit_scope.{name}", "approval-manifest-timestamp", out)
        for name in sorted(set(scope) - set(PUBLIC_EXITS)):
            out.append(finding("approval-manifest-permit-scope", f"permit scope names unknown exit {name!r}"))

    waves = manifest["publication_waves"]
    expected_waves = [list(group) for group in PUBLICATION_WAVES]
    if waves != expected_waves:
        out.append(
            finding(
                "approval-manifest-waves-invalid",
                f"manifest publication waves {waves!r} != the frozen waves {expected_waves!r}",
            )
        )

    inventory = manifest["managed_inventory"]
    if not _require_keys(
        inventory,
        ("inventory_id", "roster_generation", "policy_generation", "roster_digest", "expected_host_count"),
        "manifest.managed_inventory",
        out,
        code="approval-manifest-schema",
    ):
        return out
    if not is_identifier(inventory["inventory_id"]):
        out.append(finding("approval-manifest-inventory", "managed_inventory.inventory_id must be an identifier"))
    if not is_identifier(inventory["roster_generation"]):
        out.append(finding("approval-manifest-inventory", "managed_inventory.roster_generation must be an identifier"))
    if not is_sha256(inventory["roster_digest"]):
        out.append(
            finding(
                "approval-manifest-inventory",
                "managed_inventory.roster_digest must be the 64-hex canonical digest of the approved roster",
            )
        )
    if not is_non_negative_int(inventory["expected_host_count"]):
        out.append(
            finding(
                "approval-manifest-inventory",
                "managed_inventory.expected_host_count must be a non-negative integer",
            )
        )
    policy = inventory.get("empty_inventory_policy")
    if policy is not None:
        # The empty-inventory decision is controller-owned and must live inside
        # the digest-pinned controller approval.  A manifest-local copy is an
        # unauthenticated override: the manifest itself is candidate-supplied,
        # so accepting it would let an emptied inventory be authorised under an
        # unchanged controller reference.
        out.append(
            finding(
                "managed-empty-inventory-policy-unbound",
                "manifest.managed_inventory.empty_inventory_policy is not an authoritative input; the "
                "empty-inventory decision must be carried by the digest-pinned controller approval "
                "(controller_approval.empty_inventory_policy)",
            )
        )
        if not _require_keys(
            policy,
            EMPTY_INVENTORY_POLICY_KEYS,
            "manifest.managed_inventory.empty_inventory_policy",
            out,
            code="approval-manifest-inventory",
        ):
            return out
    if inventory["policy_generation"] != POLICY_GENERATION:
        out.append(
            finding(
                "approval-manifest-inventory",
                f"managed_inventory policy generation {inventory['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )
    return out


def manifest_artifact_index(manifest: Dict[str, Any]) -> Dict[Tuple[str, str], Dict[str, Any]]:
    index: Dict[Tuple[str, str], Dict[str, Any]] = {}
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, list):
        return index
    for artifact in artifacts:
        if not isinstance(artifact, dict):
            continue
        platform, channel = artifact.get("platform"), artifact.get("channel")
        if isinstance(platform, str) and isinstance(channel, str):
            index[(platform, channel)] = artifact
    return index


def manifest_installer_index(manifest: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    installers = manifest.get("installers")
    if not isinstance(installers, dict):
        return {}
    return {name: value for name, value in installers.items() if isinstance(value, dict)}


def manifest_handover_fixtures(manifest: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    fixtures = manifest.get("handover_fixtures")
    if not isinstance(fixtures, dict):
        return {}
    return {name: value for name, value in fixtures.items() if isinstance(value, dict)}


def roster_digest(roster: Any) -> str:
    """Canonical digest of the complete roster document."""
    return digest_obj(roster)


def roster_identity_digest(roster: Any) -> str:
    """Canonical digest of a roster's *content*, ignoring the replay marker.

    Stripping ``replay_only`` must not be enough to turn the checked-in
    demonstration inventory into a production roster, so provenance is decided
    on the content alone.
    """
    if not isinstance(roster, dict):
        return digest_obj(roster)
    return digest_obj({key: value for key, value in roster.items() if key != "replay_only"})


def sample_roster_digest() -> Optional[str]:
    """Content digest of the checked-in sample roster (never a production inventory).

    Production admission refuses any roster whose content digest equals this
    value, even when ``replay_only`` has been stripped and every submitted
    binding has been recomputed: the checked-in demonstration inventory is never
    the SQR-169 installed base.

    The value is the **frozen policy constant**
    :data:`CHECKED_IN_SAMPLE_ROSTER_DIGEST`, never a dynamic read of the
    fixture.  A partial checkout, a packaging omission or an unreadable fixture
    must fail closed instead of silently disabling a mandatory production
    provenance check; the regression suite separately asserts that the
    checked-in fixture still digests to exactly this constant.
    """
    return CHECKED_IN_SAMPLE_ROSTER_DIGEST


def _approved_publication_digests(manifest: Dict[str, Any]) -> Dict[str, set]:
    """Artifact digests the manifest approves for each non-installer public exit.

    ``homebrew-tap`` publishes a formula over the *stable* objects, so it binds
    to the approved stable artifact digests.
    """
    result: Dict[str, set] = {name: set() for name in PUBLIC_EXITS}
    for (_platform, channel), artifact in manifest_artifact_index(manifest).items():
        digest = artifact.get("sha256")
        if not is_sha256(digest):
            continue
        name = f"binary-upload-{channel}"
        if name in result:
            result[name].add(digest)
        if channel == "stable":
            result["homebrew-tap"].add(digest)
    return result


def controller_completed_publications(
    approval: Any,
    *,
    manifest: Dict[str, Any],
    now: datetime,
    out: List[Dict[str, Any]],
) -> Tuple[set, Dict[str, set], Dict[str, List[Dict[str, Any]]]]:
    """Authoritative completed publications, derived **only** from the controller.

    Returns ``(completed_exits, completed_pieces, authoritative_records)``.
    ``completed_pieces`` maps an exit name to the set of pieces it completed
    (``None`` for an exit that publishes no piece).  ``authoritative_records``
    maps an exit name to the validated controller records for that exit, so the
    candidate's own completion metadata can be cross-checked field by field.
    A candidate bundle can never establish completion: its
    ``publication_state`` / ``published_exits`` are only cross-checked against
    this controller-bound ledger.

    ``completed_publications`` must be an **actual list** -- including when it
    is empty.  A missing key, an explicit ``null`` and any other malformed value
    are all reported as a finding: unavailable or malformed publication state
    may never be interpreted as an authoritative declaration that nothing has
    been published.
    """
    completed_exits: set = set()
    completed_pieces: Dict[str, set] = {name: set() for name in PUBLIC_EXITS}
    authoritative: Dict[str, List[Dict[str, Any]]] = {name: [] for name in PUBLIC_EXITS}
    if not isinstance(approval, dict) or "completed_publications" not in approval:
        out.append(
            finding(
                "controller-completed-publications-malformed",
                "the digest-pinned controller approval carries no completed_publications ledger; missing publication "
                "state may never be read as an authoritative empty ledger",
            )
        )
        return completed_exits, completed_pieces, authoritative
    records = approval["completed_publications"]
    if not isinstance(records, list):
        out.append(
            finding(
                "controller-completed-publications-malformed",
                f"completed_publications must be a list of records, got {records!r}; a null or malformed ledger is "
                "never coerced to an empty one",
            )
        )
        return completed_exits, completed_pieces, authoritative

    release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}
    approved_tag = release.get("tag")
    approved_tree = release.get("tree_sha")
    approved_attempt = release.get("attempt")
    started: Optional[datetime] = None
    raw_start = approval.get("attempt_started_at")
    if isinstance(raw_start, str):
        try:
            started = parse_utc(raw_start)
        except ValueError:
            started = None

    approved_digests = _approved_publication_digests(manifest)
    installers = manifest_installer_index(manifest)
    seen: set = set()
    for index, record in enumerate(records):
        where = f"controller approval completed_publications[{index}]"
        if not _require_keys(
            record,
            COMPLETED_PUBLICATION_KEYS,
            where,
            out,
            code="controller-completed-publication-malformed",
        ):
            continue
        exit_name = record["exit"]
        if not isinstance(exit_name, str) or exit_name not in PUBLIC_EXITS:
            out.append(
                finding("controller-completed-publication-malformed", f"{where}: unknown exit {exit_name!r}")
            )
            continue
        piece = record.get("piece")
        if exit_name == "installer-upload":
            if not isinstance(piece, str) or piece not in INSTALLER_PIECES.values():
                out.append(
                    finding(
                        "controller-completed-publication-malformed",
                        f"{where}: an installer completion must name the published piece "
                        f"{sorted(INSTALLER_PIECES.values())}, got {piece!r}",
                    )
                )
                continue
        elif piece is not None:
            out.append(
                finding(
                    "controller-completed-publication-malformed",
                    f"{where}: {exit_name!r} publishes no piece but names {piece!r}",
                )
            )
            continue
        if record["release_tag"] != approved_tag:
            out.append(
                finding(
                    "controller-completed-publication-unbound",
                    f"{where}: release_tag {record['release_tag']!r} != the approved {approved_tag!r}",
                )
            )
            continue
        if record["tree_sha"] != approved_tree:
            out.append(
                finding(
                    "controller-completed-publication-unbound",
                    f"{where}: tree_sha {record['tree_sha']!r} != the approved {approved_tree!r}",
                )
            )
            continue
        # The authoritative attempt must itself be a strict positive integer
        # before it may be compared: ``True == 1`` and ``1.0 == 1`` under
        # ordinary Python equality, so a malformed controller record could
        # otherwise satisfy the approved attempt without carrying one.
        if not is_positive_int(record["attempt"]):
            out.append(
                finding(
                    "controller-completed-publication-attempt-mismatch",
                    f"{where}: attempt {record['attempt']!r} is not a positive integer; an authoritative completion "
                    "record must name the attempt it completed as an integer",
                )
            )
            continue
        if record["attempt"] != approved_attempt:
            out.append(
                finding(
                    "controller-completed-publication-attempt-mismatch",
                    f"{where}: attempt {record['attempt']!r} != the approved attempt {approved_attempt!r}",
                )
            )
            continue
        digest = record["artifact_digest"]
        if not is_sha256(digest):
            out.append(
                finding("controller-completed-publication-malformed", f"{where}: artifact_digest must be 64-hex")
            )
            continue
        if exit_name == "installer-upload":
            expected = installers.get(piece, {}).get("sha256") if isinstance(installers.get(piece), dict) else None
            if digest != expected:
                out.append(
                    finding(
                        "controller-completed-publication-artifact-unapproved",
                        f"{where}: {digest} is not the manifest-approved digest {expected!r} for {piece!r}",
                    )
                )
                continue
        elif digest not in approved_digests.get(exit_name, set()):
            out.append(
                finding(
                    "controller-completed-publication-artifact-unapproved",
                    f"{where}: {digest} is not an artifact digest the manifest approves for {exit_name!r}",
                )
            )
            continue
        completed_at = _check_timestamp(
            record["completed_at"], where, "controller-completed-publication-malformed", out
        )
        if completed_at is None:
            continue
        if started is not None and completed_at < started:
            out.append(
                finding(
                    "controller-completed-publication-stale",
                    f"{where}: completed_at {record['completed_at']} predates the authorized attempt start "
                    f"{format_utc(started)}",
                )
            )
            continue
        if completed_at > now:
            out.append(
                finding(
                    "controller-completed-publication-future",
                    f"{where}: completed_at {record['completed_at']} is after the evaluation instant "
                    f"{format_utc(now)}",
                )
            )
            continue
        key = (exit_name, piece)
        if key in seen:
            out.append(
                finding("controller-completed-publication-duplicate", f"{where}: {key!r} is recorded twice")
            )
            continue
        seen.add(key)
        completed_pieces[exit_name].add(piece)
        authoritative[exit_name].append(record)

    for exit_name in PUBLIC_EXITS:
        pieces = completed_pieces[exit_name]
        if exit_name == "installer-upload":
            if set(INSTALLER_PIECES.values()) <= pieces:
                completed_exits.add(exit_name)
        elif None in pieces:
            completed_exits.add(exit_name)
    return completed_exits, completed_pieces, authoritative


def required_qualification_scopes(requested: Sequence[str]) -> List[Tuple[str, str, str]]:
    """The profile-qualification scopes a requested exit set must be backed by."""
    channels: set = set()
    for name in requested:
        policy = PUBLIC_EXITS.get(name)
        if policy is None:
            continue
        channel = policy["channel"]
        if channel is None:
            channels.update(CHANNELS)
        else:
            channels.add(channel)
    return [
        (ENABLED_PHASE, channel, platform)
        for channel in CHANNELS
        if channel in channels
        for platform in PLATFORMS
    ]


def profile_qualification_findings(
    approval: Any,
    *,
    manifest: Dict[str, Any],
    requested: Sequence[str],
    now: datetime,
    out: List[Dict[str, Any]],
) -> None:
    """Every requested release scope needs a digest-pinned qualification receipt."""
    required = required_qualification_scopes(requested)
    if not required:
        return
    records = approval.get("profile_qualifications") if isinstance(approval, dict) else None
    if not isinstance(records, list):
        out.append(
            finding(
                "profile-qualification-malformed",
                "controller approval profile_qualifications must be a list of receipts",
            )
        )
        return
    release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}
    started: Optional[datetime] = None
    raw_start = approval.get("attempt_started_at")
    if isinstance(raw_start, str):
        try:
            started = parse_utc(raw_start)
        except ValueError:
            started = None

    by_scope: Dict[str, List[Tuple[str, Any]]] = {}
    for index, record in enumerate(records):
        where = f"controller approval profile_qualifications[{index}]"
        if not _require_keys(
            record, PROFILE_QUALIFICATION_KEYS, where, out, code="profile-qualification-malformed"
        ):
            continue
        scope = record["scope"]
        if not isinstance(scope, str):
            out.append(finding("profile-qualification-malformed", f"{where}: scope must be a string"))
            continue
        by_scope.setdefault(scope, []).append((where, record))

    for phase, channel, platform in required:
        key = scope_key(phase, channel, platform)
        entries = by_scope.get(key, [])
        if not entries:
            out.append(
                finding(
                    "profile-qualification-missing",
                    f"{key}: the controller approval records no profile-qualification prerequisite receipt for "
                    "this release scope; production admission never accepts candidate-supplied qualification",
                )
            )
            continue
        if len(entries) > 1:
            out.append(
                finding("profile-qualification-duplicate", f"{key}: {len(entries)} qualification receipts supplied")
            )
        where, record = entries[0]
        if (
            record["release_tag"] != release.get("tag")
            or record["tree_sha"] != release.get("tree_sha")
            or record["attempt"] != release.get("attempt")
        ):
            out.append(
                finding(
                    "profile-qualification-unbound",
                    f"{key}: the receipt names {record['release_tag']!r}/{record['tree_sha']!r}/"
                    f"{record['attempt']!r} but the approved release is {release.get('tag')!r}/"
                    f"{release.get('tree_sha')!r}/{release.get('attempt')!r}",
                )
            )
            continue
        if not is_sha256(record["evidence_digest"]):
            out.append(finding("profile-qualification-malformed", f"{key}: evidence_digest must be 64-hex"))
            continue
        qualified_at = _check_timestamp(record["qualified_at"], where, "profile-qualification-malformed", out)
        if qualified_at is None:
            continue
        if started is not None and qualified_at < started:
            out.append(
                finding(
                    "profile-qualification-stale",
                    f"{key}: qualified_at {record['qualified_at']} predates the authorized attempt start "
                    f"{format_utc(started)}",
                )
            )
            continue
        if qualified_at > now:
            out.append(
                finding(
                    "profile-qualification-future",
                    f"{key}: qualified_at {record['qualified_at']} is after the evaluation instant "
                    f"{format_utc(now)}",
                )
            )


def controller_approved_closures(approval: Any, out: List[Dict[str, Any]]) -> Dict[str, Dict[str, Any]]:
    """Per-scope approved dependency closures carried by the controller approval."""
    result: Dict[str, Dict[str, Any]] = {}
    raw = approval.get("approved_profile_closures") if isinstance(approval, dict) else None
    if not isinstance(raw, dict):
        out.append(
            finding(
                "profile-approved-closure-schema",
                "controller approval approved_profile_closures must be an object keyed by scope",
            )
        )
        return result
    for scope, entry in raw.items():
        if not isinstance(scope, str) or not isinstance(entry, dict):
            out.append(
                finding("profile-approved-closure-schema", f"approved_profile_closures[{scope!r}] is malformed")
            )
            continue
        closure = entry.get("closure")
        digest = entry.get("closure_digest")
        if not isinstance(closure, list) or not closure or any(not isinstance(item, str) for item in closure):
            out.append(
                finding(
                    "profile-approved-closure-schema",
                    f"approved_profile_closures[{scope!r}].closure must be a non-empty list of names",
                )
            )
            continue
        if not is_sha256(digest):
            out.append(
                finding(
                    "profile-approved-closure-schema",
                    f"approved_profile_closures[{scope!r}].closure_digest must be 64-hex",
                )
            )
            continue
        if digest != digest_obj(sorted(closure)):
            out.append(
                finding(
                    "profile-approved-closure-unbound",
                    f"approved_profile_closures[{scope!r}].closure_digest does not bind its own closure",
                )
            )
            continue
        result[scope] = {"closure": list(closure), "closure_digest": digest}
    return result


def controller_empty_inventory_authorized(
    approval: Any,
    *,
    manifest: Dict[str, Any],
    roster: Dict[str, Any],
    now: datetime,
    out: List[Dict[str, Any]],
) -> bool:
    """Whether the digest-pinned controller approval authorises a zero-host inventory.

    The decision must live inside the controller approval (never in the
    candidate-supplied manifest), must bind the inventory identity and roster
    generation, must carry the controller's own ``expected_host_count == 0``
    denominator and must still be inside its validity window.
    """
    policy = approval.get("empty_inventory_policy") if isinstance(approval, dict) else None
    if policy is None:
        return False
    if not _require_keys(
        policy,
        EMPTY_INVENTORY_POLICY_KEYS,
        "controller approval empty_inventory_policy",
        out,
        code="controller-empty-inventory-policy-malformed",
    ):
        return False
    if policy["authorized"] is not True:
        out.append(
            finding(
                "controller-empty-inventory-policy-malformed",
                "empty_inventory_policy.authorized must be true when the policy is present",
            )
        )
        return False
    if not is_identifier(policy["authorizer"]):
        out.append(
            finding(
                "controller-empty-inventory-policy-malformed",
                "empty_inventory_policy.authorizer must be an identifier",
            )
        )
        return False
    if not isinstance(policy["reason"], str) or not policy["reason"].strip():
        out.append(
            finding(
                "controller-empty-inventory-policy-malformed",
                "empty_inventory_policy.reason must be a non-empty string",
            )
        )
        return False
    if policy["policy_generation"] != POLICY_GENERATION:
        out.append(
            finding(
                "controller-empty-inventory-policy-malformed",
                f"empty_inventory_policy policy generation {policy['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )
        return False
    inventory = manifest.get("managed_inventory") if isinstance(manifest.get("managed_inventory"), dict) else {}
    if policy["inventory_id"] != inventory.get("inventory_id"):
        out.append(
            finding(
                "controller-empty-inventory-policy-unbound",
                f"empty_inventory_policy binds inventory {policy['inventory_id']!r}, the manifest approves "
                f"{inventory.get('inventory_id')!r}",
            )
        )
        return False
    if policy["roster_generation"] != inventory.get("roster_generation"):
        out.append(
            finding(
                "controller-empty-inventory-policy-unbound",
                f"empty_inventory_policy binds roster generation {policy['roster_generation']!r}, the manifest "
                f"approves {inventory.get('roster_generation')!r}",
            )
        )
        return False
    denominator = approval.get("expected_host_count")
    if not is_non_negative_int(denominator) or denominator != 0:
        out.append(
            finding(
                "controller-empty-inventory-policy-denominator",
                f"the empty-inventory policy is only valid when the controller approved expected_host_count == 0, "
                f"got {denominator!r}",
            )
        )
        return False
    expires = _check_timestamp(
        policy["expires_at"], "controller approval empty_inventory_policy", "controller-approval-timestamp", out
    )
    if expires is None:
        return False
    if now > expires:
        out.append(
            finding(
                "controller-empty-inventory-policy-expired",
                f"the controller empty-inventory policy expired at {policy['expires_at']}",
            )
        )
        return False
    hosts = roster.get("roster") if isinstance(roster, dict) else None
    if not isinstance(hosts, list) or hosts:
        out.append(
            finding(
                "controller-empty-inventory-policy-unbound",
                "the controller policy authorises a zero-host inventory but the submitted roster is not empty",
            )
        )
        return False
    return True


def controller_approval_findings(
    approval: Any,
    *,
    now: datetime,
    manifest: Dict[str, Any],
    roster: Dict[str, Any],
    mode: str,
    attestation: Optional[str],
    expected_digest: Optional[str] = None,
    check_roster: bool = True,
) -> List[Dict[str, Any]]:
    """Validate the external, protected controller approval reference.

    The manifest digest, the roster digest, the expected host count, the
    authoritative completed publications, the profile-qualification receipts and
    the approved per-scope closures are all bound here, so a self-recomputed
    manifest digest, a relocated sample roster or a candidate-asserted
    publication ledger can never set ``production_authorized``.

    Because this guard cannot perform the release-day signature verification
    itself (DEP-SQR-*), production admission additionally requires the protected
    environment to supply **both** ``SQR74_CONTROLLER_APPROVAL_REF`` and
    ``SQR74_CONTROLLER_APPROVAL_DIGEST``.  The reference names the approval; the
    external canonical digest authenticates its contents.
    """
    out: List[Dict[str, Any]] = []
    if not _require_keys(
        approval,
        (
            "schema",
            "synthetic",
            "controller",
            "controller_key_id",
            "policy_generation",
            "approval_id",
            "attempt",
            "attempt_started_at",
            "issued_at",
            "expires_at",
            "manifest_approval_digest",
            "roster_digest",
            "expected_host_count",
            "verification",
            "completed_publications",
            "profile_qualifications",
            "approved_profile_closures",
        ),
        "controller approval",
        out,
        code="controller-approval-schema",
    ):
        return out
    if approval["schema"] != SCHEMA_CONTROLLER_APPROVAL:
        out.append(
            finding("controller-approval-schema", f"controller approval schema must be {SCHEMA_CONTROLLER_APPROVAL!r}")
        )
    if approval["controller"] != CONTROLLER_ID:
        out.append(
            finding(
                "controller-approval-controller",
                f"controller approval controller {approval['controller']!r} != {CONTROLLER_ID!r}",
            )
        )
    if approval["controller_key_id"] not in CONTROLLER_KEY_IDS:
        out.append(
            finding(
                "controller-approval-controller",
                f"controller approval key {approval['controller_key_id']!r} is not a pinned key id",
            )
        )
    if approval["policy_generation"] != POLICY_GENERATION:
        out.append(
            finding(
                "controller-approval-policy-generation",
                f"controller approval policy generation {approval['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )
    if approval["synthetic"] is not False:
        out.append(
            finding(
                "controller-approval-synthetic",
                "a controller approval reference may never be synthetic",
            )
        )
    if not is_identifier(approval["approval_id"]):
        out.append(finding("controller-approval-schema", "approval_id must be an identifier"))

    release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}
    if approval["attempt"] != release.get("attempt"):
        out.append(
            finding(
                "controller-approval-attempt-mismatch",
                f"controller approval attempt {approval['attempt']!r} != the approved attempt {release.get('attempt')!r}",
            )
        )
    issued = _check_timestamp(approval["issued_at"], "controller approval issued_at", "controller-approval-timestamp", out)
    expires = _check_timestamp(approval["expires_at"], "controller approval expires_at", "controller-approval-timestamp", out)
    started = _check_timestamp(
        approval["attempt_started_at"], "controller approval attempt_started_at", "controller-approval-timestamp", out
    )
    if issued is not None and expires is not None and expires <= issued:
        out.append(finding("controller-approval-timestamp", "expires_at must be after issued_at"))
    if issued is not None and issued > now:
        out.append(
            finding(
                "controller-approval-not-yet-valid",
                f"the controller approval is issued at {approval['issued_at']}, after {format_utc(now)}",
            )
        )
    if expires is not None and now > expires:
        out.append(finding("controller-approval-expired", f"the controller approval expired at {approval['expires_at']}"))
    if started is not None and release.get("attempt_started_at") != approval["attempt_started_at"]:
        out.append(
            finding(
                "controller-approval-window-mismatch",
                f"controller approval attempt_started_at {approval['attempt_started_at']} != the manifest's "
                f"{release.get('attempt_started_at')!r}",
            )
        )
    if started is not None and started > now:
        out.append(
            finding(
                "controller-approval-not-yet-valid",
                f"the approved attempt starts at {approval['attempt_started_at']}, after {format_utc(now)}",
            )
        )

    if not is_sha256(approval["manifest_approval_digest"]):
        out.append(finding("controller-approval-schema", "manifest_approval_digest must be 64-hex"))
    elif approval["manifest_approval_digest"] != manifest.get("approval_digest"):
        out.append(
            finding(
                "controller-approval-manifest-unbound",
                f"the controller approval binds manifest digest {approval['manifest_approval_digest']} but the "
                f"supplied manifest carries {manifest.get('approval_digest')!r}",
            )
        )
    if not is_sha256(approval["roster_digest"]):
        out.append(finding("controller-approval-schema", "roster_digest must be 64-hex"))
    elif check_roster and approval["roster_digest"] != roster_digest(roster):
        out.append(
            finding(
                "controller-approval-roster-unbound",
                f"the controller approval binds roster digest {approval['roster_digest']} but the supplied roster "
                f"digests to {roster_digest(roster)}",
            )
        )
    hosts = roster.get("roster") if isinstance(roster, dict) else None
    host_count = len(hosts) if isinstance(hosts, list) else -1
    if not is_non_negative_int(approval["expected_host_count"]):
        out.append(finding("controller-approval-schema", "expected_host_count must be a non-negative integer"))
    elif check_roster and approval["expected_host_count"] != host_count:
        out.append(
            finding(
                "controller-approval-host-count-mismatch",
                f"the controller approved {approval['expected_host_count']} managed hosts, the roster carries {host_count}",
            )
        )

    if mode == "production":
        # The accepted handover execution evidence is bound here, so a candidate
        # can never re-serialise a different receipt set (or a contradictory
        # receipt-set classification) under an unchanged controller approval.
        expected_receipt_set = approval.get("handover_receipt_set_digest")
        if not is_sha256(expected_receipt_set):
            out.append(
                finding(
                    "controller-handover-receipt-set-unbound",
                    "production admission requires the digest-pinned controller approval to carry the canonical "
                    "64-hex handover_receipt_set_digest of the accepted execution evidence; the submitted receipt "
                    "set must never supply its own execution assertions",
                )
            )
        # Per-piece installer GO decisions are controller-owned: the candidate
        # bundle may never assert which script a GO was issued for, which digest
        # it approves, when it expires or whether it was withdrawn.
        decisions = approval.get("installer_go_decisions")
        if not isinstance(decisions, dict):
            out.append(
                finding(
                    "controller-installer-go-decisions-missing",
                    "production admission requires the digest-pinned controller approval to carry the per-piece "
                    "installer_go_decisions map; a candidate-owned GO never authorises an installer upload",
                )
            )
        else:
            for filename in INSTALLER_PIECES.values():
                entry = decisions.get(filename)
                if not _require_keys(
                    entry,
                    INSTALLER_GO_DECISION_KEYS,
                    f"controller approval installer_go_decisions[{filename!r}]",
                    out,
                    code="controller-installer-go-decision-malformed",
                ):
                    continue
                if entry["piece"] != filename:
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}] names piece "
                            f"{entry['piece']!r}; a decision may never be keyed to another installer",
                        )
                    )
                if not is_identifier(entry["approval_id"]):
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}]: approval_id must be an "
                            "identifier",
                        )
                    )
                if not is_identifier(entry["permit_id"]):
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}]: permit_id must be an "
                            "identifier",
                        )
                    )
                if not is_sha256(entry["artifact_digest"]):
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}]: artifact_digest must be "
                            "64-hex",
                        )
                    )
                if not is_positive_int(entry["attempt"]):
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}]: attempt must be a positive "
                            "integer",
                        )
                    )
                if not isinstance(entry["withdrawn"], bool):
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}]: withdrawn must be a boolean",
                        )
                    )
                categories = entry["receipt_categories"]
                if not isinstance(categories, list) or any(not isinstance(item, str) for item in categories):
                    out.append(
                        finding(
                            "controller-installer-go-decision-malformed",
                            f"controller approval installer_go_decisions[{filename!r}]: receipt_categories must be a "
                            "list of names",
                        )
                    )
                _check_timestamp(
                    entry["expires_at"],
                    f"controller approval installer_go_decisions[{filename!r}]",
                    "controller-installer-go-decision-malformed",
                    out,
                )
            for unknown in sorted(set(decisions) - set(INSTALLER_PIECES.values())):
                out.append(
                    finding(
                        "controller-installer-go-decision-malformed",
                        f"controller approval installer_go_decisions names unknown piece {unknown!r}",
                    )
                )

    verification = approval["verification"]
    if not _require_keys(
        verification,
        ("method", "reference", "verified_at", "attested_by"),
        "controller approval verification",
        out,
        code="controller-approval-schema",
    ):
        return out
    if verification["method"] not in CONTROLLER_VERIFICATION_METHODS:
        out.append(
            finding(
                "controller-approval-verification",
                f"verification method {verification['method']!r} is not one of {list(CONTROLLER_VERIFICATION_METHODS)}",
            )
        )
    reference = verification["reference"]
    if not is_identifier(reference):
        out.append(finding("controller-approval-verification", "verification.reference must be an identifier"))
    if not is_identifier(verification["attested_by"]):
        out.append(finding("controller-approval-verification", "verification.attested_by must be an identifier"))
    verified_at = _check_timestamp(
        verification["verified_at"], "controller approval verification.verified_at", "controller-approval-timestamp", out
    )
    if verified_at is not None and verified_at > now:
        out.append(
            finding(
                "controller-approval-not-yet-valid",
                f"the controller verification is dated {verification['verified_at']}, after {format_utc(now)}",
            )
        )
    if mode == "production":
        if not attestation:
            out.append(
                finding(
                    "controller-approval-not-attested",
                    f"the protected environment must attest the verification through {CONTROLLER_ATTESTATION_ENV}; "
                    "a candidate-supplied reference never authorises a production upload",
                )
            )
        elif is_identifier(reference) and attestation != reference:
            out.append(
                finding(
                    "controller-approval-not-attested",
                    f"{CONTROLLER_ATTESTATION_ENV}={attestation!r} does not attest verification reference {reference!r}",
                )
            )
        # The reference alone never authenticates the approval's contents: the
        # protected environment must also publish the canonical digest of the
        # exact document it verified.
        if not expected_digest:
            out.append(
                finding(
                    "controller-approval-digest-missing",
                    f"the protected environment must publish the canonical approval digest through "
                    f"{CONTROLLER_DIGEST_ENV}; a reference alone never authenticates the approval contents",
                )
            )
        elif not is_sha256(expected_digest):
            out.append(
                finding(
                    "controller-approval-digest-malformed",
                    f"{CONTROLLER_DIGEST_ENV}={expected_digest!r} is not a lowercase 64-hex SHA-256 digest",
                )
            )
        else:
            actual = controller_approval_digest(approval)
            if actual != expected_digest:
                out.append(
                    finding(
                        "controller-approval-digest-mismatch",
                        f"{CONTROLLER_DIGEST_ENV}={expected_digest} does not bind this approval document, whose "
                        f"canonical SHA-256 is {actual}; a re-serialised approval under an unchanged reference is "
                        "never authorised",
                    )
                )
    return out


def local_handover_fixture_digests() -> Dict[str, str]:
    """Digest of this repository's own vector fixtures, per kind."""
    return {kind: sha256_file(REPO_ROOT / HANDOVER_FIXTURES[kind]) for kind in HANDOVER_KINDS}


# --------------------------------------------------------------------------- #
# Handover receipts — one strict validator for emission, revalidation and
# public admission
# --------------------------------------------------------------------------- #


def approved_handover_command(command: Any) -> bool:
    """True only for the exact prescribed SQR-74 comparison invocation.

    The task card pins one command, including the ``test-upgrade`` feature, the
    selected storage features, ``--no-default-features``, ``--retries 0``,
    ``--no-tests=fail`` and ``--success-output immediate``.  An abbreviated
    command, ``--retries 2``, a dropped mandatory option or a reordered flag is
    refused, because none of those proves the prescribed comparison ran.
    """
    return handover_command_findings(command) == []


def handover_command_findings(command: Any, *, where: str = "command") -> List[Dict[str, Any]]:
    """Explain exactly why a recorded command is not the prescribed one."""
    out: List[Dict[str, Any]] = []
    if not isinstance(command, list) or not command or any(not isinstance(item, str) for item in command):
        return [finding("handover-command-not-approved", f"{where}: the real comparison command is not recorded")]
    for token in command:
        if token in FORBIDDEN_HANDOVER_FLAGS:
            out.append(
                finding(
                    "handover-command-not-approved",
                    f"{where}: {token!r} may skip, filter or list instead of running the comparison",
                )
            )
    for option, value in MANDATORY_HANDOVER_OPTIONS:
        if option not in command:
            out.append(
                finding("handover-command-not-approved", f"{where}: the mandatory option {option!r} is missing")
            )
            continue
        if value is not None:
            index = command.index(option)
            if index + 1 >= len(command) or command[index + 1] != value:
                out.append(
                    finding(
                        "handover-command-not-approved",
                        f"{where}: {option} must be {value!r}, got "
                        f"{command[index + 1] if index + 1 < len(command) else None!r}",
                    )
                )
    if tuple(command) != PRESCRIBED_HANDOVER_ARGV:
        out.append(
            finding(
                "handover-command-not-approved",
                f"{where}: {command!r} is not the prescribed invocation {list(PRESCRIBED_HANDOVER_ARGV)!r}",
            )
        )
    return out


HANDOVER_RECEIPT_KEYS = (
    "kind",
    "cf_sha",
    "attempt",
    "client_fixture",
    "backend_fixture",
    "client_fixture_sha256",
    "backend_fixture_sha256",
    "command",
    "command_exit_code",
    "observed_at",
    "evidence",
    # Mandatory and strictly boolean: a missing classification must never
    # default to ``False``, because a defaulted nonsynthetic receipt would be
    # admitted by production revalidation without ever having been classified.
    "synthetic",
)


def validate_handover_receipt(
    receipt: Any,
    *,
    where: str,
    pinned_cf_sha: str,
    attempt: int,
    window_start: datetime,
    window_end: datetime,
    approved_fixtures: Dict[str, Dict[str, Any]],
    allow_synthetic: bool,
    not_before: Optional[datetime] = None,
) -> List[Dict[str, Any]]:
    """The single strict validator used by emission, revalidation and admission."""
    out: List[Dict[str, Any]] = []
    if not _require_keys(receipt, HANDOVER_RECEIPT_KEYS, where, out, code="handover-receipt-malformed"):
        return out

    kind = receipt["kind"]
    if not isinstance(kind, str) or kind not in HANDOVER_KINDS:
        out.append(finding("handover-kind-unknown", f"{where}: unknown receipt kind {kind!r}"))
        return out

    synthetic = receipt["synthetic"]
    if not isinstance(synthetic, bool):
        out.append(finding("handover-receipt-malformed", f"{where}: synthetic must be a boolean"))
        # Fail closed: an unclassifiable receipt is treated as synthetic so it
        # can never satisfy a production admission.
        synthetic = True
    if synthetic and not allow_synthetic:
        out.append(
            finding("handover-synthetic-receipt", f"{where}: a synthetic receipt never authorises a public release")
        )

    if receipt["cf_sha"] != pinned_cf_sha:
        out.append(
            finding("handover-cf-mismatch", f"{where}: receipt cf_sha {receipt['cf_sha']!r} != pinned {pinned_cf_sha!r}")
        )
    if not is_positive_int(receipt["attempt"]) or receipt["attempt"] != attempt:
        out.append(
            finding("handover-attempt-mismatch", f"{where}: receipt attempt {receipt['attempt']!r} != round attempt {attempt}")
        )

    pinned = approved_fixtures.get(kind)
    if pinned is None:
        out.append(finding("handover-fixture-unknown", f"{where}: no approved fixture identity for {kind!r}"))
    else:
        if receipt["client_fixture"] != pinned["client"] or receipt["backend_fixture"] != pinned["backend"]:
            out.append(
                finding(
                    "handover-fixture-unknown",
                    f"{where}: receipt names {receipt['client_fixture']!r}/{receipt['backend_fixture']!r}, "
                    f"the approved pair is {pinned['client']!r}/{pinned['backend']!r}",
                )
            )
        for field in ("client_fixture_sha256", "backend_fixture_sha256"):
            value = receipt[field]
            if not is_sha256(value):
                out.append(finding("handover-digest-malformed", f"{where}: {field} {value!r} is malformed"))
            elif value != pinned["sha256"]:
                out.append(
                    finding(
                        "handover-fixture-digest-mismatch",
                        f"{where}: {field} {value} != the approved fixture digest {pinned['sha256']}",
                    )
                )
    if receipt["client_fixture_sha256"] != receipt["backend_fixture_sha256"]:
        out.append(finding("handover-fixture-digest-mismatch", f"{where}: client and backend fixtures differ"))

    command = receipt["command"]
    if not isinstance(command, list) or not command or any(not isinstance(item, str) for item in command):
        out.append(finding("handover-receipt-malformed", f"{where}: the real comparison command is not recorded"))
    elif not synthetic:
        out.extend(handover_command_findings(command, where=f"{where}.command"))

    if receipt["command_exit_code"] != 0:
        out.append(finding("handover-command-failed", f"{where}: the comparison exited {receipt['command_exit_code']!r}"))

    evidence = receipt["evidence"]
    if not _require_keys(
        evidence,
        ("comparisons_run", "skipped", "filtered", "exit_code"),
        f"{where}.evidence",
        out,
        code="handover-evidence-malformed",
    ):
        return out
    for field in ("comparisons_run", "skipped", "filtered", "exit_code"):
        if not is_non_negative_int(evidence[field]):
            out.append(finding("handover-evidence-malformed", f"{where}: evidence.{field} must be a non-negative integer"))
            return out
    if evidence["comparisons_run"] != 1:
        out.append(
            finding(
                "handover-evidence-not-exactly-once",
                f"{where}: the {kind} comparison ran {evidence['comparisons_run']} times, expected exactly once",
            )
        )
    if evidence["skipped"] != 0:
        out.append(finding("handover-comparison-skipped", f"{where}: {evidence['skipped']} {kind} comparisons were skipped"))
    if evidence["filtered"] != 0:
        out.append(finding("handover-comparison-filtered", f"{where}: {evidence['filtered']} {kind} comparisons were filtered out"))
    if evidence["exit_code"] != 0:
        out.append(finding("handover-command-failed", f"{where}: the comparison evidence records exit {evidence['exit_code']}"))

    observed = _check_timestamp(receipt["observed_at"], where, "handover-receipt-malformed", out)
    if observed is not None and not (window_start <= observed <= window_end):
        out.append(
            finding(
                "handover-observation-outside-window",
                f"{where}: observed_at {receipt['observed_at']} is outside "
                f"[{format_utc(window_start)}, {format_utc(window_end)}]",
            )
        )
    if observed is not None and not_before is not None and observed < not_before:
        out.append(
            finding(
                "handover-observation-predates-manifest",
                f"{where}: observed_at {receipt['observed_at']} predates the controller manifest issuance "
                f"{format_utc(not_before)}; evidence from before this approval can never satisfy it",
            )
        )
    return out


def receipt_set_classification_findings(
    receipts: Any,
    declared: Any,
    *,
    where: str,
    allow_synthetic: bool,
) -> List[Dict[str, Any]]:
    """The receipt *set* classification must be a strict boolean agreeing with every receipt.

    A missing or non-boolean set-level classification may never default to
    nonsynthetic, a set that disagrees with one of its own receipts is
    contradictory provenance, and a set classified synthetic never authorises a
    public release.
    """
    out: List[Dict[str, Any]] = []
    if not isinstance(declared, bool):
        out.append(
            finding(
                "handover-receipt-set-classification-malformed",
                f"{where}: synthetic must be a strict boolean; a missing or non-boolean receipt-set classification "
                "may never default to nonsynthetic",
            )
        )
        set_synthetic = True
    else:
        set_synthetic = declared
    if isinstance(receipts, list):
        for index, receipt in enumerate(receipts):
            value = receipt.get("synthetic") if isinstance(receipt, dict) else None
            if not isinstance(value, bool):
                # Already reported per receipt by ``validate_handover_receipt``.
                continue
            if value != set_synthetic:
                out.append(
                    finding(
                        "handover-receipt-set-classification-contradictory",
                        f"{where}.receipts[{index}] is classified synthetic={value!r} but the receipt set declares "
                        f"synthetic={set_synthetic!r}",
                    )
                )
    if set_synthetic and not allow_synthetic:
        out.append(
            finding(
                "handover-synthetic-receipt-set",
                f"{where}: a receipt set classified synthetic never authorises a public release",
            )
        )
    return out


def handover_receipt_set_digest_findings(
    receipts: Any,
    controller_approval: Any,
    *,
    where: str,
) -> List[Dict[str, Any]]:
    """Production admission binds the accepted execution evidence to the controller."""
    expected = controller_approval.get("handover_receipt_set_digest") if isinstance(controller_approval, dict) else None
    if not is_sha256(expected):
        return [
            finding(
                "handover-receipt-set-digest-missing",
                f"{where}: production admission requires the digest-pinned controller approval to carry the canonical "
                "64-hex handover_receipt_set_digest of the accepted execution evidence",
            )
        ]
    actual = handover_receipt_set_digest(receipts)
    if actual != expected:
        return [
            finding(
                "handover-receipt-set-digest-mismatch",
                f"{where}: the submitted receipt set digests to {actual} but the digest-pinned controller approval "
                f"binds {expected}; altered execution evidence or a contradictory classification is never admitted",
            )
        ]
    return []


def handover_receipt_findings(
    doc: Any,
    *,
    pinned_cf_sha: str,
    attempt: int,
    window_start: datetime,
    window_end: datetime,
    approved_fixtures: Dict[str, Dict[str, Any]],
    allow_synthetic: bool,
    not_before: Optional[datetime] = None,
    controller_approval: Optional[Dict[str, Any]] = None,
    mode: str = "replay",
) -> List[Dict[str, Any]]:
    findings: List[Dict[str, Any]] = []
    if not isinstance(doc, dict) or doc.get("schema") != SCHEMA_HANDOVER_RECEIPTS:
        return [finding("handover-schema", f"receipt set schema must be {SCHEMA_HANDOVER_RECEIPTS!r}")]
    if doc.get("cf_sha") != pinned_cf_sha:
        findings.append(
            finding("handover-cf-mismatch", f"receipt set cf_sha {doc.get('cf_sha')!r} != pinned {pinned_cf_sha!r}")
        )
    if "attempt" not in doc:
        findings.append(finding("handover-schema", "the receipt set records no top-level attempt"))
    elif not is_positive_int(doc["attempt"]):
        findings.append(
            finding(
                "handover-attempt-mismatch",
                f"receipt set attempt {doc['attempt']!r} is not a positive integer; a boolean or malformed attempt "
                "may never satisfy the authorized attempt",
            )
        )
    elif doc["attempt"] != attempt:
        findings.append(
            finding(
                "handover-attempt-mismatch",
                f"receipt set attempt {doc['attempt']!r} != the authorized attempt {attempt!r}",
            )
        )
    receipts = doc.get("receipts")
    if not isinstance(receipts, list):
        return findings + [finding("handover-schema", "receipts must be a list")]
    findings.extend(
        receipt_set_classification_findings(
            receipts, doc.get("synthetic"), where="receipt set", allow_synthetic=allow_synthetic
        )
    )
    if mode == "production":
        findings.extend(
            handover_receipt_set_digest_findings(receipts, controller_approval, where="receipt set")
        )
    counts: Dict[str, int] = {}
    for index, receipt in enumerate(receipts):
        where = f"receipts[{index}]"
        findings.extend(
            validate_handover_receipt(
                receipt,
                where=where,
                pinned_cf_sha=pinned_cf_sha,
                attempt=attempt,
                window_start=window_start,
                window_end=window_end,
                approved_fixtures=approved_fixtures,
                allow_synthetic=allow_synthetic,
                not_before=not_before,
            )
        )
        kind = receipt.get("kind") if isinstance(receipt, dict) else None
        if isinstance(kind, str) and kind in HANDOVER_KINDS:
            counts[kind] = counts.get(kind, 0) + 1
    for kind in HANDOVER_KINDS:
        if counts.get(kind, 0) == 0:
            findings.append(finding("handover-receipt-missing", f"no {kind} receipt for {pinned_cf_sha!r}"))
        elif counts[kind] > 1:
            findings.append(finding("handover-receipt-duplicate", f"{counts[kind]} {kind} receipts for {pinned_cf_sha!r}"))
    return findings


def parse_handover_evidence(stdout: str) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    """Parse the per-comparison evidence lines the wrapped command emits."""
    records: List[Dict[str, Any]] = []
    findings: List[Dict[str, Any]] = []
    for line in stdout.splitlines():
        match = HANDOVER_EVIDENCE_RE.match(line)
        if not match:
            continue
        try:
            record = strict_json_loads(match.group(1))
        except ValueError as exc:
            findings.append(finding("handover-evidence-malformed", f"unparsable evidence line: {exc}"))
            continue
        if not isinstance(record, dict):
            findings.append(finding("handover-evidence-malformed", "an evidence line is not an object"))
            continue
        records.append(record)
    return records, findings


def build_handover_receipts(
    *,
    cf_sha: str,
    attempt: int,
    command: Sequence[str],
    exit_code: int,
    observed_at: str,
    evidence: Dict[str, Dict[str, Any]],
    synthetic: bool,
) -> Dict[str, Any]:
    receipts = []
    for kind in HANDOVER_KINDS:
        digest = sha256_file(REPO_ROOT / HANDOVER_FIXTURES[kind])
        record = evidence.get(kind, {})
        receipts.append(
            {
                "kind": kind,
                "synthetic": bool(synthetic),
                "cf_sha": cf_sha,
                "attempt": attempt,
                "client_fixture": HANDOVER_FIXTURES[kind],
                "backend_fixture": BACKEND_FIXTURES[kind],
                "client_fixture_sha256": digest,
                "backend_fixture_sha256": digest,
                "command": list(command),
                "command_exit_code": exit_code,
                "observed_at": observed_at,
                "evidence": {
                    "comparisons_run": record.get("comparisons_run"),
                    "skipped": record.get("skipped"),
                    "filtered": record.get("filtered"),
                    "exit_code": record.get("exit_code"),
                },
            }
        )
    return {
        "schema": SCHEMA_HANDOVER_RECEIPTS,
        "cf_sha": cf_sha,
        "attempt": attempt,
        "synthetic": bool(synthetic),
        "receipts": receipts,
    }


def frozen_handover_fixtures() -> Dict[str, Dict[str, Any]]:
    digests = local_handover_fixture_digests()
    return {
        kind: {
            "client": HANDOVER_FIXTURES[kind],
            "backend": BACKEND_FIXTURES[kind],
            "sha256": digests[kind],
        }
        for kind in HANDOVER_KINDS
    }


# --------------------------------------------------------------------------- #
# Gate evaluation
# --------------------------------------------------------------------------- #


def _expected_completion_instant(records: Sequence[Any]) -> Tuple[Optional[str], bool]:
    """The authoritative completion instant a candidate record must equal.

    Returns ``(instant, resolved)``.  A single-record exit keeps strict
    field-by-field equality with its one authoritative record.  An aggregate
    exit such as ``installer-upload`` is completed by several independently
    authorized pieces whose completion instants may legitimately differ, so the
    candidate's single aggregate instant is defined as the **latest** parsed UTC
    piece completion.  ``resolved`` is ``False`` when no authoritative instant
    can be established at all, which must fail closed rather than accept an
    unverified completion claim.
    """
    if not isinstance(records, (list, tuple)) or not records:
        return None, False
    if len(records) == 1:
        record = records[0]
        raw = record.get("completed_at") if isinstance(record, dict) else None
        return (raw, True) if isinstance(raw, str) else (None, False)
    instants: List[Tuple[datetime, str]] = []
    for record in records:
        raw = record.get("completed_at") if isinstance(record, dict) else None
        if not isinstance(raw, str):
            return None, False
        try:
            instants.append((parse_utc(raw), raw))
        except ValueError:
            return None, False
    return max(instants, key=lambda item: item[0])[1], True


def _publication_state_findings(
    bundle: Dict[str, Any],
    out: List[Dict[str, Any]],
    *,
    completed: set,
    authoritative: Optional[Dict[str, List[Dict[str, Any]]]] = None,
) -> Dict[str, Any]:
    """Cross-check the candidate's publication claims against the controller ledger.

    The candidate can never *establish* completion.  ``completed`` is derived
    exclusively from ``controller_approval["completed_publications"]``; the
    candidate's ``publication_state`` and ``published_exits`` are only checked
    for contradictions.

    When the candidate *does* supply a completion record, its ``attempt`` and
    ``completed_at`` must equal the corresponding authoritative controller
    record.  A foreign attempt or a contradictory completion timestamp may never
    enter an approved audit trail unnoticed.

    An aggregate exit completed by several independently authorized pieces
    (``installer-upload``) reports a single aggregate instant, which must equal
    the *latest* authoritative piece completion; every other exit keeps strict
    single-record equality.
    """
    records = authoritative if isinstance(authoritative, dict) else {}
    state = bundle["publication_state"]
    if not isinstance(state, dict):
        out.append(finding("publication-state-malformed", "publication_state must be an object"))
        return {}
    for name in sorted(set(state) - set(PUBLIC_EXITS)):
        out.append(finding("unknown-exit", f"publication_state names unknown exit {name!r}"))
    for name in PUBLIC_EXITS:
        entry = state.get(name)
        if entry is None:
            out.append(finding("publication-state-malformed", f"publication_state has no entry for {name}"))
            continue
        if not isinstance(entry, dict) or "status" not in entry:
            out.append(finding("publication-state-malformed", f"publication_state.{name} must be an object with a status"))
            continue
        status = entry["status"]
        if not isinstance(status, str) or status not in ("not-started", "completed"):
            out.append(finding("publication-state-malformed", f"publication_state.{name}: unknown status {status!r}"))
            continue
        if status == "completed" and name not in completed:
            out.append(
                finding(
                    "publication-state-unverified",
                    f"publication_state.{name} claims a completed publication but the digest-pinned controller "
                    "approval records none; a candidate assertion never establishes completion",
                )
            )
        elif status != "completed" and name in completed:
            out.append(
                finding(
                    "publication-state-inconsistent",
                    f"publication_state.{name} is {status!r} but the controller approval records an authoritative "
                    "completed publication",
                )
            )
        if status == "completed" and name in completed:
            # A supplied completion record must agree with the authoritative one
            # field by field -- never merely on the status and the exit name.
            supplied_attempt = entry.get("attempt")
            supplied_completed_at = entry.get("completed_at")
            if not is_positive_int(supplied_attempt):
                out.append(
                    finding(
                        "publication-state-completion-mismatch",
                        f"publication_state.{name} records attempt {supplied_attempt!r}, which is not a positive "
                        "integer; a supplied completion record must name the attempt it completed",
                    )
                )
            if not isinstance(supplied_completed_at, str):
                out.append(
                    finding(
                        "publication-state-completion-mismatch",
                        f"publication_state.{name} records completed_at {supplied_completed_at!r}, which is not a "
                        "canonical UTC instant",
                    )
                )
            for record in records.get(name, []):
                # The authoritative attempt must be a strict positive integer
                # before it may be compared: ``True == 1`` and ``1.0 == 1``
                # under ordinary Python equality.
                record_attempt = record.get("attempt")
                if is_positive_int(supplied_attempt) and (
                    not is_positive_int(record_attempt) or record_attempt != supplied_attempt
                ):
                    out.append(
                        finding(
                            "publication-state-completion-mismatch",
                            f"publication_state.{name} claims completion of attempt {supplied_attempt!r} but the "
                            f"authoritative controller record completes attempt {record_attempt!r}",
                        )
                    )
            if isinstance(supplied_completed_at, str):
                # A single-record exit is compared strictly against its one
                # authoritative record.  An aggregate exit such as
                # ``installer-upload`` is completed by several independently
                # authorized pieces whose completion instants may legitimately
                # differ, so the candidate's single aggregate instant must equal
                # the *latest* authoritative piece completion.
                authoritative_records = records.get(name, [])
                expected_completed_at, aggregate_resolved = _expected_completion_instant(authoritative_records)
                if not aggregate_resolved or expected_completed_at != supplied_completed_at:
                    out.append(
                        finding(
                            "publication-state-completion-mismatch",
                            f"publication_state.{name} claims completion at {supplied_completed_at} but the "
                            f"authoritative controller record completed at {expected_completed_at!r}",
                        )
                    )
    published = bundle["published_exits"]
    if not isinstance(published, list) or any(not isinstance(item, str) for item in published):
        out.append(finding("bundle-schema", "published_exits must be a list of exit names"))
    elif set(published) != completed:
        out.append(
            finding(
                "publication-state-inconsistent",
                f"published_exits {sorted(set(published))} != the controller-approved completed set {sorted(completed)}",
            )
        )
    return state


def _requested_findings(bundle: Dict[str, Any], completed: set, out: List[Dict[str, Any]]) -> List[str]:
    requested = bundle["requested_exits"]
    if not isinstance(requested, list) or any(not isinstance(item, str) for item in requested):
        out.append(finding("bundle-schema", "requested_exits must be a list of exit names"))
        return []
    requested_list = list(requested)
    if not requested_list:
        out.append(finding("no-requested-exit", "the round requests no public exit; a round without a requested action is rejected"))
        return []
    if len(set(requested_list)) != len(requested_list):
        out.append(finding("bundle-schema", "requested_exits contains duplicates"))
    unknown = sorted(set(requested_list) - set(PUBLIC_EXITS))
    if unknown:
        out.append(finding("unknown-exit", f"requested_exits names unknown exits {unknown}"))
    republished = sorted(set(requested_list) & completed)
    if republished:
        out.append(
            finding("exit-already-public", f"{republished} are already published; the release prefix is immutable")
        )
    return requested_list


def _ordering_findings(requested: Sequence[str], completed: set) -> List[Dict[str, Any]]:
    """A prerequisite may only be an authoritative *completed* publication.

    ``completed`` is the controller-bound publication ledger.  Requesting an
    earlier wave is a release plan, not a publication: it never satisfies a
    downstream exit's prerequisite.
    """
    out: List[Dict[str, Any]] = []
    for name in requested:
        if name not in PUBLIC_EXITS:
            continue
        for prerequisite in PUBLIC_EXITS[name]["requires_published"]:
            if prerequisite in completed:
                continue
            out.append(
                finding(
                    "release-ordering",
                    f"{name} may not upload before {prerequisite} is an authoritative controller-recorded completed "
                    f"publication of this attempt; requesting {prerequisite} in the same round is a plan, not a "
                    "publication",
                    name,
                )
            )
    return out


def _satisfied_publications(requested: Sequence[str], completed: set) -> set:
    """Only completed publications satisfy a prerequisite -- never a request."""
    return set(completed)


def evaluate_bundle(
    bundle: Any,
    *,
    now: datetime,
    manifest: Dict[str, Any],
    roster: Dict[str, Any],
    mode: str,
    controller_approval: Optional[Dict[str, Any]] = None,
    attestation: Optional[str] = None,
    expected_digest: Optional[str] = None,
) -> Dict[str, Any]:
    """Evaluate one approval bundle; the verdict is all-or-nothing."""
    findings: List[Dict[str, Any]] = []

    if mode not in ("production", "replay"):
        raise InputError(f"unknown admission mode {mode!r}")

    findings.extend(manifest_findings(manifest, now=now, mode=mode))
    if controller_approval is not None:
        findings.extend(
            controller_approval_findings(
                controller_approval,
                now=now,
                manifest=manifest,
                roster=roster,
                mode=mode,
                attestation=attestation,
                expected_digest=expected_digest,
            )
        )
    elif mode == "production":
        findings.append(
            finding(
                "controller-approval-missing",
                "production admission requires the external protected controller approval reference "
                "(--controller-approval); a self-consistent manifest never authorises a public upload",
            )
        )

    # The authoritative publication ledger comes from the digest-pinned
    # controller approval alone.  A candidate assertion can never establish
    # completion, so the completed set is computed before the bundle is read.
    completed, completed_pieces, authoritative_publications = controller_completed_publications(
        controller_approval if controller_approval is not None else {},
        manifest=manifest,
        now=now,
        out=findings,
    )

    if not isinstance(bundle, dict) or bundle.get("schema") != SCHEMA_BUNDLE:
        findings.append(finding("bundle-schema", f"bundle schema must be {SCHEMA_BUNDLE!r}"))
        return _verdict(bundle, findings, published=set(), requested=[], mode=mode)

    required = (
        "policy_generation",
        "phase",
        "tag",
        "tree_sha",
        "attempt",
        "attempt_started_at",
        "evidence_valid_until",
        "publication_state",
        "published_exits",
        "requested_exits",
        "permits",
        "platforms",
        "installer",
        "handover",
        "managed_gap",
    )
    if not _require_keys(bundle, required, "bundle", findings):
        return _verdict(bundle, findings, published=set(), requested=[], mode=mode)

    release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}

    if bundle["policy_generation"] != POLICY_GENERATION:
        findings.append(
            finding(
                "policy-generation-mismatch",
                f"bundle policy generation {bundle['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )

    phase = bundle["phase"]
    if not isinstance(phase, str) or phase not in PHASES:
        findings.append(finding("phase-unknown", f"unknown phase {phase!r}"))
        phase_ok = False
    elif PHASES[phase]["status"] != "enabled":
        findings.append(finding("phase-not-enabled", f"phase {phase!r} is {PHASES[phase]['status']}, not enabled"))
        phase_ok = False
    else:
        phase_ok = True

    tag = bundle["tag"]
    if not isinstance(tag, str):
        findings.append(finding("tag-malformed", f"tag {tag!r} is not a string"))
    else:
        try:
            semver_tuple(tag)
        except ValueError as exc:
            findings.append(finding("tag-malformed", str(exc)))
    tree_sha = bundle["tree_sha"]
    if not is_sha1(tree_sha):
        findings.append(finding("tree-sha-malformed", f"tree_sha {tree_sha!r} is not a 40-hex object id"))
    attempt = bundle["attempt"]
    if not is_positive_int(attempt):
        findings.append(finding("attempt-malformed", f"attempt {attempt!r} must be a positive integer"))

    for label, actual, expected in (
        ("tag", tag, release.get("tag")),
        ("tree_sha", tree_sha, release.get("tree_sha")),
        ("attempt", attempt, release.get("attempt")),
        ("phase", phase, release.get("phase")),
    ):
        if expected is not None and actual != expected:
            findings.append(
                finding(
                    "approval-manifest-release-mismatch",
                    f"bundle {label} {actual!r} != the approved manifest value {expected!r}",
                )
            )

    started_at = _check_timestamp(bundle["attempt_started_at"], "attempt_started_at", "timestamp-malformed", findings)
    valid_until = _check_timestamp(bundle["evidence_valid_until"], "evidence_valid_until", "timestamp-malformed", findings)
    if started_at is not None and valid_until is not None and valid_until <= started_at:
        findings.append(finding("evidence-window-malformed", "evidence_valid_until must be after attempt_started_at"))
    if valid_until is not None and now > valid_until:
        findings.append(
            finding(
                "expired-evidence",
                f"the approval evidence expired at {bundle['evidence_valid_until']} (now {format_utc(now)})",
            )
        )

    # The observation window is owned by the controller, never by the candidate
    # bundle: a candidate-supplied attempt start (for example a 2020 window)
    # must match the approved one exactly.
    approved_start = None
    raw_start = release.get("attempt_started_at")
    if isinstance(raw_start, str):
        try:
            approved_start = parse_utc(raw_start)
        except ValueError:
            approved_start = None
    if approved_start is not None and started_at is not None and started_at != approved_start:
        findings.append(
            finding(
                "attempt-start-not-authoritative",
                f"bundle attempt_started_at {bundle['attempt_started_at']} != the controller-approved "
                f"{format_utc(approved_start)}",
            )
        )
    if started_at is not None and started_at > now:
        findings.append(
            finding(
                "future-evidence",
                f"attempt_started_at {bundle['attempt_started_at']} is after the evaluation instant {format_utc(now)}",
            )
        )
    window_start = approved_start if approved_start is not None else started_at

    _publication_state_findings(bundle, findings, completed=completed, authoritative=authoritative_publications)
    requested_list = _requested_findings(bundle, completed, findings)
    satisfied = _satisfied_publications(requested_list, completed)

    if mode == "production" and controller_approval is not None:
        profile_qualification_findings(
            controller_approval,
            manifest=manifest,
            requested=requested_list,
            now=now,
            out=findings,
        )

    findings.extend(_platform_findings(bundle, phase, phase_ok, now, window_start, manifest))
    findings.extend(_permit_findings(bundle, now, manifest))
    installer_findings, authorized_piece = _installer_findings(
        bundle,
        tag,
        now,
        manifest,
        satisfied,
        "installer-upload" in requested_list,
        completed_pieces=completed_pieces,
        attempt=attempt,
        controller_approval=controller_approval,
        mode=mode,
    )
    findings.extend(installer_findings)
    findings.extend(
        _handover_findings(
            bundle, manifest, now, window_start, attempt, mode, controller_approval=controller_approval
        )
    )
    findings.extend(
        _managed_gap_findings(
            bundle,
            roster,
            manifest,
            now,
            window_start,
            mode,
            controller_approval=controller_approval,
        )
    )
    findings.extend(_ordering_findings(requested_list, completed))

    return _verdict(
        bundle,
        findings,
        published=completed,
        requested=requested_list,
        mode=mode,
        authorized_installer_piece=authorized_piece,
    )


def approved_object_name(platform: str) -> str:
    """The only object name a validated platform may publish under."""
    return f"libra-{platform}"


def _platform_findings(
    bundle: Dict[str, Any],
    phase: str,
    phase_ok: bool,
    now: datetime,
    started_at: Optional[datetime],
    manifest: Dict[str, Any],
) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    records = bundle.get("platforms")
    if not isinstance(records, list):
        return [finding("bundle-schema", "platforms must be a list")]

    approved_artifacts = manifest_artifact_index(manifest)
    seen: Dict[Tuple[str, str], int] = {}
    for index, record in enumerate(records):
        where = f"platforms[{index}]"
        if not _require_keys(
            record,
            (
                "platform",
                "channel",
                "record_id",
                "attempt",
                "build",
                "object",
                "approved_sha256",
                "observed_at",
                "evidence",
            ),
            where,
            out,
        ):
            continue
        platform = record["platform"]
        channel = record["channel"]
        if not isinstance(platform, str) or platform not in PLATFORMS:
            out.append(finding("unknown-platform-record", f"{where}: unknown platform {platform!r}"))
            continue
        if not isinstance(channel, str) or channel not in CHANNELS:
            out.append(finding("unknown-channel-record", f"{where}: unknown channel {channel!r}"))
            continue
        key = (platform, channel)
        if key in seen:
            out.append(
                finding("duplicate-platform-record", f"{platform}/{channel} appears at platforms[{seen[key]}] and {where}")
            )
            continue
        seen[key] = index

        if not is_identifier(record["record_id"]):
            out.append(finding("record-id-malformed", f"{platform}/{channel}: record_id {record['record_id']!r} is not an identifier"))
        if record["attempt"] != bundle["attempt"]:
            out.append(
                finding(
                    "tree-binding-mismatch",
                    f"{platform}/{channel}: record attempt {record['attempt']!r} != round attempt {bundle['attempt']!r}",
                )
            )
        if phase_ok:
            out.extend(recipe_findings(record["build"], phase=phase, channel=channel, platform=platform))

        obj = record["object"]
        if not _require_keys(obj, ("name", "sha256", "size"), f"{where}.object", out):
            continue
        expected_name = approved_object_name(platform)
        if obj["name"] != expected_name:
            out.append(
                finding(
                    "object-name-invalid",
                    f"{platform}/{channel}: object name {obj['name']!r} != the only permitted name {expected_name!r}",
                )
            )
        actual = obj["sha256"]
        approved = record["approved_sha256"]
        if not is_sha256(actual):
            out.append(finding("object-digest-malformed", f"{platform}/{channel}: object sha256 {actual!r} is malformed"))
        if not is_sha256(approved):
            out.append(finding("object-digest-malformed", f"{platform}/{channel}: approved sha256 {approved!r} is malformed"))
        if is_sha256(actual) and is_sha256(approved) and actual != approved:
            out.append(
                finding("digest-mismatch", f"{platform}/{channel}: actual bytes {actual} != approved digest {approved}")
            )
        size = obj["size"]
        if not is_positive_int(size):
            out.append(finding("object-size-invalid", f"{platform}/{channel}: size {size!r} must be a positive integer"))

        pinned = approved_artifacts.get(key)
        if pinned is None:
            out.append(finding("approval-manifest-artifact-missing", f"{platform}/{channel}: the manifest approves no artifact"))
        else:
            if is_sha256(approved) and approved != pinned.get("sha256"):
                out.append(
                    finding(
                        "approval-manifest-digest-mismatch",
                        f"{platform}/{channel}: approved digest {approved} is not the controller-approved "
                        f"{pinned.get('sha256')}",
                    )
                )
            if is_sha256(actual) and actual != pinned.get("sha256"):
                out.append(
                    finding(
                        "artifact-digest-not-approved",
                        f"{platform}/{channel}: the bytes {actual} were never approved by the controller",
                    )
                )
            if is_positive_int(size) and size != pinned.get("size"):
                out.append(
                    finding(
                        "artifact-size-not-approved",
                        f"{platform}/{channel}: size {size} != the controller-approved {pinned.get('size')}",
                    )
                )

        required = list(REQUIRED_EVIDENCE) + list(PLATFORM_EVIDENCE.get(platform, ()))
        evidence = record["evidence"]
        if not isinstance(evidence, list) or any(not isinstance(item, str) for item in evidence):
            out.append(finding("evidence-malformed", f"{platform}/{channel}: evidence must be a list of names"))
        else:
            for item in required:
                if item not in evidence:
                    out.append(
                        finding("missing-required-evidence", f"{platform}/{channel}: required evidence {item!r} is missing")
                    )

        observed = _check_timestamp(record["observed_at"], f"{platform}/{channel}", "timestamp-malformed", out)
        if observed is not None:
            if observed > now:
                out.append(
                    finding("future-evidence", f"{platform}/{channel}: observed_at {record['observed_at']} is in the future")
                )
            if started_at is not None and observed < started_at:
                out.append(
                    finding(
                        "stale-evidence",
                        f"{platform}/{channel}: observed_at {record['observed_at']} predates the attempt start "
                        f"{bundle['attempt_started_at']}",
                    )
                )

    for platform in PLATFORMS:
        for channel in CHANNELS:
            if (platform, channel) not in seen:
                out.append(finding("missing-platform-record", f"no approval record for {platform}/{channel}"))
    return out


def _permit_findings(bundle: Dict[str, Any], now: datetime, manifest: Dict[str, Any]) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    permits = bundle.get("permits")
    if not isinstance(permits, list):
        return [finding("bundle-schema", "permits must be a list")]

    scope = manifest.get("permit_scope") if isinstance(manifest.get("permit_scope"), dict) else {}

    by_exit: Dict[str, List[Dict[str, Any]]] = {}
    for index, permit in enumerate(permits):
        where = f"permits[{index}]"
        if not _require_keys(
            permit,
            ("exit", "permit_id", "action_kind", "channel", "version", "target_sha", "expires_at"),
            where,
            out,
        ):
            continue
        if not isinstance(permit["exit"], str):
            out.append(finding("bundle-schema", f"{where}: exit must be a string"))
            continue
        by_exit.setdefault(permit["exit"], []).append(permit)

    for name, policy in PUBLIC_EXITS.items():
        candidates = by_exit.get(name, [])
        if not candidates:
            out.append(finding("permit-missing", f"no permit presented for {name}", name))
            continue
        if len(candidates) > 1:
            out.append(finding("permit-duplicate", f"{len(candidates)} permits presented for {name}", name))
        permit = candidates[0]
        kind = permit["action_kind"]
        if not isinstance(kind, str):
            out.append(finding("permit-kind-mismatch", f"{name}: action_kind must be a string", name))
        elif kind in PUSH_OR_TRIGGER_KINDS:
            out.append(
                finding(
                    "permit-kind-not-public-upload",
                    f"{name}: {kind!r} is a push/trigger permit and never authorises a public upload "
                    f"(bound digest {permit['target_sha']!r})",
                    name,
                )
            )
        elif kind != policy["action_kind"]:
            out.append(finding("permit-kind-mismatch", f"{name}: expected {policy['action_kind']!r}, got {kind!r}", name))
        if permit["channel"] != policy["channel"]:
            out.append(
                finding(
                    "permit-channel-mismatch",
                    f"{name}: expected channel {policy['channel']!r}, got {permit['channel']!r}",
                    name,
                )
            )
        if permit["version"] != bundle["tag"]:
            out.append(
                finding(
                    "permit-binding-mismatch",
                    f"{name}: permit version {permit['version']!r} != round tag {bundle['tag']!r}",
                    name,
                )
            )
        if permit["target_sha"] != bundle["tree_sha"]:
            out.append(
                finding(
                    "permit-binding-mismatch",
                    f"{name}: permit target_sha {permit['target_sha']!r} != round tree {bundle['tree_sha']!r}",
                    name,
                )
            )
        expires = _check_timestamp(permit["expires_at"], f"{name} permit", "timestamp-malformed", out, name)
        if expires is not None and now > expires:
            out.append(finding("permit-expired", f"{name}: permit expired at {permit['expires_at']}", name))

        approved_scope = scope.get(name)
        if not isinstance(approved_scope, dict):
            out.append(finding("permit-scope-missing", f"{name}: the approval manifest scopes no permit", name))
            continue
        for field in ("permit_id", "action_kind", "channel", "expires_at"):
            if permit[field] != approved_scope.get(field):
                out.append(
                    finding(
                        "permit-scope-mismatch",
                        f"{name}: permit {field} {permit[field]!r} != the controller-approved {approved_scope.get(field)!r}",
                        name,
                    )
                )
    for name in sorted(set(by_exit) - set(PUBLIC_EXITS)):
        out.append(finding("unknown-exit", f"permit presented for unknown exit {name!r}", name))
    return out


def controller_installer_go_decision_findings(
    *,
    where: str,
    filename: str,
    approval: Dict[str, Any],
    go: Any,
    decision: Any,
    manifest: Dict[str, Any],
    attempt: Any,
    out: List[Dict[str, Any]],
) -> None:
    """Bind one submitted installer piece approval to the authoritative GO decision.

    The GO record itself never establishes which installer, artifact digest,
    permit or attempt it approves: all of that -- plus the expiry, the withdrawal
    state and the required receipt evidence -- is carried by the digest-pinned
    ``controller_approval["installer_go_decisions"]`` entry.  A submitted piece
    approval that disagrees with it (a cross-piece substitution, a swapped
    approval identifier, an extended expiry or a removed withdrawal) is refused.
    """
    if not isinstance(decision, dict):
        out.append(
            finding(
                "installer-go-decision-unbound",
                f"{where}: the digest-pinned controller approval records no GO decision for {filename}; a "
                "candidate-owned GO never authorises an installer upload",
            )
        )
        return

    release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}
    pinned = manifest_installer_index(manifest).get(filename)
    scope = manifest.get("permit_scope") if isinstance(manifest.get("permit_scope"), dict) else {}
    installer_scope = scope.get("installer-upload") if isinstance(scope.get("installer-upload"), dict) else {}

    if decision.get("version") != release.get("tag"):
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: the controller GO decision approves version {decision.get('version')!r}, not the approved "
                f"release tag {release.get('tag')!r}",
            )
        )
    if decision.get("artifact_digest") != (pinned.get("sha256") if isinstance(pinned, dict) else None):
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: the controller GO decision approves artifact digest {decision.get('artifact_digest')!r}, "
                f"not the manifest-approved digest for {filename}",
            )
        )
    if decision.get("permit_id") != installer_scope.get("permit_id"):
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: the controller GO decision names permit {decision.get('permit_id')!r}, not the "
                f"controller-approved {installer_scope.get('permit_id')!r}",
            )
        )
    if decision.get("attempt") != attempt:
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: the controller GO decision belongs to attempt {decision.get('attempt')!r}, not the "
                f"authorized attempt {attempt!r}",
            )
        )

    for field, submitted, authoritative in (
        ("approval_id", approval.get("approval_id"), decision.get("approval_id")),
        ("version", approval.get("version"), decision.get("version")),
        ("sha256", approval.get("sha256"), decision.get("artifact_digest")),
        ("permit_id", approval.get("permit_id"), decision.get("permit_id")),
        ("expires_at", approval.get("expires_at"), decision.get("expires_at")),
        ("withdrawn", approval.get("withdrawn"), decision.get("withdrawn")),
    ):
        if submitted != authoritative:
            out.append(
                finding(
                    "installer-go-decision-mismatch",
                    f"{where}: the submitted approval {field} {submitted!r} is not the controller-issued "
                    f"{authoritative!r}",
                )
            )
    submitted_categories = approval.get("receipt_categories")
    authoritative_categories = decision.get("receipt_categories")
    if not isinstance(submitted_categories, list) or not isinstance(authoritative_categories, list):
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: receipt_categories must be lists on both the submitted approval and the controller "
                "decision",
            )
        )
    elif sorted(submitted_categories) != sorted(authoritative_categories):
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: the submitted receipt categories {sorted(submitted_categories)} are not the "
                f"controller-issued {sorted(authoritative_categories)}",
            )
        )
    if not isinstance(go, dict):
        out.append(
            finding(
                "installer-go-decision-mismatch",
                f"{where}: the submitted approval carries no GO record to compare with the controller decision",
            )
        )
    else:
        if go.get("piece") != decision.get("piece"):
            out.append(
                finding(
                    "installer-go-decision-mismatch",
                    f"{where}: the submitted GO names piece {go.get('piece')!r}, not the controller-issued "
                    f"{decision.get('piece')!r}",
                )
            )
        if go.get("version") != decision.get("version"):
            out.append(
                finding(
                    "installer-go-decision-mismatch",
                    f"{where}: the submitted GO approves version {go.get('version')!r}, not the controller-issued "
                    f"{decision.get('version')!r}",
                )
            )
        if go.get("expires_at") != decision.get("expires_at"):
            out.append(
                finding(
                    "installer-go-decision-mismatch",
                    f"{where}: the submitted GO expires at {go.get('expires_at')!r}, not at the controller-issued "
                    f"{decision.get('expires_at')!r}",
                )
            )


def _installer_findings(
    bundle: Dict[str, Any],
    tag: Any,
    now: datetime,
    manifest: Dict[str, Any],
    satisfied: set,
    installer_requested: bool,
    *,
    completed_pieces: Optional[Dict[str, set]] = None,
    attempt: Any = None,
    controller_approval: Optional[Dict[str, Any]] = None,
    mode: str = "replay",
) -> Tuple[List[Dict[str, Any]], Optional[Dict[str, Any]]]:
    """Per-piece installer authorization.

    An ``installer-upload`` request must name **one** specific piece, version
    and artifact digest.  The aggregate exit never authorizes anything on its
    own: the authorization names the eligible piece, its approved digest, the
    permit and the attempt, and the next piece needs another decision.
    """
    out: List[Dict[str, Any]] = []
    authorized: Optional[Dict[str, Any]] = None
    installer = bundle.get("installer")
    if not _require_keys(installer, ("install_sh", "install_ps1", "published_pieces"), "installer", out):
        return out, None
    try:
        floor = semver_tuple(INSTALLER_VERSION_FLOOR)
    except ValueError as exc:  # pragma: no cover - frozen constant
        raise InputError(str(exc)) from exc

    approved_installers = manifest_installer_index(manifest)
    controller_published = set((completed_pieces or {}).get("installer-upload", set()))

    candidate_published = installer["published_pieces"]
    if not isinstance(candidate_published, list) or any(not isinstance(item, str) for item in candidate_published):
        out.append(finding("bundle-schema", "installer.published_pieces must be a list of piece names"))
        candidate_published = []
    unknown_pieces = sorted(set(candidate_published) - set(INSTALLER_PIECES.values()))
    if unknown_pieces:
        out.append(finding("installer-piece-unknown", f"installer.published_pieces names unknown pieces {unknown_pieces}"))
    if set(candidate_published) != controller_published:
        out.append(
            finding(
                "installer-published-pieces-inconsistent",
                f"installer.published_pieces {sorted(set(candidate_published))} != the controller-recorded completed "
                f"installer pieces {sorted(controller_published)}; a candidate list never establishes publication",
            )
        )

    requested_piece: Optional[str] = None
    requested_version: Optional[str] = None
    requested_digest: Optional[str] = None
    if installer_requested:
        spec = bundle.get("requested_installer")
        if not _require_keys(
            spec,
            ("piece", "version", "artifact_digest"),
            "requested_installer",
            out,
            code="installer-piece-not-requested",
        ):
            spec = None
        if spec is not None:
            piece_name = spec["piece"]
            if not isinstance(piece_name, str) or piece_name not in INSTALLER_PIECES.values():
                out.append(
                    finding(
                        "installer-piece-not-requested",
                        f"requested_installer.piece must name exactly one of "
                        f"{sorted(INSTALLER_PIECES.values())}, got {piece_name!r}",
                    )
                )
            else:
                requested_piece = piece_name
            requested_version = spec["version"] if isinstance(spec["version"], str) else None
            requested_digest = spec["artifact_digest"]
            if requested_piece is not None:
                if requested_version != tag:
                    out.append(
                        finding(
                            "installer-piece-request-mismatch",
                            f"requested_installer.version {requested_version!r} != round tag {tag!r}",
                        )
                    )
                pinned_request = approved_installers.get(requested_piece)
                expected_digest = pinned_request.get("sha256") if isinstance(pinned_request, dict) else None
                if not is_sha256(requested_digest) or requested_digest != expected_digest:
                    out.append(
                        finding(
                            "installer-piece-request-mismatch",
                            f"requested_installer.artifact_digest {requested_digest!r} is not the "
                            f"controller-approved {expected_digest!r} for {requested_piece}",
                        )
                    )
                if requested_piece in controller_published:
                    out.append(
                        finding(
                            "piece-already-published",
                            f"{requested_piece} is already an authoritative controller-recorded completed "
                            "publication; a published piece may never receive a re-upload approval",
                            "installer-upload",
                        )
                    )
    elif "requested_installer" in bundle:
        out.append(
            finding(
                "installer-piece-not-requested",
                "requested_installer is present but this round does not request installer-upload",
            )
        )

    state: Dict[str, Any] = {
        "approved": {},
        "withdrawn": {},
        "go": {},
        "published": tuple(sorted(satisfied)),
        # The publication prerequisites only gate an installer exit that this
        # round actually requests; an unrequested installer is still fully
        # validated, it simply publishes nothing.
        "requires_published": {
            filename: tuple(PUBLIC_EXITS["installer-upload"]["requires_published"])
            if installer_requested
            else ()
            for filename in INSTALLER_PIECES.values()
        },
    }

    for key, filename in INSTALLER_PIECES.items():
        piece = installer[key]
        where = f"installer.{key}"
        if not _require_keys(piece, ("default_version", "sha256", "approved_sha256", "approval"), where, out):
            continue
        version = piece["default_version"]
        try:
            parsed = semver_tuple(version)
        except ValueError as exc:
            out.append(finding("installer-version-malformed", f"{where}: {exc}"))
            parsed = None
        if parsed is not None:
            if parsed < floor:
                out.append(
                    finding(
                        "installer-below-floor",
                        f"{where}: {version} is below the frozen installer floor {INSTALLER_VERSION_FLOOR}",
                    )
                )
            if version != tag:
                out.append(finding("installer-version-mismatch", f"{where}: {version} != round tag {tag!r}"))
        actual = piece["sha256"]
        approved = piece["approved_sha256"]
        if not is_sha256(actual) or not is_sha256(approved):
            out.append(finding("installer-digest-malformed", f"{where}: sha256 values must be 64-hex"))
        elif actual != approved:
            out.append(finding("installer-digest-mismatch", f"{where}: {actual} != approved {approved}"))

        pinned = approved_installers.get(filename)
        if not isinstance(pinned, dict):
            out.append(finding("installer-manifest-missing", f"{where}: the manifest approves no {filename}"))
        else:
            if is_sha256(approved) and approved != pinned.get("sha256"):
                out.append(
                    finding(
                        "installer-manifest-digest-mismatch",
                        f"{where}: approved digest {approved} is not the controller-approved {pinned.get('sha256')}",
                    )
                )
            if is_sha256(actual) and actual != pinned.get("sha256"):
                out.append(
                    finding(
                        "installer-manifest-digest-mismatch",
                        f"{where}: the bytes {actual} were never approved by the controller",
                    )
                )
            if version != pinned.get("version"):
                out.append(
                    finding(
                        "installer-manifest-version-mismatch",
                        f"{where}: {version!r} != the controller-approved {pinned.get('version')!r}",
                    )
                )

        approval = piece["approval"]
        if not _require_keys(
            approval,
            ("approval_id", "permit_id", "version", "sha256", "expires_at", "receipt_categories", "withdrawn", "go"),
            f"{where}.approval",
            out,
            code="piece-approval-malformed",
        ):
            continue
        if not is_identifier(approval["approval_id"]):
            out.append(finding("piece-approval-malformed", f"{where}.approval: approval_id must be an identifier"))
        scope = manifest.get("permit_scope") if isinstance(manifest.get("permit_scope"), dict) else {}
        installer_scope = scope.get("installer-upload") if isinstance(scope.get("installer-upload"), dict) else {}
        if approval["permit_id"] != installer_scope.get("permit_id"):
            out.append(
                finding(
                    "piece-permit-mismatch",
                    f"{where}: approval permit {approval['permit_id']!r} != the controller-approved "
                    f"{installer_scope.get('permit_id')!r}",
                )
            )
        state["approved"][filename] = {
            "version": approval["version"],
            "sha256": approval["sha256"],
            "expires_at": approval["expires_at"],
            "receipt_categories": approval["receipt_categories"],
        }
        if approval["withdrawn"] is True:
            state["withdrawn"][filename] = approval.get("withdrawn_reason") or "withdrawn by the controller"
        elif not isinstance(approval["withdrawn"], bool):
            out.append(finding("piece-approval-malformed", f"{where}.approval: withdrawn must be a boolean"))
        go = approval["go"]
        if isinstance(go, dict) and isinstance(go.get("version"), str):
            # The GO record must name the installer script it was issued for: the
            # validator may never assign its identity from the surrounding
            # candidate bundle location, or a GO issued for one script could be
            # substituted into the other.
            if go.get("piece") != filename:
                out.append(
                    finding(
                        "go-piece-mismatch",
                        f"{where}: the GO record names piece {go.get('piece')!r}, not {filename!r}; a GO issued for "
                        "one installer script may never satisfy another",
                    )
                )
            # GO records are keyed by (installer identity, version): two scripts
            # that target the same release version must never overwrite or
            # satisfy each other's GO.
            state["go"][(filename, go["version"])] = {"expires_at": go.get("expires_at")}
        else:
            out.append(finding("go-missing", f"{where}: the piece carries no GO record"))
        if mode == "production":
            decisions = (
                controller_approval.get("installer_go_decisions")
                if isinstance(controller_approval, dict)
                else None
            )
            controller_installer_go_decision_findings(
                where=f"{where}.approval",
                filename=filename,
                approval=approval,
                go=go,
                decision=decisions.get(filename) if isinstance(decisions, dict) else None,
                manifest=manifest,
                attempt=attempt,
                out=out,
            )

    for key, filename in INSTALLER_PIECES.items():
        piece = installer.get(key)
        if not isinstance(piece, dict) or "default_version" not in piece or "sha256" not in piece:
            continue
        presented = {
            "name": filename,
            "version": piece["default_version"],
            "sha256": piece["sha256"],
        }
        out.extend(
            installer_piece_findings(
                state,
                presented,
                now=now,
                disk_digest=piece["sha256"] if is_sha256(piece["sha256"]) else "",
                required_categories=INSTALLER_RECEIPT_CATEGORIES,
                # Only the explicitly requested, not-yet-published piece receives
                # a decision.  The other piece is still validated structurally,
                # but its GO, expiry and withdrawal state can neither mask nor
                # unlock the requested piece, and the next piece needs its own
                # decision.
                eligible=(
                    installer_requested
                    and filename == requested_piece
                    and filename not in controller_published
                ),
            )
        )

    if installer_requested and requested_piece is not None and requested_digest is not None:
        scope = manifest.get("permit_scope") if isinstance(manifest.get("permit_scope"), dict) else {}
        installer_scope = scope.get("installer-upload") if isinstance(scope.get("installer-upload"), dict) else {}
        authorized = {
            "piece": requested_piece,
            "version": requested_version,
            "artifact_digest": requested_digest,
            "permit_id": installer_scope.get("permit_id"),
            "attempt": attempt,
        }
    return out, authorized


def _handover_findings(
    bundle: Dict[str, Any],
    manifest: Dict[str, Any],
    now: datetime,
    started_at: Optional[datetime],
    attempt: Any,
    mode: str,
    controller_approval: Optional[Dict[str, Any]] = None,
) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    handover = bundle.get("handover")
    if not _require_keys(handover, ("cf_sha", "attempt", "synthetic", "receipts"), "handover", out):
        return out
    backend = manifest.get("backend") if isinstance(manifest.get("backend"), dict) else {}
    pinned_cf_sha = backend.get("cf_sha")
    cf_sha = handover["cf_sha"]
    if not is_sha1(cf_sha):
        out.append(finding("handover-cf-malformed", f"handover cf_sha {cf_sha!r} is not a 40-hex object id"))
    if isinstance(pinned_cf_sha, str) and cf_sha != pinned_cf_sha:
        out.append(
            finding(
                "handover-cf-mismatch",
                f"handover cf_sha {cf_sha!r} != the controller-approved backend revision {pinned_cf_sha!r}",
            )
        )
    # The receipt *set* attempt is checked exactly like the standalone
    # revalidation path checks ``receipts_doc["attempt"]``: a boolean or any
    # other malformed value may never satisfy the authorized attempt.
    if not is_positive_int(handover["attempt"]):
        out.append(
            finding(
                "handover-attempt-mismatch",
                f"handover attempt {handover['attempt']!r} is not a positive integer; a boolean or malformed attempt "
                "may never satisfy the authorized attempt",
            )
        )
    elif handover["attempt"] != attempt:
        out.append(
            finding(
                "handover-attempt-mismatch",
                f"handover attempt {handover['attempt']!r} != the authorized attempt {attempt!r}",
            )
        )
    receipts = handover["receipts"]
    if not isinstance(receipts, list):
        out.append(finding("bundle-schema", "handover.receipts must be a list"))
        return out

    # The receipt-set classification must be a strict boolean that agrees with
    # every individual receipt, and production requires nonsynthetic at both
    # levels.
    out.extend(
        receipt_set_classification_findings(
            receipts, handover["synthetic"], where="handover", allow_synthetic=(mode == "replay")
        )
    )
    if mode == "production":
        out.extend(handover_receipt_set_digest_findings(receipts, controller_approval, where="handover"))

    approved_fixtures = manifest_handover_fixtures(manifest)
    local = local_handover_fixture_digests()
    for kind in HANDOVER_KINDS:
        pinned = approved_fixtures.get(kind)
        if isinstance(pinned, dict) and is_sha256(pinned.get("sha256")) and pinned["sha256"] != local[kind]:
            out.append(
                finding(
                    "handover-fixture-local-mismatch",
                    f"{kind}: the manifest pins {pinned['sha256']} but this repository ships {local[kind]}",
                )
            )

    window_start = started_at if started_at is not None else now
    issued_at: Optional[datetime] = None
    raw_issued = manifest.get("issued_at")
    if isinstance(raw_issued, str):
        try:
            issued_at = parse_utc(raw_issued)
        except ValueError:
            issued_at = None
    counts: Dict[str, int] = {}
    for index, receipt in enumerate(receipts):
        where = f"handover.receipts[{index}]"
        out.extend(
            validate_handover_receipt(
                receipt,
                where=where,
                pinned_cf_sha=pinned_cf_sha if isinstance(pinned_cf_sha, str) else "",
                attempt=attempt if is_positive_int(attempt) else -1,
                window_start=window_start,
                window_end=now,
                approved_fixtures=approved_fixtures,
                allow_synthetic=(mode == "replay"),
                not_before=issued_at,
            )
        )
        kind = receipt.get("kind") if isinstance(receipt, dict) else None
        if isinstance(kind, str) and kind in HANDOVER_KINDS:
            counts[kind] = counts.get(kind, 0) + 1
    for kind in HANDOVER_KINDS:
        if counts.get(kind, 0) == 0:
            out.append(finding("handover-receipt-missing", f"no {kind} real-comparison receipt for {cf_sha!r}"))
        elif counts[kind] > 1:
            out.append(finding("handover-receipt-duplicate", f"{counts[kind]} {kind} receipts for {cf_sha!r}"))
    return out


def managed_roster_findings(
    roster: Any,
    manifest: Dict[str, Any],
    *,
    now: datetime,
    mode: str = "replay",
    controller_approval: Optional[Dict[str, Any]] = None,
) -> List[Dict[str, Any]]:
    """Strictly validate the whole managed-gap roster before any receipt is read."""
    out: List[Dict[str, Any]] = []
    if not _require_keys(
        roster,
        ("schema", "roster_generation", "inventory_id", "policy_generation", "required_pieces", "roster", "sample_spec"),
        "managed-gap roster",
        out,
        code="managed-roster-schema",
    ):
        return out
    if roster["schema"] != SCHEMA_MANAGED_GAP:
        out.append(finding("managed-roster-schema", f"roster schema must be {SCHEMA_MANAGED_GAP!r}"))
    if roster["policy_generation"] != POLICY_GENERATION:
        out.append(
            finding(
                "managed-policy-generation-mismatch",
                f"roster policy generation {roster['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )
    # A relocated sample roster must not become a production inventory: the
    # replay marker travels with the *content*, not with the path.
    replay_only = roster.get("replay_only", False)
    if not isinstance(replay_only, bool):
        out.append(finding("managed-roster-schema", "roster replay_only must be a boolean"))
    elif mode == "production" and replay_only:
        out.append(
            finding(
                "managed-roster-replay-sample",
                "production admission refuses a roster marked replay_only, wherever the file lives",
            )
        )
    # Stripping ``replay_only`` and recomputing every submitted binding is not
    # enough: the checked-in demonstration inventory is refused by its canonical
    # digest, so relabelling it can never qualify as the SQR-169 installed base.
    if mode == "production":
        sample = sample_roster_digest()
        if not is_sha256(sample):
            out.append(
                finding(
                    "managed-roster-sample-digest-unavailable",
                    "the checked-in demonstration-inventory digest could not be established; a mandatory production "
                    "provenance check may never be silently disabled",
                )
            )
        elif roster_identity_digest(roster) == sample:
            out.append(
                finding(
                    "managed-roster-checked-in-sample",
                    "the submitted roster is the checked-in demonstration inventory with at most its replay marker "
                    "relabelled; production admission requires the authenticated SQR-169 roster",
                )
            )
    inventory = manifest.get("managed_inventory") if isinstance(manifest.get("managed_inventory"), dict) else {}
    if not is_identifier(roster["inventory_id"]):
        out.append(finding("managed-roster-schema", "roster inventory_id must be an identifier"))
    elif roster["inventory_id"] != inventory.get("inventory_id"):
        out.append(
            finding(
                "managed-inventory-unknown",
                f"roster inventory {roster['inventory_id']!r} is not the controller-approved "
                f"{inventory.get('inventory_id')!r}",
            )
        )
    if roster["roster_generation"] != inventory.get("roster_generation"):
        out.append(
            finding(
                "managed-roster-generation-mismatch",
                f"roster generation {roster['roster_generation']!r} != the controller-approved "
                f"{inventory.get('roster_generation')!r}",
            )
        )
    # The controller binds the *contents* of the roster and the installed-base
    # denominator, so a silently emptied or substituted inventory is refused.
    expected_digest = inventory.get("roster_digest")
    if is_sha256(expected_digest) and expected_digest != roster_digest(roster):
        out.append(
            finding(
                "managed-roster-digest-mismatch",
                f"the roster digests to {roster_digest(roster)} but the controller approved {expected_digest}",
            )
        )
    hosts_for_count = roster["roster"] if isinstance(roster["roster"], list) else None
    if hosts_for_count is not None and is_non_negative_int(inventory.get("expected_host_count")):
        if len(hosts_for_count) != inventory["expected_host_count"]:
            out.append(
                finding(
                    "managed-host-count-mismatch",
                    f"the roster carries {len(hosts_for_count)} hosts but the controller approved "
                    f"{inventory['expected_host_count']}",
                )
            )

    required_pieces = roster["required_pieces"]
    if not isinstance(required_pieces, list) or any(not isinstance(item, str) for item in required_pieces):
        out.append(finding("managed-required-pieces-mismatch", "required_pieces must be a list of names"))
        required_pieces = []
    elif sorted(set(required_pieces)) != sorted(MANAGED_REQUIRED_PIECES) or len(set(required_pieces)) != len(required_pieces):
        out.append(
            finding(
                "managed-required-pieces-mismatch",
                f"required_pieces {sorted(set(required_pieces))} != the exact frozen set {sorted(MANAGED_REQUIRED_PIECES)}",
            )
        )

    spec = roster["sample_spec"]
    if not isinstance(spec, dict):
        out.append(finding("managed-sample-spec-invalid", "sample_spec must be an object"))
    else:
        if spec.get("desensitised") is not True:
            out.append(finding("managed-sample-spec-invalid", "sample_spec.desensitised must be true"))
        record_fields = spec.get("record_fields")
        if not isinstance(record_fields, list) or sorted(record_fields) != sorted(MANAGED_HOST_FIELDS):
            out.append(
                finding(
                    "managed-sample-spec-invalid",
                    f"sample_spec.record_fields must be exactly {sorted(MANAGED_HOST_FIELDS)}",
                )
            )
        forbidden = spec.get("forbidden_fields")
        if not isinstance(forbidden, list) or sorted(forbidden) != sorted(MANAGED_FORBIDDEN_FIELDS):
            out.append(
                finding(
                    "managed-sample-spec-invalid",
                    f"sample_spec.forbidden_fields must be exactly {sorted(MANAGED_FORBIDDEN_FIELDS)}",
                )
            )
        if spec.get("required_pieces") != required_pieces:
            out.append(
                finding("managed-sample-spec-invalid", "sample_spec.required_pieces must equal the roster required_pieces")
            )

    hosts = roster["roster"]
    if not isinstance(hosts, list):
        out.append(finding("managed-roster-schema", "roster must be a list"))
        return out
    if not hosts:
        # A roster may never authorise its own emptiness, and neither may the
        # candidate-supplied manifest: the decision has to live inside the
        # digest-pinned controller approval.
        if "empty_roster_authorization" in roster:
            out.append(
                finding(
                    "managed-empty-roster-self-authorized",
                    "the roster carries its own empty-roster authorization; only the digest-pinned controller "
                    "approval's empty_inventory_policy may authorise a zero-host inventory",
                )
            )
        authorized = controller_empty_inventory_authorized(
            controller_approval if controller_approval is not None else {},
            manifest=manifest,
            roster=roster if isinstance(roster, dict) else {},
            now=now,
            out=out,
        )
        if not authorized:
            out.append(
                finding(
                    "managed-roster-empty",
                    "the installed-base roster is empty and no digest-pinned controller empty-inventory policy "
                    "authorises it",
                )
            )
        return out

    seen_hosts: set = set()
    for index, host in enumerate(hosts):
        where = f"roster[{index}]"
        if not isinstance(host, dict):
            out.append(finding("managed-roster-schema", f"{where} is not an object"))
            continue
        host_id = host.get("host_id")
        if not is_identifier(host_id):
            out.append(finding("managed-host-malformed", f"{where}: host_id {host_id!r} must be an identifier"))
            continue
        if host_id in seen_hosts:
            out.append(finding("managed-roster-duplicate-host", f"{where}: duplicate host {host_id!r}"))
            continue
        seen_hosts.add(host_id)
        for field in MANAGED_FORBIDDEN_FIELDS:
            if field in host:
                out.append(finding("managed-forbidden-field", f"{host_id}: the desensitised roster may not carry {field!r}"))
        for field in MANAGED_HOST_FIELDS:
            if field not in host:
                out.append(finding("managed-host-malformed", f"{host_id}: {field} is missing"))
        if host.get("channel") not in CHANNELS:
            out.append(finding("managed-host-channel-invalid", f"{host_id}: unknown channel {host.get('channel')!r}"))
        try:
            semver_tuple(host.get("installed_version"))
        except ValueError as exc:
            out.append(finding("managed-host-version-invalid", f"{host_id}: {exc}"))
        if host.get("lock_state") not in MANAGED_LOCK_STATES:
            out.append(finding("managed-host-lock-invalid", f"{host_id}: unknown lock state {host.get('lock_state')!r}"))
        if not is_identifier(host.get("strategy_generation")):
            out.append(
                finding("managed-host-malformed", f"{host_id}: strategy_generation {host.get('strategy_generation')!r} is not an identifier")
            )
        expected = host.get("expected_piece_digests")
        if not isinstance(expected, dict):
            out.append(finding("managed-expected-digests-incomplete", f"{host_id}: expected_piece_digests must be an object"))
            continue
        missing = [piece for piece in MANAGED_REQUIRED_PIECES if piece not in expected]
        if missing:
            out.append(
                finding(
                    "managed-expected-digests-incomplete",
                    f"{host_id}: expected_piece_digests is missing {missing}",
                )
            )
        extra = sorted(set(expected) - set(MANAGED_REQUIRED_PIECES))
        if extra:
            out.append(finding("managed-expected-digests-incomplete", f"{host_id}: expected_piece_digests names unknown pieces {extra}"))
        for piece, digest in sorted(expected.items()):
            if not is_sha256(digest):
                out.append(
                    finding("managed-expected-digests-incomplete", f"{host_id}: expected digest for {piece!r} is malformed")
                )
    return out


def _managed_gap_findings(
    bundle: Dict[str, Any],
    roster: Dict[str, Any],
    manifest: Dict[str, Any],
    now: datetime,
    started_at: Optional[datetime],
    mode: str = "replay",
    controller_approval: Optional[Dict[str, Any]] = None,
) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    section = bundle.get("managed_gap")
    if not _require_keys(section, ("roster_generation", "policy_generation", "receipts"), "managed_gap", out):
        return out
    if section["policy_generation"] != POLICY_GENERATION:
        out.append(
            finding(
                "managed-policy-generation-mismatch",
                f"managed_gap policy generation {section['policy_generation']!r} != {POLICY_GENERATION!r}",
            )
        )
    if section["roster_generation"] != roster.get("roster_generation"):
        out.append(
            finding(
                "managed-roster-generation-mismatch",
                f"managed_gap roster generation {section['roster_generation']!r} != {roster.get('roster_generation')!r}",
            )
        )

    out.extend(
        managed_roster_findings(
            roster,
            manifest,
            now=now,
            mode=mode,
            controller_approval=controller_approval,
        )
    )

    required_pieces = roster.get("required_pieces")
    hosts = roster.get("roster")
    if not isinstance(required_pieces, list) or not isinstance(hosts, list):
        return out

    receipts = section["receipts"]
    if not isinstance(receipts, list):
        out.append(finding("bundle-schema", "managed_gap.receipts must be a list"))
        return out

    by_host: Dict[str, List[Dict[str, Any]]] = {}
    for index, receipt in enumerate(receipts):
        where = f"managed_gap.receipts[{index}]"
        if not _require_keys(
            receipt,
            ("host_id", "lock_state", "strategy_generation", "observed_at", "pieces", "commitment"),
            where,
            out,
        ):
            continue
        if not isinstance(receipt["host_id"], str):
            out.append(finding("bundle-schema", f"{where}: host_id must be a string"))
            continue
        by_host.setdefault(receipt["host_id"], []).append(receipt)

    for host in hosts:
        if not isinstance(host, dict):
            continue
        host_id = host.get("host_id")
        if not isinstance(host_id, str):
            continue
        candidates = by_host.get(host_id, [])
        if not candidates:
            out.append(finding("managed-receipt-missing", f"no handover receipt for {host_id}"))
            continue
        if len(candidates) > 1:
            out.append(finding("managed-receipt-duplicate", f"{len(candidates)} receipts for {host_id}"))
        receipt = candidates[0]

        roster_lock = host.get("lock_state")
        receipt_lock = receipt["lock_state"]
        if receipt_lock != roster_lock:
            if receipt_lock in MANAGED_WEAKER_LOCK_STATES or receipt_lock not in MANAGED_LOCK_STATES:
                out.append(
                    finding(
                        "managed-lock-downgraded",
                        f"{host_id}: lock state {receipt_lock!r} is weaker than the roster's {roster_lock!r}",
                    )
                )
            else:
                out.append(
                    finding("managed-lock-mismatch", f"{host_id}: lock state {receipt_lock!r} != roster {roster_lock!r}")
                )
        if receipt["strategy_generation"] != host.get("strategy_generation"):
            out.append(
                finding(
                    "managed-strategy-generation-mismatch",
                    f"{host_id}: strategy generation {receipt['strategy_generation']!r} != "
                    f"roster {host.get('strategy_generation')!r}",
                )
            )

        pieces = receipt["pieces"]
        if not isinstance(pieces, dict):
            out.append(finding("managed-pieces-malformed", f"{host_id}: pieces must be an object"))
            pieces = {}
        expected_digests = host.get("expected_piece_digests")
        if not isinstance(expected_digests, dict):
            expected_digests = {}
        for piece in required_pieces:
            if not isinstance(piece, str):
                continue
            if piece not in pieces:
                out.append(finding("managed-piece-missing", f"{host_id}: required piece {piece!r} is missing"))
                continue
            value = pieces[piece]
            if not is_sha256(value):
                out.append(finding("managed-piece-malformed", f"{host_id}: piece {piece!r} digest is malformed"))
                continue
            expected = expected_digests.get(piece)
            if not is_sha256(expected):
                out.append(
                    finding(
                        "managed-expected-digests-incomplete",
                        f"{host_id}: the roster pins no usable digest for required piece {piece!r}",
                    )
                )
                continue
            if value != expected:
                out.append(
                    finding(
                        "managed-piece-substituted",
                        f"{host_id}: piece {piece!r} is {value}, the roster expects {expected}",
                    )
                )
        for piece in sorted(set(pieces) - set(required_pieces)):
            out.append(finding("managed-piece-unknown", f"{host_id}: unknown piece {piece!r}"))

        commitment = receipt["commitment"]
        if not _require_keys(commitment, ("status", "due_at"), f"{host_id}.commitment", out):
            continue
        status = commitment["status"]
        due = _check_timestamp(commitment["due_at"], f"{host_id}.commitment", "timestamp-malformed", out)
        if status == "breached":
            out.append(finding("managed-commitment-breached", f"{host_id}: the support commitment is breached"))
        elif status not in ("open", "fulfilled"):
            out.append(finding("managed-commitment-unknown", f"{host_id}: unknown commitment status {status!r}"))
        elif status == "open" and due is not None and due < now:
            out.append(
                finding(
                    "managed-commitment-breached",
                    f"{host_id}: the commitment was due at {commitment['due_at']} and is still open",
                )
            )

        observed = _check_timestamp(receipt["observed_at"], f"{host_id}", "timestamp-malformed", out)
        if observed is not None:
            if observed > now:
                out.append(finding("future-evidence", f"{host_id}: observed_at {receipt['observed_at']} is in the future"))
            if started_at is not None and observed < started_at:
                out.append(
                    finding(
                        "managed-stale-receipt",
                        f"{host_id}: observed_at {receipt['observed_at']} predates the attempt start "
                        f"{bundle['attempt_started_at']}",
                    )
                )

    known = {host.get("host_id") for host in hosts if isinstance(host, dict)}
    for host_id in sorted(set(by_host) - known):
        out.append(finding("managed-receipt-unknown-host", f"receipt for unknown host {host_id!r}"))
    return out


def _verdict(
    bundle: Any,
    findings: List[Dict[str, Any]],
    *,
    published: set,
    requested: Sequence[str],
    mode: str,
    authorized_installer_piece: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    approved = not findings
    exits: Dict[str, Any] = {}
    for name in PUBLIC_EXITS:
        scoped = [item for item in findings if item.get("exit") == name]
        is_requested = name in requested
        is_published = name in published
        exits[name] = {
            "approved": bool(approved and is_requested and not is_published and not scoped),
            "requested": is_requested,
            "already_published": is_published,
            "findings": scoped,
        }
    new_uploads = sorted(name for name in requested if name in exits and exits[name]["approved"])
    production_authorized = bool(approved and mode == "production")
    # The authorized installer piece is part of the verdict *and* of the
    # canonical verdict digest, so two rounds that authorize different pieces can
    # never produce an indistinguishable authorization.
    piece = authorized_installer_piece if approved and "installer-upload" in new_uploads else None
    verdict: Dict[str, Any] = {
        "schema": SCHEMA_VERDICT,
        "policy_generation": POLICY_GENERATION,
        "admission": mode,
        "production_authorized": production_authorized,
        "tag": bundle.get("tag") if isinstance(bundle, dict) else None,
        "tree_sha": bundle.get("tree_sha") if isinstance(bundle, dict) else None,
        "attempt": bundle.get("attempt") if isinstance(bundle, dict) else None,
        "approved": approved,
        "public_uploads": len(new_uploads),
        "new_public_uploads": new_uploads,
        "authorized_public_uploads": new_uploads if production_authorized else [],
        "authorized_installer_piece": piece,
        "exits": exits,
        "findings": findings,
    }
    verdict["verdict_digest"] = digest_obj({key: value for key, value in verdict.items() if key != "verdict_digest"})
    return verdict


# --------------------------------------------------------------------------- #
# --release-profiles
# --------------------------------------------------------------------------- #


def cargo_features(text: str) -> List[str]:
    """Feature names declared in the root ``[features]`` table."""
    names: List[str] = []
    inside = False
    for line in text.splitlines():
        if re.match(r"^\[[^\]]+\]\s*$", line):
            inside = line.strip() == "[features]"
            continue
        if inside:
            match = re.match(r"^([A-Za-z0-9_-]+)\s*=", line)
            if match:
                names.append(match.group(1))
    return names


def workflow_matrix_targets(text: str) -> Dict[str, str]:
    """Map ``<os>-<arch>`` to the Rust target of every matrix leg in the workflow."""
    rows: Dict[str, str] = {}
    for match in re.finditer(r"-\s*\{\s*rust:\s*([\w-]+),\s*os:\s*(\w+),\s*arch:\s*(\w+)", text):
        rust, os_name, arch = match.group(1), match.group(2), match.group(3)
        rows[f"{os_name}-{arch}"] = rust
    return rows


def _run_script(step: Any) -> str:
    """The executable script of a step, with comment lines and trailing comments removed."""
    script = step.run or ""
    lines = []
    for line in script.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        lines.append(re.split(r"\s+#", line, 1)[0])
    return "\n".join(lines)


def _job_needs(lines: Sequence[str]) -> List[str]:
    needs: List[str] = []
    for index, line in enumerate(lines):
        match = re.match(r"^    needs:\s*(.*)$", line)
        if not match:
            continue
        value = match.group(1).strip()
        if value.startswith("["):
            needs.extend(item.strip().strip("'\"") for item in value.strip("[]").split(",") if item.strip())
        elif value:
            needs.append(value.strip("'\""))
        else:
            for child in lines[index + 1:]:
                if not child.startswith("     "):
                    break
                item = child.strip()
                if not item.startswith("- "):
                    break
                needs.append(item[2:].strip().strip("'\""))
        break
    return needs


def _strip_yaml_comment(text: str) -> str:
    """``text`` without an unquoted trailing ``# ...`` YAML comment.

    A ``#`` only opens a comment at the very start of the line or directly after
    whitespace, and only outside a quoted scalar, so ``defaults: # Job defaults``
    reduces to ``defaults:`` while a ``#`` inside a quoted value is preserved.
    """
    quote = ""
    index = 0
    while index < len(text):
        char = text[index]
        if quote:
            if char == "\\" and quote == '"' and index + 1 < len(text):
                index += 2
                continue
            if char == quote:
                quote = ""
            index += 1
            continue
        if char in "'\"":
            quote = char
            index += 1
            continue
        if char == "#" and (index == 0 or text[index - 1] in " \t"):
            return text[:index]
        index += 1
    return text


def _yaml_key_declaration(line: str, key: str) -> Optional[Tuple[str, bool]]:
    """``(value, resolved)`` for a ``key:`` declaration on one stripped YAML line.

    ``None`` means the line does not declare ``key`` at all.  ``value`` is the
    comment-stripped scalar that follows the key, empty for a block-mapping
    header.  ``resolved`` is ``False`` when the declaration cannot be read as a
    plain single-line scalar or as a block-mapping header -- an unbalanced
    quote, a block indicator (``|`` / ``>``), a flow collection (``{`` / ``[``),
    an anchor or an alias leaves the effective value unknown, so the caller must
    fail closed instead of silently treating the value as omitted.
    """
    text = _strip_yaml_comment(line)
    match = re.fullmatch(rf"{re.escape(key)}[ \t]*:[ \t]*(.*?)[ \t]*", text)
    if match is None:
        return None
    value = match.group(1) or ""
    if value == "":
        return "", True
    if value[0] in "{[|&>*!":
        return value, False
    quote = ""
    for char in value:
        if quote:
            if char == quote:
                quote = ""
        elif char in "'\"":
            quote = char
    if quote:
        return value, False
    return value, True


def _job_default_shell(lines: Sequence[str]) -> Tuple[Optional[str], Optional[str]]:
    """The job-level ``defaults.run.shell`` a step inherits, when one is declared.

    Returns ``(shell, unresolved)``.  ``shell`` is the declared effective shell
    (``None`` when the job declares none).  ``unresolved`` names a job-level
    ``defaults:`` / ``run:`` / ``shell:`` declaration that cannot be read as a
    plain block mapping -- an inline or flow value such as
    ``defaults: {run: {shell: "echo {0}"}}`` -- which must fail closed because
    an unparsed job default may hide a non-executing shell.
    """
    in_defaults = False
    in_run = False
    for line in lines:
        if re.match(r"^    \S", line):
            in_defaults = False
            in_run = False
            declaration = _yaml_key_declaration(line.strip(), "defaults")
            if declaration is None:
                continue
            value, resolved = declaration
            if not resolved or value != "":
                return None, f"defaults: {value}".rstrip()
            in_defaults = True
            continue
        if not in_defaults:
            continue
        if re.match(r"^      \S", line):
            in_run = False
            declaration = _yaml_key_declaration(line.strip(), "run")
            if declaration is None:
                continue
            value, resolved = declaration
            if not resolved or value != "":
                return None, f"run: {value}".rstrip()
            in_run = True
            continue
        if in_run and re.match(r"^        \S", line):
            declaration = _yaml_key_declaration(line.strip(), "shell")
            if declaration is None:
                continue
            value, resolved = declaration
            if not resolved or value == "":
                return None, f"shell: {value}".rstrip()
            return value.strip("'\""), None
    return None, None


def _guard_shell_findings(lines: Sequence[str], step: Any, exit_name: str) -> List[Dict[str, Any]]:
    """The effective step shell must actually execute the guard command.

    A custom shell such as ``echo {0}`` prints the generated script location and
    returns success without ever evaluating the guard, so it can never satisfy
    the strict wiring requirement.  An omitted ``shell:`` (step-level and
    job-level) inherits the runner default and is accepted.

    An explicit step-level ``shell:`` always takes precedence.  Without one, a
    job-level ``defaults:`` / ``run:`` declaration that cannot be read as a
    plain block mapping fails closed: an unparsed job default may hide a
    non-executing shell, so the guard may never be certified on the assumption
    that the effective shell was merely omitted.
    """
    step_shell = step.keys.get("shell")
    job_shell, unresolved = _job_default_shell(lines)

    def invalid(effective: str) -> List[Dict[str, Any]]:
        return [
            finding(
                "guard-wiring-shell-invalid",
                f"{exit_name}: the guard step runs under shell {effective!r}, which is not one of the approved "
                f"executing shells {list(GUARD_APPROVED_SHELLS)}; a non-executing shell can report success without "
                "ever evaluating the guard",
            )
        ]

    if step_shell not in (None, ""):
        # An explicit step-level shell wins outright; an unresolvable job
        # default can no longer reach the guard step.
        return [] if step_shell in GUARD_APPROVED_SHELLS else invalid(step_shell)
    if unresolved is not None:
        return [
            finding(
                "guard-wiring-shell-invalid",
                f"{exit_name}: the job-level declaration {unresolved!r} cannot be resolved to a plain block "
                "mapping, so the effective shell of the guard step is unknown; declare an explicit approved "
                f"step-level shell {list(GUARD_APPROVED_SHELLS)} or a block-style defaults.run.shell",
            )
        ]
    if job_shell in (None, ""):
        return []
    if job_shell not in GUARD_APPROVED_SHELLS:
        return invalid(job_shell)
    return []


def _executable_lines(script: str) -> List[str]:
    """Every non-blank, non-comment line of a step script."""
    lines: List[str] = []
    for raw in script.splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        lines.append(stripped)
    return lines


def _guard_invocation_lines(script: str) -> List[List[str]]:
    """Every line of a step script that actually invokes this guard."""
    lines: List[List[str]] = []
    for line in script.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        try:
            tokens = shlex.split(stripped)
        except ValueError:
            continue
        if any(token.endswith("check_storage_release.py") for token in tokens):
            lines.append(tokens)
    return lines


def _is_python_interpreter(token: str) -> bool:
    return re.fullmatch(r"python(3(\.\d+)?)?", token) is not None


def is_guard_step(step: Any) -> bool:
    """True only for an *executable* ``run:`` step that invokes this guard.

    A textual mention never counts: ``echo "python3 ... check_storage_release.py"``
    is a non-executing form and is refused here, so it can never satisfy the
    wiring requirement.
    """
    script = _run_script(step)
    if not script:
        return False
    if step.keys.get("uses", "") != "":
        return False
    for tokens in _guard_invocation_lines(script):
        if not tokens:
            continue
        head = tokens[0]
        if head in NON_EXECUTING_GUARD_PREFIXES:
            continue
        if head == "env" and len(tokens) > 1 and _is_python_interpreter(tokens[1]):
            return True
        if _is_python_interpreter(head):
            return True
    return False


def guard_command_findings(script: str, exit_name: str) -> List[Dict[str, Any]]:
    """The guard step must be exactly one unconditional, validated command.

    After blank lines and ``#`` comment lines are stripped, the step's ``run:``
    script must reduce to a *single* executable command line.  That line is
    parsed with :func:`shlex.split` and must be a ``python`` / ``python3``
    interpreter invoking ``tests/check_storage_release.py`` with an exact
    allowlist of production flags and approved input expressions.

    A multiline step with an earlier ``exit 0`` or any additional statement, a
    chained / redirected / suppressed invocation, ``--help``, ``-h``,
    ``--mode replay``, ``--mode=replay``, ``--now`` and every unrecognized
    argument are refused: each of them can complete successfully without ever
    enforcing the bundle.
    """
    out: List[Dict[str, Any]] = []
    lines = _executable_lines(script)

    for form in FAILURE_SUPPRESSING_FORMS:
        if form in script:
            out.append(
                finding(
                    "guard-wiring-failure-suppressed",
                    f"{exit_name}: the guard step contains {form!r}; its failure must propagate and fail the job",
                )
            )
            break
    for line in lines:
        for marker in GUARD_FORBIDDEN_SHELL_TOKENS:
            if marker in line:
                out.append(
                    finding(
                        "guard-wiring-failure-suppressed",
                        f"{exit_name}: the guard command contains the shell construct {marker!r}; the guard must be "
                        "one unchained, unredirected statement whose exit status fails the job",
                    )
                )
                break
        if line.endswith("\\"):
            out.append(
                finding(
                    "guard-wiring-failure-suppressed",
                    f"{exit_name}: the guard command is continued onto another line; the step must be one "
                    "unconditional command",
                )
            )
        head = line.split()[0] if line.split() else ""
        if head in NON_EXECUTING_GUARD_PREFIXES:
            out.append(
                finding(
                    "guard-wiring-command-invalid",
                    f"{exit_name}: {head!r} never executes the guard; a mention is not an invocation",
                )
            )

    if len(lines) != 1:
        out.append(
            finding(
                "guard-wiring-command-invalid",
                f"{exit_name}: the guard step must contain exactly one unconditional executable command line, "
                f"found {len(lines)}: {lines!r}",
            )
        )
        return out

    try:
        tokens = shlex.split(lines[0])
    except ValueError as exc:
        out.append(
            finding("guard-wiring-command-invalid", f"{exit_name}: the guard command is not parsable: {exc}")
        )
        return out
    if not tokens:
        out.append(finding("guard-wiring-command-invalid", f"{exit_name}: the guard command is empty"))
        return out

    head = tokens[0]
    if not _is_python_interpreter(head):
        out.append(
            finding(
                "guard-wiring-command-invalid",
                f"{exit_name}: the guard must be invoked by a python interpreter, got {head!r}",
            )
        )
        return out
    for token in tokens[1:]:
        if token.startswith("-O"):
            out.append(
                finding(
                    "guard-wiring-command-invalid",
                    f"{exit_name}: {token!r} strips assertions from the guard and may never appear",
                )
            )

    index = 1
    while index < len(tokens) and tokens[index] in GUARD_INTERPRETER_FLAGS:
        index += 1
    if index >= len(tokens) or tokens[index] not in GUARD_APPROVED_SCRIPT_PATHS:
        out.append(
            finding(
                "guard-wiring-command-invalid",
                f"{exit_name}: the guard step must invoke exactly one of "
                f"{list(GUARD_APPROVED_SCRIPT_PATHS)}, got "
                f"{tokens[index] if index < len(tokens) else None!r}",
            )
        )
        return out

    seen: Dict[str, List[str]] = {}
    rest = tokens[index + 1:]
    position = 0
    while position < len(rest):
        token = rest[position]
        if token in GUARD_FORBIDDEN_FLAGS:
            out.append(
                finding(
                    "guard-wiring-command-invalid",
                    f"{exit_name}: {token!r} may never appear in a wired guard command",
                )
            )
            position += 1
            continue
        if token not in GUARD_VALUE_FLAGS and token not in GUARD_REQUIRED_FLAGS and token not in GUARD_OPTIONAL_FLAGS:
            out.append(
                finding(
                    "guard-wiring-command-invalid",
                    f"{exit_name}: unrecognized guard argument {token!r}; only "
                    f"{sorted(set(GUARD_VALUE_FLAGS) | set(GUARD_REQUIRED_FLAGS) | set(GUARD_OPTIONAL_FLAGS))} "
                    "are approved",
                )
            )
            position += 1
            continue
        if token in GUARD_VALUE_FLAGS:
            if position + 1 >= len(rest):
                out.append(finding("guard-wiring-command-invalid", f"{exit_name}: {token} carries no value"))
                position += 1
                continue
            value = rest[position + 1]
            if value.startswith("-"):
                out.append(
                    finding(
                        "guard-wiring-command-invalid",
                        f"{exit_name}: {token} value {value!r} is flag-shaped; a flag may never stand in for a "
                        "production input expression",
                    )
                )
            elif GUARD_APPROVED_INPUT_RE.fullmatch(value) is None or "tests/fixtures" in value:
                out.append(
                    finding(
                        "guard-wiring-command-invalid",
                        f"{exit_name}: {token} value {value!r} is not an approved production input expression",
                    )
                )
            seen.setdefault(token, []).append(value)
            position += 2
        else:
            seen.setdefault(token, []).append("")
            position += 1

    for flag in GUARD_REQUIRED_FLAGS:
        values = seen.get(flag, [])
        if not values:
            out.append(
                finding("guard-wiring-command-invalid", f"{exit_name}: the guard invocation never passes {flag!r}")
            )
        elif len(values) > 1:
            out.append(
                finding("guard-wiring-command-invalid", f"{exit_name}: {flag!r} is passed {len(values)} times")
            )
    for mode_value in seen.get("--mode", []):
        if mode_value != GUARD_REQUIRED_MODE:
            out.append(
                finding(
                    "guard-wiring-command-invalid",
                    f"{exit_name}: --mode must be {GUARD_REQUIRED_MODE!r}, got {mode_value!r}; only production "
                    "admission can issue an authorization",
                )
            )
    for token in FORBIDDEN_GUARD_TOKENS:
        if token in " ".join(tokens):
            out.append(finding("guard-wiring-command-invalid", f"{exit_name}: the guard invocation uses {token!r}"))
    return out


def wiring_findings(release_text: str) -> List[Dict[str, Any]]:
    """Executable-step, dependency and ordering validation for every public exit."""
    out: List[Dict[str, Any]] = []
    workflow = contract.jobs(release_text)
    for exit_name, (job, upload_step_name) in PUBLIC_EXIT_STEPS.items():
        lines = workflow.get(job)
        if lines is None:
            out.append(finding("guard-wiring-job-missing", f"{exit_name}: release.yml has no {job} job"))
            continue
        items = contract.steps(lines)
        guard_steps = [step for step in items if is_guard_step(step)]
        if not guard_steps:
            out.append(
                finding(
                    "guard-not-wired",
                    f"{exit_name}: job {job} never runs tests/check_storage_release.py --gate before "
                    f"{upload_step_name!r}; a comment or an unrelated command never counts",
                )
            )
            continue
        if len(guard_steps) > 1:
            out.append(finding("guard-wiring-duplicate", f"{exit_name}: job {job} runs the guard {len(guard_steps)} times"))
        step = guard_steps[0]
        if step.name != REQUIRED_GUARD_STEP:
            out.append(
                finding(
                    "guard-wiring-step-name",
                    f"{exit_name}: the guard step is named {step.name!r}, expected {REQUIRED_GUARD_STEP!r}",
                )
            )
        if not contract.active(step.keys):
            out.append(
                finding(
                    "guard-wiring-step-gated",
                    f"{exit_name}: the guard step is gated or fail-open "
                    f"(if={step.keys.get('if')!r}, continue-on-error={step.keys.get('continue-on-error')!r})",
                )
            )
        script = _run_script(step)
        out.extend(_guard_shell_findings(lines, step, exit_name))
        out.extend(guard_command_findings(script, exit_name))

        names = [item.name for item in items]
        upload_indices = [index for index, name in enumerate(names) if name == upload_step_name]
        if not upload_indices:
            out.append(finding("guard-wiring-upload-step-missing", f"{exit_name}: job {job} lost {upload_step_name!r}"))
        else:
            guard_index = names.index(step.name)
            if guard_index >= upload_indices[0]:
                out.append(
                    finding(
                        "guard-wiring-after-upload",
                        f"{exit_name}: the guard runs at step {guard_index}, after the public upload at "
                        f"step {upload_indices[0]}",
                    )
                )
        expected_needs = PUBLIC_EXIT_NEEDS.get(job, ())
        actual_needs = _job_needs(lines)
        missing = [name for name in expected_needs if name not in actual_needs]
        if missing:
            out.append(finding("guard-wiring-needs-missing", f"{exit_name}: job {job} does not depend on {missing}"))
    return out


def _profile_clock(args: argparse.Namespace) -> datetime:
    """The observation instant for ``--release-profiles``.

    A caller-selected clock (``--now`` / ``SQR74_NOW``) is only honoured in an
    explicitly isolated ``--mode replay`` or ``--negative-control`` run.  A
    production strict-evidence audit evaluates every expiry against the trusted
    system UTC clock, so an expired stage approval can never be reported valid
    against a historical instant.

    Deterministic negative-control execution is **mutually exclusive** with
    strict production evidence: when ``--mode production`` and
    ``--require-profile-evidence`` are combined, the trusted clock is enforced
    even when ``--negative-control`` is also passed.  The synthetic control
    clock must never govern the freshness of real production inputs.
    """
    if args.mode == "production" and bool(args.require_profile_evidence):
        return require_trusted_clock(args, "production")
    deterministic = args.mode == "replay" or bool(args.negative_control)
    if not deterministic:
        return require_trusted_clock(args, "production")
    return parse_utc(args.now) if args.now else datetime.now(timezone.utc)


def release_profiles(args: argparse.Namespace) -> Dict[str, Any]:
    workflows_dir = Path(args.workflows_dir)
    release_path = workflows_dir / args.release_workflow
    release_text = read_text(release_path)
    cargo_text = read_text(Path(args.cargo_toml))
    now = _profile_clock(args)

    report: Dict[str, Any] = {
        "schema": SCHEMA_REPORT,
        "mode": "release-profiles",
        "workflow": str(release_path),
        "findings": [],
        "phases": {},
        "negative_control": None,
        "profile_evidence": None,
    }
    findings: List[Dict[str, Any]] = report["findings"]

    for error in contract.audit_release_workflow(release_text):
        findings.append(finding("workflow-recipe", error))

    enabled = [name for name, phase in PHASES.items() if phase["status"] == "enabled"]
    if enabled != [ENABLED_PHASE]:
        findings.append(finding("phase-table", f"exactly {ENABLED_PHASE!r} must be enabled, got {enabled}"))
    for name, phase in PHASES.items():
        if phase["status"] not in ("enabled", "pre-verification"):
            findings.append(finding("phase-table", f"phase {name!r} has unknown status {phase['status']!r}"))

    for channel in CHANNELS:
        declared = set(phase_recipe(ENABLED_PHASE, channel))
        frozen = set(contract.CHANNELS[channel])
        if declared != frozen:
            findings.append(
                finding(
                    "frozen-recipe-drift",
                    f"{channel}: guard declares {sorted(declared)} but the frozen contract pins {sorted(frozen)}",
                )
            )

    declared_features = set(cargo_features(cargo_text))
    if not declared_features:
        findings.append(finding("cargo-features", f"{args.cargo_toml} declares no [features] table"))
    for channel in CHANNELS:
        for name in phase_recipe(ENABLED_PHASE, channel):
            if name not in declared_features:
                findings.append(finding("cargo-features", f"enabled recipe feature {name!r} is not declared in Cargo.toml"))

    matrix = workflow_matrix_targets(release_text)
    if matrix != PLATFORMS:
        findings.append(finding("platform-matrix", f"workflow matrix {matrix} != guard platforms {PLATFORMS}"))

    # Locally observable build identity: the artifact version the repository
    # would publish, and the dependency closure Cargo.lock resolves.
    cargo_version = cargo_package_version(cargo_text)
    observed: Dict[str, Any] = {
        "artifact_version": f"v{cargo_version}",
        "lock_sha256": sha256_file(Path(args.cargo_lock)),
        "lock_packages": cargo_lock_packages(read_text(Path(args.cargo_lock))),
    }
    observed["closure_sample"] = f"libra@{cargo_version}"
    for label, path in (("install.sh", Path(args.install_sh)), ("install.ps1", Path(args.install_ps1))):
        try:
            version = install_sh_version(read_text(path)) if label == "install.sh" else install_ps1_version(read_text(path))
        except InputError as exc:
            findings.append(finding("artifact-version-drift", f"{label}: {exc}"))
            continue
        if version != observed["artifact_version"]:
            findings.append(
                finding(
                    "artifact-version-drift",
                    f"{label} pins {version}, the package version is {observed['artifact_version']}",
                )
            )
    if observed["closure_sample"].split("@", 1)[0] not in observed["lock_packages"]:
        findings.append(finding("dependency-closure-incomplete", "Cargo.lock does not resolve the root package"))

    # The required evidence scope is selected here -- never from the evidence
    # document itself -- and the approved dependency closure and the release
    # approval come from independent, digest-pinned inputs.
    scopes, scope_findings = required_profile_scopes(args.profile_scope)
    findings.extend(scope_findings)

    release_approval_manifest: Optional[Dict[str, Any]] = None
    if args.approval_manifest:
        release_approval_manifest = load_json(Path(args.approval_manifest), SCHEMA_MANIFEST)
        # The profile path applies the *complete* manifest admission checks, not
        # a schema-only load: a manifest public admission would refuse must never
        # qualify a build identity.
        findings.extend(manifest_findings(release_approval_manifest, now=now, mode=args.mode))
    elif args.require_profile_evidence:
        findings.append(
            finding(
                "profile-release-approval-missing",
                "--require-profile-evidence needs --approval-manifest: the release approval the build identity and "
                "artifact version must bind to",
            )
        )

    controller_approval: Optional[Dict[str, Any]] = None
    if args.controller_approval:
        controller_approval = load_controller_approval(args, args.mode)
        if controller_approval is not None:
            findings.extend(
                controller_approval_findings(
                    controller_approval,
                    now=now,
                    manifest=release_approval_manifest if release_approval_manifest is not None else {},
                    roster={"roster": []},
                    mode=args.mode,
                    attestation=os.environ.get(CONTROLLER_ATTESTATION_ENV),
                    expected_digest=os.environ.get(CONTROLLER_DIGEST_ENV),
                    check_roster=False,
                )
            )
    elif args.require_profile_evidence:
        findings.append(
            finding(
                "profile-controller-approval-missing",
                "--require-profile-evidence needs --controller-approval: the approved closures and the release "
                "identity must be bound to the digest-pinned controller approval",
            )
        )

    controller_closures: Dict[str, Dict[str, Any]] = {}
    if controller_approval is not None:
        controller_closures = controller_approved_closures(controller_approval, findings)

    approved_closures: Dict[str, List[str]] = {
        scope: list(entry["closure"]) for scope, entry in controller_closures.items()
    }
    if args.approved_closure:
        closure_doc = load_json(Path(args.approved_closure), SCHEMA_APPROVED_CLOSURE)
        raw_scopes = closure_doc.get("scopes") if isinstance(closure_doc, dict) else None
        raw_digests = closure_doc.get("digests") if isinstance(closure_doc, dict) else None
        if not isinstance(raw_scopes, dict):
            findings.append(finding("profile-approved-closure-schema", "the approved closure document carries no scopes"))
        else:
            if not isinstance(raw_digests, dict):
                findings.append(
                    finding(
                        "profile-approved-closure-schema",
                        "the approved closure document carries no per-scope closure digests",
                    )
                )
                raw_digests = {}
            for key, value in raw_scopes.items():
                if not (isinstance(key, str) and isinstance(value, list) and all(isinstance(item, str) for item in value)):
                    findings.append(
                        finding("profile-approved-closure-schema", f"approved closure scope {key!r} is malformed")
                    )
                    continue
                declared = raw_digests.get(key)
                bound = controller_closures.get(key)
                if bound is None:
                    findings.append(
                        finding(
                            "profile-approved-closure-unbound",
                            f"approved closure scope {key!r} is not carried by the digest-pinned controller "
                            "approval; a separately supplied closure document is never authoritative",
                        )
                    )
                    continue
                if declared != bound["closure_digest"] or digest_obj(sorted(value)) != bound["closure_digest"]:
                    findings.append(
                        finding(
                            "profile-approved-closure-unbound",
                            f"approved closure scope {key!r} declares digest {declared!r} but the controller approval "
                            f"binds {bound['closure_digest']}",
                        )
                    )
                    continue
                if sorted(value) != sorted(bound["closure"]):
                    findings.append(
                        finding(
                            "profile-approved-closure-unbound",
                            f"approved closure scope {key!r} does not equal the controller-approved closure",
                        )
                    )
            for key in sorted(set(controller_closures) - set(raw_scopes)):
                findings.append(
                    finding(
                        "profile-approved-closure-unbound",
                        f"the supplied closure document omits controller-approved scope {key!r}",
                    )
                )
    elif args.require_profile_evidence and controller_approval is None:
        findings.append(
            finding(
                "profile-approved-closure-missing",
                "--require-profile-evidence needs the controller-approved dependency closure per scope, against "
                "which the evidence closure must be exactly equal",
            )
        )

    supplied: Dict[str, List[Tuple[str, Any]]] = {}
    for path in args.profile_evidence or []:
        doc = load_json(Path(path), SCHEMA_PROFILE_EVIDENCE)
        if not isinstance(doc, dict):
            findings.append(finding("profile-evidence-schema", f"{path} is not an evidence object"))
            continue
        declared = (doc.get("phase"), doc.get("channel"), doc.get("platform"))
        if not all(isinstance(item, str) for item in declared):
            findings.append(
                finding("profile-evidence-schema", f"{path}: phase/channel/platform must be strings")
            )
            continue
        if declared not in scopes:
            findings.append(
                finding(
                    "profile-evidence-scope-unknown",
                    f"{path}: the document is scoped to {'/'.join(declared)}, which is not a required scope "
                    f"{[scope_key(*item) for item in scopes]}",
                )
            )
            continue
        supplied.setdefault(scope_key(*declared), []).append((str(path), doc))

    evidence_report: Dict[str, Any] = {"provided": bool(supplied), "scopes": {}, "paths": []}
    for phase, channel, platform in scopes:
        key = scope_key(phase, channel, platform)
        entries = supplied.get(key, [])
        evidence_report["paths"].extend(path for path, _ in entries)
        if not entries:
            evidence_report["scopes"][key] = "missing"
            if args.require_profile_evidence:
                findings.append(
                    finding(
                        "profile-evidence-missing",
                        f"{key}: no frozen dependency-closure / build-identity / stage-approval document was supplied",
                    )
                )
            continue
        if len(entries) > 1:
            findings.append(finding("profile-evidence-duplicate", f"{key}: {len(entries)} evidence documents supplied"))
        path, doc = entries[0]
        errors = profile_evidence_findings(
            doc,
            phase=phase,
            channel=channel,
            platform=platform,
            observed=observed,
            now=now,
            approved_closure=approved_closures.get(key),
            require_approved_closure=args.require_profile_evidence,
            release_approval=release_approval_manifest,
        )
        findings.extend(errors)
        evidence_report["scopes"][key] = "rejected" if errors else "accepted"
    report["profile_evidence"] = evidence_report

    # The guard is only effective once every public exit invokes it.  The
    # wiring itself lives in release.yml (owned by the release pipeline), so
    # the default run reports it and only `--require-wiring` fails on it.
    wiring = wiring_findings(release_text)
    report["guard_wired"] = not wiring
    report["guard_wiring"] = {"findings": wiring}
    if args.require_wiring:
        findings.extend(wiring)

    for name, phase in PHASES.items():
        used = sorted({feature for channel in CHANNELS for feature in phase["recipes"][channel]})
        undeclared = [feature for feature in used if feature not in declared_features]
        report["phases"][name] = {
            "status": phase["status"],
            "owner": phase["owner"],
            "recipes": phase["recipes"],
            "undeclared_features": undeclared,
        }
        if phase["status"] == "enabled" and undeclared:
            findings.append(finding("cargo-features", f"enabled phase {name!r} names undeclared features {undeclared}"))

    if args.negative_control:
        report["negative_control"] = _negative_control(observed, now, findings)

    report["ok"] = not findings
    return report


def _negative_control(observed: Dict[str, Any], now: datetime, findings: List[Dict[str, Any]]) -> Dict[str, Any]:
    results: List[Dict[str, Any]] = []
    matched = 0
    blocked = 0
    baseline_ok = 0

    def record(scope: Dict[str, Any], sample: str, codes: List[str], expect_codes: Sequence[str]) -> None:
        nonlocal matched, blocked, baseline_ok
        observed_codes = sorted(set(codes))
        expected = sorted(set(expect_codes))
        ok = observed_codes == expected
        # ``blocked`` counts only samples that really produced findings; a
        # successful baseline sample is reported separately so the report can
        # never overstate the number of rejections.
        if ok:
            matched += 1
            if observed_codes:
                blocked += 1
            else:
                baseline_ok += 1
        results.append(
            {
                **scope,
                "sample": sample,
                "blocked": bool(observed_codes),
                "codes": observed_codes,
                "expected_codes": expected,
                "baseline": not expected,
                "ok": ok,
            }
        )
        if not ok:
            findings.append(
                finding(
                    "negative-control-not-blocked",
                    f"{scope}: sample {sample!r} produced {observed_codes}, expected {expected}",
                )
            )

    # 1. recipe samples, one clean baseline per independent mutation
    for phase in PHASES:
        for channel in CHANNELS:
            scope = {"group": "recipe", "phase": phase, "channel": channel, "platform": "linux-amd64"}
            control = recipe_findings(
                baseline_build(phase, channel), phase=phase, channel=channel, platform="linux-amd64"
            )
            if control:
                findings.append(
                    finding("positive-control-rejected", f"{phase}/{channel}: the frozen sample itself was rejected: {control}")
                )
            for item in deviating_builds(phase, channel):
                errors = recipe_findings(item["build"], phase=phase, channel=channel, platform="linux-amd64")
                record(scope, item["sample"], [error["code"] for error in errors], item["expect_codes"])

    # 2. phase-specific evidence samples (later phases stay explicitly synthetic)
    approved = synthetic_approved_closure(observed)
    for phase in PHASES:
        for channel in CHANNELS:
            for platform in PLATFORMS:
                scope = {"group": "profile-evidence", "phase": phase, "channel": channel, "platform": platform}
                baseline = synthetic_profile_evidence(
                    phase=phase, channel=channel, platform=platform, observed=observed, now=now
                )
                errors = profile_evidence_findings(
                    baseline,
                    phase=phase,
                    channel=channel,
                    platform=platform,
                    observed=observed,
                    now=now,
                    approved_closure=approved,
                )
                codes = [error["code"] for error in errors]
                if PHASES[phase]["status"] == "enabled":
                    record(scope, "baseline-synthetic", codes, ["profile-evidence-synthetic-not-allowed"])
                else:
                    record(scope, "baseline-synthetic", codes, [])
                for item in deviating_profile_evidence(
                    phase=phase, channel=channel, platform=platform, observed=observed, now=now
                ):
                    errors = profile_evidence_findings(
                        item["document"],
                        phase=phase,
                        channel=channel,
                        platform=platform,
                        observed=observed,
                        now=now,
                        approved_closure=approved,
                    )
                    record(scope, item["sample"], [error["code"] for error in errors], item["expect_codes"])

    # 3. the complete public gate across all eight platform/channel combinations
    document = load_json(GO_CASES_FIXTURE, SCHEMA_GO_CASES)
    manifest = document["replay_manifest"]
    roster = load_json(MANAGED_GAP_FIXTURE, SCHEMA_MANAGED_GAP)
    approval = document["replay_controller_approval"]
    control_bundle = document["control_bundle"]
    control_now = parse_utc(document["now"])

    def evaluate(bundle: Dict[str, Any]) -> Dict[str, Any]:
        return evaluate_bundle(
            bundle,
            now=control_now,
            manifest=manifest,
            roster=roster,
            mode="replay",
            controller_approval=approval,
        )

    baseline_verdict = evaluate(control_bundle)
    if baseline_verdict["findings"]:
        findings.append(
            finding("positive-control-rejected", f"the frozen control round was rejected: {baseline_verdict['findings']}")
        )
    for platform in PLATFORMS:
        for channel in CHANNELS:
            scope = {"group": "public-gate", "phase": ENABLED_PHASE, "channel": channel, "platform": platform}
            bundle = json.loads(canonical(control_bundle))
            replacement = "9" * 64
            for record_bundle in bundle["platforms"]:
                if record_bundle["platform"] == platform and record_bundle["channel"] == channel:
                    record_bundle["approved_sha256"] = replacement
                    record_bundle["object"]["sha256"] = replacement
            verdict = evaluate(bundle)
            record(
                scope,
                "bundle-and-approval-substituted",
                [item["code"] for item in verdict["findings"]],
                ["approval-manifest-digest-mismatch", "artifact-digest-not-approved"],
            )

    cross_version = [
        (
            "tag-drift",
            [(["tag"], "v9.9.9")],
            [
                "approval-manifest-release-mismatch",
                "installer-piece-request-mismatch",
                "installer-version-mismatch",
                "permit-binding-mismatch",
            ],
        ),
        (
            "installer-version-drift",
            [(["installer", "install_sh", "default_version"], "v0.0.1")],
            [
                "go-missing",
                "installer-below-floor",
                "installer-manifest-version-mismatch",
                "installer-version-mismatch",
                "piece-version-mismatch",
            ],
        ),
        (
            "installer-bundle-and-approval-substituted",
            [
                (["installer", "install_sh", "sha256"], "7" * 64),
                (["installer", "install_sh", "approved_sha256"], "7" * 64),
                (["installer", "install_sh", "approval", "sha256"], "7" * 64),
            ],
            ["installer-manifest-digest-mismatch"],
        ),
    ]
    for label, edits, expect in cross_version:
        scope = {"group": "cross-version", "phase": ENABLED_PHASE, "channel": "stable", "platform": "linux-amd64"}
        bundle = json.loads(canonical(control_bundle))
        for path, value in edits:
            node = bundle
            for element in path[:-1]:
                node = node[element]
            node[path[-1]] = value
        verdict = evaluate(bundle)
        record(scope, label, [item["code"] for item in verdict["findings"]], expect)

    labels = [f"{item['group']}/{item['phase']}/{item['channel']}/{item['platform']}/{item['sample']}" for item in results]
    if len(labels) != len(set(labels)):
        findings.append(finding("negative-control-duplicate", "the negative control contains duplicate samples"))
    return {
        "samples": len(results),
        "matched": matched,
        "blocked": blocked,
        "baseline_ok": baseline_ok,
        "results": results,
    }


# --------------------------------------------------------------------------- #
# --verify-handover / --check-handover-receipts
# --------------------------------------------------------------------------- #


def resolve_git_head(checkout: Path) -> str:
    git_dir = checkout / ".git"
    if git_dir.is_file():
        pointer = read_text(git_dir).strip()
        if not pointer.startswith("gitdir:"):
            raise InputError(f"{git_dir} is not a gitdir pointer")
        git_dir = (checkout / pointer.split(":", 1)[1].strip()).resolve()
    head = read_text(git_dir / "HEAD").strip()
    if head.startswith("ref:"):
        ref = head.split(":", 1)[1].strip()
        ref_file = git_dir / ref
        if ref_file.is_file():
            return read_text(ref_file).strip()
        packed = git_dir / "packed-refs"
        if packed.is_file():
            for line in read_text(packed).splitlines():
                if line.startswith("#") or line.startswith("^"):
                    continue
                parts = line.split()
                if len(parts) == 2 and parts[1] == ref:
                    return parts[0]
        raise InputError(f"{checkout}: cannot resolve {ref}")
    if is_sha1(head):
        return head
    raise InputError(f"{checkout}: unreadable HEAD {head!r}")


def verify_handover(args: argparse.Namespace) -> Dict[str, Any]:
    checkout_value = args.backend_checkout or os.environ.get("LIBRA_BACKEND_CHECKOUT")
    cf_sha = args.backend_cf_sha or os.environ.get("LIBRA_BACKEND_CF_SHA")
    if not checkout_value:
        raise InputError("--backend-checkout / LIBRA_BACKEND_CHECKOUT is required")
    if not cf_sha:
        raise InputError("--backend-cf-sha / LIBRA_BACKEND_CF_SHA is required")
    if not is_sha1(cf_sha):
        raise InputError(f"backend cf sha {cf_sha!r} is not a 40-hex object id")
    if not is_positive_int(args.attempt):
        raise InputError("--attempt must be a positive integer")
    checkout = Path(checkout_value)
    if not checkout.is_dir():
        raise InputError(f"backend checkout {checkout} is not a directory")

    findings: List[Dict[str, Any]] = []
    mode = args.mode
    # ``--mode replay`` ALWAYS produces synthetic receipts: a replay invocation
    # can never emit a nonsynthetic receipt set, whatever flag it was given.
    if mode == "replay":
        synthetic = True
    else:
        synthetic = False
        if args.synthetic_handover:
            findings.append(
                finding(
                    "handover-synthetic-not-production",
                    "--synthetic-handover is restricted to --mode replay; a production emission can never be "
                    "synthetic",
                )
            )

    # Production observes the trusted system UTC clock; a caller-selected
    # instant is an input error, exactly like every other production entrypoint.
    if mode == "production":
        moment = require_trusted_clock(args, mode)
    else:
        moment = parse_utc(args.now) if args.now else datetime.now(timezone.utc)

    if os.environ.get("LIBRA_TEST") != "1":
        findings.append(
            finding(
                "handover-test-hooks-missing",
                "the real comparison must run with LIBRA_TEST=1; without it the upgrade contract target "
                "cannot exercise its signed-vector paths",
            )
        )
    head = resolve_git_head(checkout)
    if head != cf_sha:
        findings.append(finding("backend-not-pinned", f"backend checkout HEAD {head} != approved cf sha {cf_sha}"))

    for kind in HANDOVER_KINDS:
        client = REPO_ROOT / HANDOVER_FIXTURES[kind]
        backend = checkout / BACKEND_FIXTURES[kind]
        if not backend.is_file():
            findings.append(finding("handover-fixture-missing", f"{kind}: backend fixture {backend} is missing"))
            continue
        if sha256_file(client) != sha256_file(backend):
            findings.append(
                finding("handover-fixture-digest-mismatch", f"{kind}: client and backend fixtures are not byte-identical")
            )

    command = list(args.command or [])
    if not command:
        raise InputError("--verify-handover needs a wrapped command after '--'")
    if not synthetic:
        findings.extend(handover_command_findings(command, where="wrapped command"))

    # The observation window belongs to the controller.  Production emission
    # runs the *complete* controller admission checks -- including the external
    # canonical digest binding -- before the comparison is allowed to run at all.
    window_start: Optional[datetime] = None
    approval: Optional[Dict[str, Any]] = None
    manifest: Optional[Dict[str, Any]] = None
    if not synthetic:
        if not args.approval_manifest:
            findings.append(
                finding(
                    "handover-manifest-missing",
                    "production emission requires --approval-manifest: the backend revision and the attempt window "
                    "are owned by the controller manifest",
                )
            )
        else:
            manifest = load_manifest(args, mode)
            findings.extend(manifest_findings(manifest, now=moment, mode=mode))
            backend = manifest.get("backend") if isinstance(manifest.get("backend"), dict) else {}
            approved_cf_sha = backend.get("cf_sha")
            if approved_cf_sha != cf_sha:
                findings.append(
                    finding(
                        "handover-cf-mismatch",
                        f"the emission pins backend revision {cf_sha!r} but the admitted manifest approves "
                        f"{approved_cf_sha!r}",
                    )
                )
            # Every configured revision is validated independently, so a matching
            # command-line value can never mask a disagreeing environment value.
            for label, supplied in (
                ("--backend-cf-sha", args.backend_cf_sha),
                ("LIBRA_BACKEND_CF_SHA", os.environ.get("LIBRA_BACKEND_CF_SHA")),
            ):
                if supplied and supplied != approved_cf_sha:
                    findings.append(
                        finding(
                            "handover-cf-mismatch",
                            f"the configured backend revision {supplied!r} (from {label}) != the admitted "
                            f"manifest's {approved_cf_sha!r}",
                        )
                    )
            # The local client and backend fixture bytes must be the ones the
            # admitted manifest approves **before** the comparison may run: a
            # matching client/backend pair that is not the controller-approved
            # fixture revision must never produce receipts.
            admitted_fixtures = manifest_handover_fixtures(manifest)
            for kind in HANDOVER_KINDS:
                pinned = admitted_fixtures.get(kind)
                if not isinstance(pinned, dict) or not is_sha256(pinned.get("sha256")):
                    findings.append(
                        finding(
                            "handover-fixture-unapproved",
                            f"{kind}: the admitted manifest approves no usable handover fixture digest",
                        )
                    )
                    continue
                client_digest = sha256_file(REPO_ROOT / HANDOVER_FIXTURES[kind])
                if client_digest != pinned["sha256"]:
                    findings.append(
                        finding(
                            "handover-fixture-not-approved",
                            f"{kind}: the local client fixture digests to {client_digest} but the admitted manifest "
                            f"approves {pinned['sha256']}",
                        )
                    )
                backend_path = checkout / BACKEND_FIXTURES[kind]
                if backend_path.is_file():
                    backend_digest = sha256_file(backend_path)
                    if backend_digest != pinned["sha256"]:
                        findings.append(
                            finding(
                                "handover-fixture-not-approved",
                                f"{kind}: the backend fixture digests to {backend_digest} but the admitted manifest "
                                f"approves {pinned['sha256']}",
                            )
                        )
            release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}
            if release.get("attempt") != args.attempt:
                findings.append(
                    finding(
                        "handover-attempt-mismatch",
                        f"--attempt {args.attempt} != the manifest's approved attempt {release.get('attempt')!r}",
                    )
                )
        try:
            approval = load_controller_approval(args, mode)
        except InputError as exc:
            findings.append(finding("controller-approval-missing", str(exc)))
        if approval is not None:
            findings.extend(
                controller_approval_findings(
                    approval,
                    now=moment,
                    manifest=manifest if manifest is not None else {},
                    roster={"roster": []},
                    mode=mode,
                    attestation=os.environ.get(CONTROLLER_ATTESTATION_ENV),
                    expected_digest=os.environ.get(CONTROLLER_DIGEST_ENV),
                    check_roster=False,
                )
            )
            raw_start = approval.get("attempt_started_at")
            if isinstance(raw_start, str):
                try:
                    window_start = parse_utc(raw_start)
                except ValueError:
                    window_start = None
            if window_start is None:
                findings.append(
                    finding(
                        "handover-window-unauthoritative",
                        "the controller approval carries no usable attempt_started_at",
                    )
                )

    exit_code = 0
    evidence_by_kind: Dict[str, Dict[str, Any]] = {}
    if not findings:
        env = dict(os.environ)
        env["LIBRA_BACKEND_CHECKOUT"] = str(checkout)
        env["LIBRA_BACKEND_CF_SHA"] = cf_sha
        completed = subprocess.run(command, cwd=str(REPO_ROOT), env=env, capture_output=True, text=True)
        if completed.stdout:
            sys.stderr.write(completed.stdout)
        if completed.stderr:
            sys.stderr.write(completed.stderr)
        exit_code = completed.returncode
        if exit_code != 0:
            findings.append(finding("handover-command-failed", f"the wrapped command exited {exit_code}"))
        records, parse_findings = parse_handover_evidence(completed.stdout)
        findings.extend(parse_findings)
        counts: Dict[str, int] = {}
        for record in records:
            kind = record.get("kind")
            if not isinstance(kind, str) or kind not in HANDOVER_KINDS:
                findings.append(finding("handover-evidence-unknown", f"evidence names unknown comparison {kind!r}"))
                continue
            counts[kind] = counts.get(kind, 0) + 1
            evidence_by_kind[kind] = record
        for kind in HANDOVER_KINDS:
            if counts.get(kind, 0) == 0:
                findings.append(
                    finding(
                        "handover-evidence-missing",
                        f"the comparison emitted no {HANDOVER_EVIDENCE_MARKER} evidence for {kind!r}",
                    )
                )
            elif counts[kind] > 1:
                findings.append(finding("handover-evidence-duplicate", f"{counts[kind]} evidence records for {kind!r}"))

    # The observation instant and the observation window belong to the
    # controller: a real emission refuses a caller-selected clock and binds the
    # window to the external controller approval reference.
    observed_at = format_utc(moment)
    doc: Dict[str, Any] = {
        "schema": SCHEMA_HANDOVER_RECEIPTS,
        "mode": "verify-handover",
        "synthetic": synthetic,
        "cf_sha": cf_sha,
        "attempt": args.attempt,
        "receipts": [],
        "findings": findings,
        "ok": not findings,
    }
    if findings:
        if args.receipt_out:
            doc["findings"] = findings + [
                finding("handover-receipt-not-written", "no receipt is written for a failed verification")
            ]
        return doc

    built = build_handover_receipts(
        cf_sha=cf_sha,
        attempt=args.attempt,
        command=command,
        exit_code=exit_code,
        observed_at=observed_at,
        evidence=evidence_by_kind,
        synthetic=synthetic,
    )
    findings.extend(
        handover_receipt_findings(
            built,
            pinned_cf_sha=cf_sha,
            attempt=args.attempt,
            window_start=window_start if window_start is not None else moment,
            window_end=moment,
            # Production emission validates the generated receipts against the
            # **admitted manifest's** fixture index; the frozen local fixtures
            # stay reserved for explicit synthetic replay.
            approved_fixtures=(
                manifest_handover_fixtures(manifest)
                if (not synthetic and manifest is not None)
                else frozen_handover_fixtures()
            ),
            allow_synthetic=synthetic,
        )
    )
    doc = built
    doc["mode"] = "verify-handover"
    doc["findings"] = findings
    doc["ok"] = not findings
    if args.receipt_out:
        out_path = Path(args.receipt_out)
        if out_path.exists():
            existing = load_json(out_path, SCHEMA_HANDOVER_RECEIPTS)
            if existing.get("cf_sha") == cf_sha:
                findings.append(finding("handover-receipt-duplicate", f"{out_path} already holds receipts for {cf_sha}"))
                doc["findings"] = findings
                doc["ok"] = False
        if not findings:
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(canonical(doc) + "\n", encoding="utf-8")
    return doc


def check_handover_receipts(args: argparse.Namespace) -> Dict[str, Any]:
    # Every configured backend revision is validated **independently**.  A
    # matching command-line value must never mask a disagreeing environment
    # value (nor the other way round).
    cli_cf_sha = args.backend_cf_sha
    env_cf_sha = os.environ.get("LIBRA_BACKEND_CF_SHA")
    supplied_revisions = [
        ("--backend-cf-sha", cli_cf_sha),
        ("LIBRA_BACKEND_CF_SHA", env_cf_sha),
    ]
    supplied_revisions = [(label, value) for label, value in supplied_revisions if value]
    supplied_cf_sha = cli_cf_sha or env_cf_sha
    if not is_positive_int(args.attempt):
        raise InputError("--attempt must be a positive integer")
    mode = args.mode
    doc = load_json(Path(args.check_handover_receipts))
    now = require_trusted_clock(args, mode)
    findings: List[Dict[str, Any]] = []
    manifest: Optional[Dict[str, Any]] = None
    window_start: Optional[datetime] = None
    not_before: Optional[datetime] = None
    if args.approval_manifest:
        manifest = load_json(Path(args.approval_manifest), SCHEMA_MANIFEST)
        # The complete production manifest admission checks apply here too: a
        # receipt set must never be revalidated against a manifest that public
        # admission would itself refuse.
        findings.extend(manifest_findings(manifest, now=now, mode=mode))
        release = manifest.get("release") if isinstance(manifest.get("release"), dict) else {}
        raw_start = release.get("attempt_started_at")
        if isinstance(raw_start, str):
            try:
                window_start = parse_utc(raw_start)
            except ValueError:
                window_start = None
        raw_issued = manifest.get("issued_at")
        if isinstance(raw_issued, str):
            try:
                not_before = parse_utc(raw_issued)
            except ValueError:
                not_before = None
        if args.attempt != release.get("attempt"):
            findings.append(
                finding(
                    "handover-attempt-mismatch",
                    f"--attempt {args.attempt} != the manifest's approved attempt {release.get('attempt')!r}",
                )
            )
        # The required backend revision is *derived* from the admitted
        # manifest, never from the command line or the environment.  Every
        # supplied revision that disagrees is refused exactly like
        # ``_handover_findings()`` refuses a disagreeing bundle revision.
        backend = manifest.get("backend") if isinstance(manifest.get("backend"), dict) else {}
        cf_sha = backend.get("cf_sha")
        if not is_sha1(cf_sha):
            findings.append(
                finding(
                    "approval-manifest-backend",
                    f"the admitted manifest carries no usable backend.cf_sha ({cf_sha!r})",
                )
            )
            cf_sha = cf_sha if isinstance(cf_sha, str) else ""
        for label, supplied in supplied_revisions:
            if supplied != cf_sha:
                findings.append(
                    finding(
                        "handover-cf-mismatch",
                        f"the supplied backend revision {supplied!r} (from {label}) != the admitted manifest's "
                        f"{cf_sha!r}; the required revision is derived from the manifest, not from the caller",
                    )
                )
    elif mode == "production":
        raise InputError(
            "production revalidation requires --approval-manifest: the receipt window is owned by the controller, "
            "not by command-line arguments"
        )
    else:
        if not supplied_cf_sha:
            raise InputError("--backend-cf-sha / LIBRA_BACKEND_CF_SHA is required")
        cf_sha = supplied_cf_sha
    approval: Optional[Dict[str, Any]] = None
    if mode == "production":
        if args.window_start:
            raise InputError("--window-start is restricted to replay and isolated test mode")
        if window_start is None:
            findings.append(
                finding(
                    "handover-window-unauthoritative",
                    "the approval manifest carries no authoritative attempt_started_at, so the receipt window "
                    "cannot be established",
                )
            )
        approval = load_controller_approval(args, mode)
        if approval is not None and manifest is not None:
            findings.extend(
                controller_approval_findings(
                    approval,
                    now=now,
                    manifest=manifest,
                    roster={"roster": []},
                    mode=mode,
                    attestation=os.environ.get(CONTROLLER_ATTESTATION_ENV),
                    expected_digest=os.environ.get(CONTROLLER_DIGEST_ENV),
                    check_roster=False,
                )
            )
            # The receipt set's own attempt must be a positive integer and must
            # match the authorized attempt, exactly like ``_handover_findings()``
            # checks the bundle's ``handover.attempt``.
            if not is_positive_int(doc.get("attempt")):
                findings.append(
                    finding(
                        "handover-attempt-mismatch",
                        f"receipt set attempt {doc.get('attempt')!r} is not a positive integer; a boolean or "
                        "malformed attempt may never satisfy the controller-approved attempt",
                    )
                )
            elif doc.get("attempt") != approval.get("attempt"):
                findings.append(
                    finding(
                        "handover-attempt-mismatch",
                        f"receipt set attempt {doc.get('attempt')!r} != the controller-approved attempt "
                        f"{approval.get('attempt')!r}",
                    )
                )
    else:
        window_start = parse_utc(args.window_start) if args.window_start else (window_start or now)
    approved_fixtures = manifest_handover_fixtures(manifest) if manifest is not None else frozen_handover_fixtures()
    findings.extend(
        handover_receipt_findings(
            doc,
            pinned_cf_sha=cf_sha,
            attempt=args.attempt,
            window_start=window_start if window_start is not None else now,
            window_end=now,
            approved_fixtures=approved_fixtures,
            allow_synthetic=bool(args.allow_synthetic) and mode != "production",
            not_before=not_before,
            controller_approval=approval,
            mode=mode,
        )
    )
    return {"schema": SCHEMA_REPORT, "mode": "check-handover-receipts", "findings": findings, "ok": not findings}


# --------------------------------------------------------------------------- #
# --installer-cases
# --------------------------------------------------------------------------- #


def _write(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)


def installer_piece_findings(
    state: Dict[str, Any],
    piece: Dict[str, Any],
    *,
    now: datetime,
    disk_digest: str,
    required_categories: Sequence[str] = INSTALLER_RECEIPT_CATEGORIES,
    eligible: bool = True,
) -> List[Dict[str, Any]]:
    """Per-piece approval of one shared installer script, re-evaluated per piece.

    ``eligible=False`` marks a piece that is already published: it is still
    validated structurally, but it never receives a re-upload decision, so its
    GO, expiry and withdrawal state cannot mask or unlock the pending piece.
    """
    out: List[Dict[str, Any]] = []
    name = piece.get("name")
    version = piece.get("version")
    if not isinstance(name, str) or not isinstance(version, str):
        out.append(finding("piece-name-malformed", f"the piece record {piece!r} is malformed"))
        return out
    approved = state.get("approved", {}).get(name)
    if approved is None:
        out.append(finding("piece-not-approved", f"{name}: no approval record"))
        return out
    if approved.get("version") != version:
        out.append(finding("piece-version-mismatch", f"{name}: approved {approved.get('version')!r} != {version!r}"))
    if approved.get("sha256") != piece.get("sha256"):
        out.append(finding("piece-wrong", f"{name}: presented digest is not the approved piece"))
    if approved.get("sha256") != disk_digest:
        out.append(finding("piece-drift", f"{name}: the script on disk drifted after approval"))
    if not eligible:
        return out
    if name in state.get("withdrawn", {}):
        out.append(finding("piece-withdrawn", f"{name}: approval was withdrawn ({state['withdrawn'][name]})"))
    categories = approved.get("receipt_categories")
    if not isinstance(categories, list) or any(not isinstance(item, str) for item in categories):
        out.append(finding("piece-receipt-category-missing", f"{name}: the approval records no receipt categories"))
    else:
        for category in required_categories:
            if category not in categories:
                out.append(finding("piece-receipt-category-missing", f"{name}: receipt category {category!r} is missing"))
    expires = approved.get("expires_at")
    try:
        moment = parse_utc(expires)
    except ValueError as exc:
        out.append(finding("piece-expiry-malformed", f"{name}: {exc}"))
        moment = None
    if moment is not None and now > moment:
        out.append(finding("piece-expired", f"{name}: approval expired at {expires}"))
    go = state.get("go", {}).get((name, version))
    if go is None:
        out.append(finding("go-missing", f"{name}: version {version!r} has no GO of its own"))
    else:
        try:
            go_expires = parse_utc(go.get("expires_at"))
        except ValueError as exc:
            out.append(finding("go-malformed", f"{name}: {exc}"))
            go_expires = None
        if go_expires is not None and now > go_expires:
            out.append(finding("go-expired", f"{name}: the GO for {version!r} expired at {go.get('expires_at')}"))
    for prerequisite in state.get("requires_published", {}).get(name, ()):
        if prerequisite not in state.get("published", ()):
            out.append(finding("release-ordering", f"{name}: {prerequisite} is not published yet"))
    try:
        if semver_tuple(version) < semver_tuple(INSTALLER_VERSION_FLOOR):
            out.append(finding("installer-below-floor", f"{name}: {version} is below {INSTALLER_VERSION_FLOOR}"))
    except ValueError as exc:
        out.append(finding("installer-version-malformed", f"{name}: {exc}"))
    return out


def safe_object_path(directory: Path, name: str) -> Tuple[Optional[Path], Optional[str]]:
    """Return the regular, non-symlink file beneath ``directory`` or why it is unusable."""
    if not isinstance(name, str) or not name or name in (".", ".."):
        return None, "name-invalid"
    if "/" in name or "\\" in name or "\x00" in name:
        return None, "name-invalid"
    candidate = directory / name
    if candidate.is_symlink():
        return None, "not-regular"
    if not candidate.is_file():
        return None, "missing"
    try:
        resolved = candidate.resolve()
        root = directory.resolve()
    except OSError:
        return None, "outside-dir"
    if resolved.parent != root:
        return None, "outside-dir"
    return candidate, None


def windows_object_findings(directory: Path, name: str, approved_digest: str) -> List[Dict[str, Any]]:
    """Both Windows install paths use the suffixless object and its .exe twin."""
    out: List[Dict[str, Any]] = []
    plain, plain_problem = safe_object_path(directory, name)
    twin, twin_problem = safe_object_path(directory, name + ".exe")
    for label, path, problem in ((name, plain, plain_problem), (name + ".exe", twin, twin_problem)):
        if problem == "missing":
            out.append(finding("windows-object-missing", f"{label} is missing"))
        elif problem is not None:
            out.append(finding("windows-object-not-regular", f"{label} is not a regular file beneath {directory} ({problem})"))
    if out:
        return out
    plain_digest = sha256_file(plain)
    twin_digest = sha256_file(twin)
    if plain_digest != twin_digest:
        out.append(finding("windows-object-substituted", f"{name} and {name}.exe are not byte-identical"))
    if plain_digest != approved_digest:
        out.append(finding("windows-object-digest-mismatch", f"{name}: {plain_digest} != approved {approved_digest}"))
    return out


#: Static markers the two shared installers must keep.
INSTALL_SH_MARKERS = (
    ("baseline-lock", 'semver_less "$STABLE_VERSION" "${DEFAULT_VERSION#v}"'),
    ("stable-layout", "https://download.libra.tools/libra/releases/v${STABLE_VERSION}/libra-${platform_key}"),
    ("beta-layout", "https://download.libra.tools/libra/releases/beta/v${STABLE_VERSION}/libra-${platform_key}"),
)
INSTALL_PS1_MARKERS = (
    ("baseline-lock", '[version]$payloadVersion -lt [version]$DefaultVersion.TrimStart("v")'),
    ("signed-path", "Resolve-ReleaseChannel -TargetChannel $Channel"),
    ("unverified-path", "-Version pins a historic version"),
    ("object-name", '$ReleaseAsset = "libra-windows-amd64.exe"'),
)


def real_installer_findings(*, cargo_toml: Path, install_sh: Path, install_ps1: Path) -> List[Dict[str, Any]]:
    """Check the real shared installers against the frozen installer policy."""
    out: List[Dict[str, Any]] = []
    sh_text = read_text(install_sh)
    ps1_text = read_text(install_ps1)
    cargo_version = cargo_package_version(read_text(cargo_toml))
    sh_version = install_sh_version(sh_text)
    ps1_version = install_ps1_version(ps1_text)
    if sh_version != f"v{cargo_version}":
        out.append(finding("installer-version-mismatch", f"install.sh pins {sh_version}, Cargo.toml says v{cargo_version}"))
    if ps1_version != sh_version:
        out.append(finding("installer-version-mismatch", f"install.ps1 pins {ps1_version}, install.sh pins {sh_version}"))
    floor = semver_tuple(INSTALLER_VERSION_FLOOR)
    for label, version in (("install.sh", sh_version), ("install.ps1", ps1_version)):
        if semver_tuple(version) < floor:
            out.append(finding("installer-below-floor", f"{label} pins {version}, below {INSTALLER_VERSION_FLOOR}"))
    for marker, needle in INSTALL_SH_MARKERS:
        if needle not in sh_text:
            out.append(finding("installer-marker-missing", f"install.sh lost the {marker!r} marker"))
    for marker, needle in INSTALL_PS1_MARKERS:
        if needle not in ps1_text:
            out.append(finding("installer-marker-missing", f"install.ps1 lost the {marker!r} marker"))
    return out


def installer_cases(args: argparse.Namespace) -> Dict[str, Any]:
    """Drive the shared-installer matrix against an isolated, stateful ledger.

    The publication ledger only advances after a *successful* ``publish()``
    attempt, so every scenario below is a real state transition rather than an
    independently constructed dictionary.
    """
    now = parse_utc(args.now) if args.now else datetime.now(timezone.utc)
    cases: List[Dict[str, Any]] = []
    findings: List[Dict[str, Any]] = []
    attempts: List[Dict[str, Any]] = []

    def record(case_id: str, description: str, errors: List[Dict[str, Any]], expect_blocked: bool, expect_codes: Sequence[str] = ()) -> None:
        blocked = bool(errors)
        codes = sorted({item["code"] for item in errors})
        ok = blocked == expect_blocked and (not expect_codes or codes == sorted(set(expect_codes)))
        cases.append(
            {
                "id": case_id,
                "description": description,
                "blocked": blocked,
                "expected_blocked": expect_blocked,
                "codes": codes,
                "expected_codes": sorted(set(expect_codes)),
                "ok": ok,
            }
        )
        if not ok:
            findings.append(
                finding(
                    "installer-case-mismatch",
                    f"{case_id}: blocked={blocked} expected={expect_blocked} codes={codes} expected_codes={sorted(set(expect_codes))}",
                )
            )

    with tempfile.TemporaryDirectory(prefix="sqr74-installer-") as scratch:
        root = Path(scratch)
        old_version = INSTALLER_VERSION_FLOOR
        new_version = "v" + ".".join(
            str(part + 1) if index == 2 else str(part)
            for index, part in enumerate(semver_tuple(INSTALLER_VERSION_FLOOR))
        )
        versions = {"old": old_version, "new": new_version}
        paths: Dict[Tuple[str, str], Path] = {}
        digests: Dict[Tuple[str, str], str] = {}
        for label, version in versions.items():
            for script in INSTALLER_PIECES.values():
                payload = (
                    b"#!/bin/sh\n# sqr74 synthetic installer\nDEFAULT_VERSION=\"%s\"\n" % version.encode()
                    if script == "install.sh"
                    else b"# sqr74 synthetic installer\r\n$DefaultVersion = \"%s\"\r\n" % version.encode()
                )
                path = root / label / script
                _write(path, payload)
                # The digest must come from a real read of the file on disk.
                if path.read_bytes() != payload:  # pragma: no cover - defensive
                    raise InputError(f"{path} did not round-trip")
                paths[(label, script)] = path
                digests[(label, script)] = sha256_file(path)

        expiry = format_utc(now + timedelta(days=7))

        def approval(version: str, digest: str, **overrides: Any) -> Dict[str, Any]:
            base = {
                "version": version,
                "sha256": digest,
                "expires_at": expiry,
                "receipt_categories": list(INSTALLER_RECEIPT_CATEGORIES),
            }
            base.update(overrides)
            return base

        def approvals_for(label: str, **overrides: Any) -> Dict[str, Any]:
            return {
                script: approval(versions[label], digests[(label, script)], **overrides)
                for script in INSTALLER_PIECES.values()
            }

        def go_for(label: str, scripts: Sequence[str] = tuple(INSTALLER_PIECES.values()), expires: Optional[str] = None) -> Dict[Tuple[str, str], Dict[str, Any]]:
            # GO records are keyed by (installer identity, version): one script
            # may never satisfy another script's GO for the same version.
            return {(script, versions[label]): {"expires_at": expires or expiry} for script in scripts}

        def state(
            approved: Dict[str, Any],
            *,
            go: Optional[Dict[Tuple[str, str], Dict[str, Any]]] = None,
            withdrawn: Optional[Dict[str, str]] = None,
            published: Sequence[str] = (),
            requires_published: Optional[Dict[str, Sequence[str]]] = None,
        ) -> Dict[str, Any]:
            return {
                "approved": approved,
                "withdrawn": withdrawn or {},
                "go": go if go is not None else {},
                "published": tuple(published),
                "requires_published": requires_published or {},
            }

        def piece(label: str, script: str) -> Dict[str, Any]:
            return {
                "name": script,
                "version": versions[label],
                "sha256": digests[(label, script)],
            }

        def publish(
            label: str,
            script: str,
            current: Dict[str, Any],
            note: str,
            ledger: Dict[str, Dict[str, Any]],
        ) -> List[Dict[str, Any]]:
            presented = piece(label, script)
            already = script in ledger
            errors = installer_piece_findings(
                current,
                presented,
                now=now,
                disk_digest=sha256_file(paths[(label, script)]),
                eligible=not already,
            )
            if already:
                errors = errors + [
                    finding(
                        "piece-already-published",
                        f"{script}: {ledger[script]['version']} is already published; a published piece may never "
                        "receive a re-upload approval",
                    )
                ]
            attempts.append(
                {
                    "note": note,
                    "piece": script,
                    "version": presented["version"],
                    "sha256": presented["sha256"],
                    "blocked": bool(errors),
                    "codes": sorted({item["code"] for item in errors}),
                }
            )
            # The ledger advances only after a successful publication attempt.
            if not errors:
                ledger[script] = {"version": presented["version"], "sha256": presented["sha256"]}
            return errors

        binaries = ("binary-upload-stable", "binary-upload-beta")

        # 1. the old release: both scripts approved and published in order
        old_ledger: Dict[str, Dict[str, Any]] = {}
        old_state = state(approvals_for("old"), go=go_for("old"), published=binaries)
        errors = publish("old", "install.sh", old_state, "old release, first piece", old_ledger)
        errors += publish("old", "install.ps1", old_state, "old release, second piece", old_ledger)
        record(
            "adjacent-two-versions-both-scripts-happy",
            "the old version's two scripts approve and publish in order",
            errors,
            False,
        )
        if sorted(old_ledger) != sorted(INSTALLER_PIECES.values()):
            findings.append(finding("installer-case-mismatch", "the old release did not publish both pieces"))

        # 2. a published piece may never receive a re-upload approval
        errors = publish("old", "install.sh", old_state, "re-upload of a published piece", old_ledger)
        record(
            "reupload-already-published-piece",
            "an already published piece never receives a re-upload approval",
            errors,
            True,
            ["piece-already-published"],
        )

        # 3. the adjacent version transition on a fresh ledger: the first piece
        #    succeeds, so the state really is mixed before the second attempt.
        new_ledger: Dict[str, Dict[str, Any]] = {}
        new_state = state(approvals_for("new"), go=go_for("new"), published=binaries)
        errors = publish("new", "install.sh", new_state, "new version, first piece", new_ledger)
        record(
            "second-version-transition",
            "the adjacent version's first piece publishes and advances the ledger",
            errors,
            False,
        )
        if list(new_ledger) != ["install.sh"] or new_ledger["install.sh"]["version"] != versions["new"]:
            findings.append(
                finding(
                    "installer-case-mismatch",
                    f"the mixed state after the first piece is wrong: {new_ledger}",
                )
            )

        # 4. the mixed state: the old second piece presented against the new approval
        errors = publish("old", "install.ps1", new_state, "mixed state, old piece against the new approval", new_ledger)
        record(
            "mixed-state-old-ps1-against-new-approval",
            "presenting the old piece against the new approval is rejected",
            errors,
            True,
            ["go-missing", "piece-version-mismatch", "piece-wrong", "piece-drift"],
        )

        # 5. the mixed state: the old second piece against its own still-valid approval
        mixed_ledger: Dict[str, Dict[str, Any]] = dict(new_ledger)
        mixed_state = state(
            {
                "install.sh": approval(versions["new"], digests[("new", "install.sh")]),
                "install.ps1": approval(versions["old"], digests[("old", "install.ps1")]),
            },
            go={**go_for("new", ("install.sh",)), **go_for("old", ("install.ps1",))},
            published=binaries,
        )
        errors = publish("old", "install.ps1", mixed_state, "mixed state, old install.ps1", mixed_ledger)
        record(
            "mixed-state-old-ps1-still-approved",
            "a mixed old/new state approves the still-approved old piece",
            errors,
            False,
        )

        # 6. withdrawal after the first piece was already published
        withdrawn_ledger: Dict[str, Dict[str, Any]] = dict(new_ledger)
        withdrawn_state = state(
            approvals_for("new"),
            go=go_for("new"),
            withdrawn={"install.ps1": "controller withdrew after the first piece"},
            published=binaries,
        )
        errors = publish("new", "install.ps1", withdrawn_state, "withdrawal after the first piece", withdrawn_ledger)
        record(
            "withdrawn-after-first-piece",
            "approval withdrawn after the first piece was published blocks the second piece",
            errors,
            True,
            ["piece-withdrawn"],
        )
        if "install.ps1" in withdrawn_ledger:
            findings.append(finding("installer-case-mismatch", "a withdrawn piece must never enter the ledger"))

        # 7. an expired GO of one piece is never masked by the other piece's GO
        expired_go_ledger: Dict[str, Dict[str, Any]] = {}
        expired_go_state = state(
            approvals_for("new"),
            go={
                **go_for("new", ("install.sh",)),
                **go_for("new", ("install.ps1",), expires=format_utc(now - timedelta(hours=1))),
            },
            published=binaries,
        )
        errors = publish("new", "install.ps1", expired_go_state, "expired GO on the second piece", expired_go_ledger)
        record(
            "expired-go-of-second-piece-not-masked",
            "the second piece's expired GO is not masked by the first piece's valid GO",
            errors,
            True,
            ["go-expired"],
        )
        errors = publish("new", "install.sh", expired_go_state, "valid GO on the first piece", expired_go_ledger)
        record(
            "valid-go-of-first-piece",
            "the first piece keeps its own valid GO",
            errors,
            False,
        )

        # 8. individual receipt-category removal: every category, one at a time,
        #    for each script
        for script in INSTALLER_PIECES.values():
            for category in INSTALLER_RECEIPT_CATEGORIES:
                reduced = [item for item in INSTALLER_RECEIPT_CATEGORIES if item != category]
                broken_state = state(
                    {
                        name: approval(
                            versions["new"],
                            digests[("new", name)],
                            receipt_categories=reduced if name == script else list(INSTALLER_RECEIPT_CATEGORIES),
                        )
                        for name in INSTALLER_PIECES.values()
                    },
                    go=go_for("new"),
                    published=binaries,
                )
                errors = publish(
                    "new",
                    script,
                    broken_state,
                    f"receipt removal {category} on {script}",
                    {},
                )
                record(
                    f"individual-receipt-removal-{script.replace('.', '-')}-{category}",
                    f"removing the {category!r} receipt category from {script} is rejected",
                    errors,
                    True,
                    ["piece-receipt-category-missing"],
                )

        # 9. the remaining single-dimension failures
        record(
            "expired-approval",
            "the piece approval expired",
            installer_piece_findings(
                state(
                    {
                        script: approval(
                            versions["new"], digests[("new", script)], expires_at=format_utc(now - timedelta(days=1))
                        )
                        for script in INSTALLER_PIECES.values()
                    },
                    go=go_for("new"),
                ),
                piece("new", "install.sh"),
                now=now,
                disk_digest=digests[("new", "install.sh")],
            ),
            True,
            ["piece-expired"],
        )
        record(
            "wrong-piece",
            "the presented piece is not the approved one",
            installer_piece_findings(
                new_state,
                {"name": "install.sh", "version": versions["new"], "sha256": digests[("old", "install.sh")]},
                now=now,
                disk_digest=digests[("new", "install.sh")],
            ),
            True,
            ["piece-wrong"],
        )
        record(
            "drift-after-approval",
            "the script on disk drifted after approval",
            installer_piece_findings(
                new_state, piece("new", "install.sh"), now=now, disk_digest=digests[("old", "install.sh")]
            ),
            True,
            ["piece-drift"],
        )
        record(
            "missing-go",
            "the version has no GO of its own",
            installer_piece_findings(
                state(approvals_for("new"), go={}),
                piece("new", "install.sh"),
                now=now,
                disk_digest=digests[("new", "install.sh")],
            ),
            True,
            ["go-missing"],
        )
        record(
            "expired-go",
            "the GO for the version expired",
            installer_piece_findings(
                state(
                    approvals_for("new"),
                    go=go_for("new", ("install.sh",), expires=format_utc(now - timedelta(hours=1))),
                ),
                piece("new", "install.sh"),
                now=now,
                disk_digest=digests[("new", "install.sh")],
            ),
            True,
            ["go-expired"],
        )
        record(
            "below-version-floor",
            "the piece is older than the frozen installer floor",
            installer_piece_findings(
                state(
                    {"install.sh": approval("v0.0.1", digests[("old", "install.sh")])},
                    go={("install.sh", "v0.0.1"): {"expires_at": expiry}},
                ),
                {"name": "install.sh", "version": "v0.0.1", "sha256": digests[("old", "install.sh")]},
                now=now,
                disk_digest=digests[("old", "install.sh")],
            ),
            True,
            ["installer-below-floor"],
        )
        record(
            "release-ordering",
            "the installer piece may not precede the published binaries",
            installer_piece_findings(
                state(
                    approvals_for("new"),
                    go=go_for("new"),
                    requires_published={"install.sh": ("binary-upload-stable",)},
                ),
                piece("new", "install.sh"),
                now=now,
                disk_digest=digests[("new", "install.sh")],
            ),
            True,
            ["release-ordering"],
        )
        record(
            "already-published-piece-is-not-redecided",
            "an already published piece is structurally validated but never re-approved",
            installer_piece_findings(
                state(
                    {
                        "install.sh": approval(
                            versions["new"], digests[("new", "install.sh")], expires_at=format_utc(now - timedelta(days=1))
                        ),
                        "install.ps1": approval(versions["new"], digests[("new", "install.ps1")]),
                    },
                    go={},
                    withdrawn={"install.sh": "withdrawn after publication"},
                ),
                piece("new", "install.sh"),
                now=now,
                disk_digest=digests[("new", "install.sh")],
                eligible=False,
            ),
            False,
        )

        # 10. the two Windows install paths
        win_dir = root / "windows"
        payload = b"MZ sqr74 synthetic windows object"
        _write(win_dir / "libra-windows-amd64", payload)
        _write(win_dir / "libra-windows-amd64.exe", payload)
        approved = sha256_bytes(payload)
        record(
            "windows-dual-name-ok",
            "both Windows install paths resolve to byte-identical objects",
            windows_object_findings(win_dir, "libra-windows-amd64", approved),
            False,
        )
        record(
            "windows-object-missing",
            "one of the two Windows objects is missing",
            windows_object_findings(root / "windows-missing", "libra-windows-amd64", approved),
            True,
            ["windows-object-missing"],
        )
        substituted = win_dir / "substituted"
        _write(substituted / "libra-windows-amd64", payload)
        _write(substituted / "libra-windows-amd64.exe", payload + b" tampered")
        record(
            "windows-object-substituted",
            "the .exe twin was replaced by a different object",
            windows_object_findings(substituted, "libra-windows-amd64", approved),
            True,
            ["windows-object-substituted"],
        )
        record(
            "windows-object-digest-error",
            "both objects agree but not with the approved digest",
            windows_object_findings(win_dir, "libra-windows-amd64", "0" * 64),
            True,
            ["windows-object-digest-mismatch"],
        )

    if not attempts:
        findings.append(finding("installer-case-mismatch", "no publication attempt was captured"))
    if len({(item["piece"], item["version"]) for item in attempts}) < 4:
        findings.append(
            finding("installer-case-mismatch", "the publication attempts do not cover both scripts at both versions")
        )

    findings.extend(
        real_installer_findings(
            cargo_toml=Path(args.cargo_toml),
            install_sh=Path(args.install_sh),
            install_ps1=Path(args.install_ps1),
        )
    )

    return {
        "schema": SCHEMA_REPORT,
        "mode": "installer-cases",
        "now": format_utc(now),
        "cases": cases,
        "publication_attempts": attempts,
        "findings": findings,
        "ok": not findings,
    }

# --------------------------------------------------------------------------- #
# --gate / --verify-objects
# --------------------------------------------------------------------------- #


def _inside_fixtures(path: Path) -> bool:
    try:
        resolved = path.resolve()
    except OSError:  # pragma: no cover - defensive
        return False
    try:
        resolved.relative_to(FIXTURES_DIR.resolve())
    except ValueError:
        return False
    return True


def load_manifest(args: argparse.Namespace, mode: str) -> Dict[str, Any]:
    if args.approval_manifest:
        path = Path(args.approval_manifest)
        if mode == "production" and _inside_fixtures(path):
            raise InputError(
                f"production admission refuses the checked-in replay fixture {path} as the approval manifest"
            )
        doc = load_json(path, SCHEMA_MANIFEST)
    elif mode == "replay":
        document = load_json(GO_CASES_FIXTURE, SCHEMA_GO_CASES)
        doc = document.get("replay_manifest")
        if not isinstance(doc, dict):
            raise InputError(f"{GO_CASES_FIXTURE} carries no replay_manifest")
    else:
        raise InputError("production admission requires --approval-manifest")
    if not isinstance(doc, dict):
        raise InputError("the approval manifest must be an object")
    return doc


def load_roster(args: argparse.Namespace, mode: str) -> Dict[str, Any]:
    if args.managed_gap:
        path = Path(args.managed_gap)
        if mode == "production" and _inside_fixtures(path):
            raise InputError(
                f"production admission refuses the checked-in replay fixture {path} as the managed-gap roster"
            )
        doc = load_json(path, SCHEMA_MANAGED_GAP)
    elif mode == "replay":
        doc = load_json(MANAGED_GAP_FIXTURE, SCHEMA_MANAGED_GAP)
    else:
        raise InputError("production admission requires --managed-gap")
    if not isinstance(doc, dict):
        raise InputError("the managed-gap roster must be an object")
    return doc


def load_controller_approval(args: argparse.Namespace, mode: str) -> Optional[Dict[str, Any]]:
    """The external, protected controller approval reference.

    It is never read from the candidate bundle and never defaulted in
    production.  In ``--mode replay`` the frozen replay approval carried by the
    checked-in GO-case document plays the same structural role the manifest and
    roster fixtures play there; replay verdicts are never production
    authorizations.
    """
    if not args.controller_approval:
        if mode == "production":
            raise InputError(
                "production admission requires --controller-approval: the external protected controller approval "
                "reference that binds the manifest and roster digests"
            )
        document = load_json(GO_CASES_FIXTURE, SCHEMA_GO_CASES)
        doc = document.get("replay_controller_approval")
        if not isinstance(doc, dict):
            raise InputError(f"{GO_CASES_FIXTURE} carries no replay_controller_approval")
        return doc
    path = Path(args.controller_approval)
    if _inside_fixtures(path):
        raise InputError(f"the controller approval reference {path} may never come from the checked-in fixtures")
    for label, other in (("bundle", args.bundle), ("manifest", args.approval_manifest), ("roster", args.managed_gap)):
        if not other:
            continue
        try:
            same = path.resolve() == Path(other).resolve()
        except OSError:  # pragma: no cover - defensive
            same = False
        if same:
            raise InputError(
                f"the controller approval reference must be an independent input, not the {label} {other}"
            )
    doc = load_json(path, SCHEMA_CONTROLLER_APPROVAL)
    if not isinstance(doc, dict):
        raise InputError("the controller approval reference must be an object")
    return doc


def require_trusted_clock(args: argparse.Namespace, mode: str) -> datetime:
    """The observation instant: a caller-selected clock is replay/test only."""
    env_now = os.environ.get("SQR74_NOW")
    if mode == "production" and (args.now or env_now):
        raise InputError(
            "--now / SQR74_NOW are restricted to replay and isolated test mode; production admission evaluates "
            "every expiry against the trusted system UTC clock"
        )
    return parse_utc(args.now) if args.now else datetime.now(timezone.utc)


def gate(args: argparse.Namespace) -> Dict[str, Any]:
    mode = args.mode
    # Fail fast on a caller-selected production clock before any input is read.
    now = require_trusted_clock(args, mode)
    bundle = load_json(Path(args.bundle))
    manifest = load_manifest(args, mode)
    roster = load_roster(args, mode)
    approval = load_controller_approval(args, mode)
    verdict = evaluate_bundle(
        bundle,
        now=now,
        manifest=manifest,
        roster=roster,
        mode=mode,
        controller_approval=approval,
        attestation=os.environ.get(CONTROLLER_ATTESTATION_ENV),
        expected_digest=os.environ.get(CONTROLLER_DIGEST_ENV),
    )
    verdict["now"] = format_utc(now)
    verdict["verdict_digest"] = digest_obj({key: value for key, value in verdict.items() if key != "verdict_digest"})
    return verdict


def verify_objects(args: argparse.Namespace) -> Dict[str, Any]:
    """Cold-fetch cross-check: the bytes on disk must equal the approved digests."""
    mode = args.mode
    bundle = load_json(Path(args.bundle))
    manifest = load_manifest(args, mode)
    roster = load_roster(args, mode)
    approval = load_controller_approval(args, mode)
    now = require_trusted_clock(args, mode)
    verdict = evaluate_bundle(
        bundle,
        now=now,
        manifest=manifest,
        roster=roster,
        mode=mode,
        controller_approval=approval,
        attestation=os.environ.get(CONTROLLER_ATTESTATION_ENV),
        expected_digest=os.environ.get(CONTROLLER_DIGEST_ENV),
    )
    findings: List[Dict[str, Any]] = list(verdict["findings"])
    object_results: List[Dict[str, Any]] = []
    # Per-channel bookkeeping: an exit may only be authorized by this operation
    # when the bytes of *its own* channel were actually verified here.
    checked: Dict[str, set] = {channel: set() for channel in CHANNELS}
    channel_findings: Dict[str, bool] = {channel: False for channel in CHANNELS}
    installer_checked: Dict[str, bool] = {filename: False for filename in INSTALLER_PIECES.values()}

    if args.expect_tag and isinstance(bundle, dict) and bundle.get("tag") != args.expect_tag:
        findings.append(
            finding("cold-fetch-tag-mismatch", f"bundle tag {bundle.get('tag')!r} != gated tag {args.expect_tag!r}")
        )

    directory = Path(args.object_dir)
    if not directory.is_dir():
        raise InputError(f"object directory {directory} is not a directory")

    records = bundle.get("platforms") if isinstance(bundle, dict) else None
    if not isinstance(records, list):
        findings.append(finding("cold-fetch-record-malformed", "the bundle carries no platform record list"))
        records = []
    for index, record in enumerate(records):
        where = f"platforms[{index}]"
        if not isinstance(record, dict):
            findings.append(finding("cold-fetch-record-malformed", f"{where} is not an object"))
            continue
        channel = record.get("channel")
        # A malformed record is never skipped, whatever channel was requested.
        if args.channel and isinstance(channel, str) and channel in CHANNELS and channel != args.channel:
            continue
        platform = record.get("platform")
        label = f"{platform}/{channel}"
        if not isinstance(platform, str) or platform not in PLATFORMS or not isinstance(channel, str) or channel not in CHANNELS:
            findings.append(finding("cold-fetch-record-malformed", f"{where}: unknown platform/channel {label}"))
            continue
        before = len(findings)
        obj = record.get("object")
        if not isinstance(obj, dict):
            findings.append(finding("cold-fetch-record-malformed", f"{where}: object is not an object"))
            channel_findings[channel] = True
            continue
        name = approved_object_name(platform)
        if obj.get("name") != name:
            findings.append(
                finding(
                    "object-name-invalid",
                    f"{label}: object name {obj.get('name')!r} != the only permitted name {name!r}",
                )
            )
        path, problem = safe_object_path(directory, name)
        if problem == "missing":
            findings.append(finding("cold-fetch-object-missing", f"{label}: {name} was not fetched"))
            object_results.append({"label": label, "object": name, "status": "missing"})
            channel_findings[channel] = True
            continue
        if problem is not None:
            findings.append(
                finding("cold-fetch-object-not-regular", f"{label}: {name} is not a regular file beneath {directory} ({problem})")
            )
            object_results.append({"label": label, "object": name, "status": problem})
            channel_findings[channel] = True
            continue
        actual = sha256_file(path)
        approved_digest = record.get("approved_sha256")
        if actual != approved_digest:
            findings.append(
                finding(
                    "cold-fetch-digest-mismatch",
                    f"{label}: {name} is {actual}, the approved digest is {approved_digest}",
                )
            )
        size = path.stat().st_size
        if size != obj.get("size"):
            findings.append(
                finding("cold-fetch-size-mismatch", f"{label}: {name} is {size} bytes, approved {obj.get('size')}")
            )
        result = {"label": label, "object": name, "status": "checked", "sha256": actual, "size": size}
        if platform == "windows-amd64":
            twin, twin_problem = safe_object_path(directory, name + ".exe")
            if twin_problem == "missing":
                findings.append(finding("cold-fetch-object-missing", f"{label}: {name}.exe was not fetched"))
                result["twin"] = "missing"
            elif twin_problem is not None:
                findings.append(
                    finding(
                        "cold-fetch-object-not-regular",
                        f"{label}: {name}.exe is not a regular file beneath {directory} ({twin_problem})",
                    )
                )
                result["twin"] = twin_problem
            elif sha256_file(twin) != actual:
                findings.append(
                    finding("windows-object-substituted", f"{label}: {name} and {name}.exe are not byte-identical")
                )
                result["twin"] = "substituted"
            else:
                result["twin"] = "identical"
        object_results.append(result)
        checked[channel].add(platform)
        if len(findings) > before:
            channel_findings[channel] = True

    installer = bundle.get("installer") if isinstance(bundle, dict) else None
    if isinstance(installer, dict):
        for key, filename in INSTALLER_PIECES.items():
            piece = installer.get(key)
            if not isinstance(piece, dict):
                findings.append(finding("cold-fetch-record-malformed", f"installer.{key} is not an object"))
                continue
            path, problem = safe_object_path(directory, filename)
            if problem == "missing":
                findings.append(finding("cold-fetch-object-missing", f"{filename} was not fetched"))
                object_results.append({"label": "installer", "object": filename, "status": "missing"})
                continue
            if problem is not None:
                findings.append(
                    finding(
                        "cold-fetch-object-not-regular",
                        f"{filename} is not a regular file beneath {directory} ({problem})",
                    )
                )
                object_results.append({"label": "installer", "object": filename, "status": problem})
                continue
            actual = sha256_file(path)
            if actual != piece.get("approved_sha256"):
                findings.append(
                    finding(
                        "cold-fetch-digest-mismatch",
                        f"{filename} is {actual}, the approved digest is {piece.get('approved_sha256')}",
                    )
                )
            else:
                installer_checked[filename] = True
            object_results.append({"label": "installer", "object": filename, "status": "checked", "sha256": actual})

    ok = not findings
    # Channel-scoped authorization: this operation only verifies the bytes it
    # actually fetched.  A stable-only cold fetch must never report, let alone
    # authorize, a beta upload or any exit whose own evidence was not verified.
    verified_channels = sorted(
        channel
        for channel in CHANNELS
        if not channel_findings[channel] and checked[channel] == set(PLATFORMS)
    )
    own_evidence = {
        name: (policy["channel"] in verified_channels) if policy["channel"] is not None else False
        for name, policy in PUBLIC_EXITS.items()
    }
    # The installer exit is authorized for exactly the piece the bundle verdict
    # names, and only when the bytes of *that* piece were fetched here.
    authorized_piece = verdict.get("authorized_installer_piece")
    own_evidence["installer-upload"] = bool(
        isinstance(authorized_piece, dict)
        and installer_checked.get(authorized_piece.get("piece"), False)
    )
    # ``homebrew-tap`` publishes no fetched object of its own, so a cold fetch
    # never authorizes it.
    own_evidence["homebrew-tap"] = False
    scoped_uploads: List[str] = []
    unverified_exits: List[str] = []
    for name in verdict["new_public_uploads"] if ok else []:
        policy = PUBLIC_EXITS.get(name, {})
        prerequisites = [PUBLIC_EXITS[item]["channel"] for item in policy.get("requires_published", ())]
        if own_evidence.get(name) and all(channel in verified_channels for channel in prerequisites):
            scoped_uploads.append(name)
        else:
            unverified_exits.append(name)
    production_authorized = bool(ok and mode == "production" and scoped_uploads)
    payload: Dict[str, Any] = {
        "schema": SCHEMA_REPORT,
        "mode": "verify-objects",
        "admission": mode,
        "production_authorized": production_authorized,
        "now": format_utc(now),
        "channel": args.channel,
        "expect_tag": args.expect_tag,
        "bundle_verdict_digest": verdict["verdict_digest"],
        "verified_channels": verified_channels,
        "unverified_exits": sorted(unverified_exits),
        "public_uploads": len(scoped_uploads),
        "new_public_uploads": scoped_uploads,
        "authorized_public_uploads": scoped_uploads if production_authorized else [],
        "authorized_installer_piece": authorized_piece if "installer-upload" in scoped_uploads else None,
        "object_results": object_results,
        "findings": findings,
        "ok": ok,
    }
    payload["verdict_digest"] = digest_obj({key: value for key, value in payload.items() if key != "verdict_digest"})
    return payload


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="check_storage_release.py",
        description="SQR-74 release guard (fail closed).",
    )
    parser.add_argument("--json", action="store_true", help="machine-readable output")
    parser.add_argument("--now", help="canonical UTC instant used for every freshness check")
    parser.add_argument(
        "--mode",
        choices=("production", "replay"),
        default="production",
        help="production admission (default) or explicitly synthetic fixture replay",
    )

    parser.add_argument("--gate", action="store_true", help="evaluate one approval bundle")
    parser.add_argument("--bundle", help="approval bundle JSON for --gate")
    parser.add_argument("--approval-manifest", help="controller-issued approval manifest (required in production)")
    parser.add_argument("--managed-gap", help="authenticated managed-gap roster (required in production)")
    parser.add_argument(
        "--controller-approval",
        help="external protected controller approval reference (required in production; never a fixture). "
        "Production also requires the protected environment to publish SQR74_CONTROLLER_APPROVAL_REF and "
        "SQR74_CONTROLLER_APPROVAL_DIGEST",
    )

    parser.add_argument("--release-profiles", action="store_true", help="audit the frozen release recipe")
    parser.add_argument("--negative-control", action="store_true", help="drive every deviating sample")
    parser.add_argument(
        "--require-wiring",
        action="store_true",
        help="fail when release.yml does not invoke this guard before its public uploads",
    )
    parser.add_argument(
        "--profile-evidence",
        action="append",
        help="frozen dependency-closure / build-identity / stage-approval document (repeatable, one per scope)",
    )
    parser.add_argument(
        "--profile-scope",
        help="the required evidence scope as PHASE/CHANNEL/PLATFORM, selected independently of the evidence",
    )
    parser.add_argument(
        "--approved-closure",
        help="controller-issued approved dependency closure per scope (required with --require-profile-evidence)",
    )
    parser.add_argument(
        "--require-profile-evidence",
        action="store_true",
        help="fail when the complete applicable profile evidence is absent",
    )
    parser.add_argument("--workflows-dir", default=str(REPO_ROOT / ".github" / "workflows"))
    parser.add_argument("--release-workflow", default="release.yml")
    parser.add_argument("--cargo-toml", default=str(REPO_ROOT / "Cargo.toml"))
    parser.add_argument("--cargo-lock", default=str(REPO_ROOT / "Cargo.lock"))

    parser.add_argument("--verify-handover", action="store_true", help="verify the upgrade vector handover")
    parser.add_argument("--check-handover-receipts", help="re-verify an emitted receipt set")
    parser.add_argument("--backend-checkout", help="pinned backend checkout (default $LIBRA_BACKEND_CHECKOUT)")
    parser.add_argument("--backend-cf-sha", help="approved backend cf sha (default $LIBRA_BACKEND_CF_SHA)")
    parser.add_argument("--receipt-out", help="write the emitted receipt set here")
    parser.add_argument("--attempt", type=int, default=1, help="release attempt the receipts must bind")
    parser.add_argument("--window-start", help="earliest observation instant a revalidated receipt may carry")
    parser.add_argument(
        "--synthetic-handover",
        action="store_true",
        help="isolated test mode; only meaningful with --mode replay, which always emits synthetic receipts",
    )
    parser.add_argument(
        "--allow-synthetic",
        action="store_true",
        help="revalidation only: accept receipts marked synthetic",
    )

    parser.add_argument("--installer-cases", action="store_true", help="drive the shared-installer failure matrix")
    parser.add_argument("--install-sh", default=str(REPO_ROOT / "install.sh"))
    parser.add_argument("--install-ps1", default=str(REPO_ROOT / "install.ps1"))

    parser.add_argument("--verify-objects", action="store_true", help="cold-fetch cross-check against the bundle")
    parser.add_argument("--object-dir", help="directory holding the cold-fetched objects")
    parser.add_argument("--channel", choices=CHANNELS, help="restrict the object cross-check to one channel")
    parser.add_argument("--expect-tag", help="tag the cold-fetched objects must belong to")

    parser.add_argument("command", nargs=argparse.REMAINDER, help="wrapped command after '--'")
    return parser


def emit(args: argparse.Namespace, payload: Dict[str, Any]) -> None:
    if args.json:
        print(canonical(payload))
        return
    is_verdict = payload.get("schema") == SCHEMA_VERDICT
    mode = payload.get("mode", "gate" if is_verdict else "report")
    ok = payload.get("ok", payload.get("approved"))
    print(f"{mode}: {'OK' if ok else 'REJECTED'}")
    admission = payload.get("admission")
    if admission == "replay":
        print("  admission=synthetic-replay (NOT a production authorization)")
    elif admission == "production":
        print("  admission=production")
    for item in payload.get("findings", []):
        scope = f" [{item['exit']}]" if item.get("exit") else ""
        print(f"  - {item['code']}{scope}: {item['detail']}")
    if is_verdict or payload.get("mode") == "verify-objects":
        print(f"  public_uploads={payload['public_uploads']}")
        print(f"  authorized_public_uploads={payload.get('authorized_public_uploads')}")
        print(f"  verdict_digest={payload['verdict_digest']}")
    if payload.get("negative_control"):
        control = payload["negative_control"]
        print(
            f"  negative_control: {control['matched']}/{control['samples']} samples matched their expectation "
            f"({control['blocked']} blocked, {control['baseline_ok']} successful baselines)"
        )
    if payload.get("cases"):
        for case in payload["cases"]:
            print(f"  - {case['id']}: blocked={case['blocked']} expected={case['expected_blocked']}")
    if payload.get("schema") == SCHEMA_HANDOVER_RECEIPTS:
        print(f"  cf_sha={payload.get('cf_sha')} synthetic={payload.get('synthetic')}")
        for receipt in payload.get("receipts", []):
            print(f"  - {receipt['kind']}: {receipt['client_fixture_sha256']}")


def run(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.command and args.command[0] == "--":
        args.command = args.command[1:]

    modes = [
        bool(args.gate),
        bool(args.release_profiles),
        bool(args.verify_handover),
        bool(args.check_handover_receipts),
        bool(args.installer_cases),
        bool(args.verify_objects),
    ]
    if sum(1 for mode in modes if mode) != 1:
        print(
            "usage error: exactly one of --gate, --release-profiles, --verify-handover, "
            "--check-handover-receipts, --installer-cases or --verify-objects is required",
            file=sys.stderr,
        )
        return EXIT_USAGE

    try:
        if args.gate:
            if not args.bundle:
                print("usage error: --gate requires --bundle", file=sys.stderr)
                return EXIT_USAGE
            payload = gate(args)
            emit(args, payload)
            return EXIT_OK if payload["approved"] else EXIT_REJECTED
        if args.release_profiles:
            payload = release_profiles(args)
            emit(args, payload)
            return EXIT_OK if payload["ok"] else EXIT_REJECTED
        if args.verify_handover:
            payload = verify_handover(args)
            emit(args, payload)
            return EXIT_OK if payload["ok"] else EXIT_REJECTED
        if args.check_handover_receipts:
            payload = check_handover_receipts(args)
            emit(args, payload)
            return EXIT_OK if payload["ok"] else EXIT_REJECTED
        if args.verify_objects:
            if not args.bundle or not args.object_dir:
                print("usage error: --verify-objects requires --bundle and --object-dir", file=sys.stderr)
                return EXIT_USAGE
            payload = verify_objects(args)
            emit(args, payload)
            return EXIT_OK if payload["ok"] else EXIT_REJECTED
        payload = installer_cases(args)
        emit(args, payload)
        return EXIT_OK if payload["ok"] else EXIT_REJECTED
    except InputError as exc:
        print(f"INPUT ERROR: {exc}", file=sys.stderr)
        return EXIT_INPUT
    except Rejected as exc:
        print(f"REJECTED: {exc}", file=sys.stderr)
        return EXIT_REJECTED
    except ValueError as exc:
        print(f"usage error: {exc}", file=sys.stderr)
        return EXIT_USAGE
    except (TypeError, KeyError, IndexError, AttributeError) as exc:
        # Malformed input must never surface as a traceback with an undocumented
        # exit status; it is an input error like any other.
        print(f"INPUT ERROR: malformed input: {type(exc).__name__}: {exc}", file=sys.stderr)
        return EXIT_INPUT


if __name__ == "__main__":
    sys.exit(run())
