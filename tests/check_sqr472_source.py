#!/usr/bin/env python3
"""Distinguish public source candidates from installable approved source (SQR-472).

Two classes of thing exist and they must never be confused:

* **Public source candidate** -- an untagged branch or PR commit, a local
  ``cargo build``, or an unverified source archive.  It may be built, read and
  reviewed, but it CANNOT represent itself as an approved, installable release.
* **Installable approved source release** -- a pinned, signed ``v*`` tag whose
  version matches every version face (``Cargo.toml``, ``install.sh``,
  ``install.ps1``), whose independent release metadata records a verified
  signature / attestation / checksum set and a *source* approval (a binary-only
  approval never qualifies source), whose approval is currently valid (not
  revoked, not paused, not expired, bounded by a future ``expires_at``), whose
  approved object roster is supplied and matches, whose commit is bound via
  ``--target-sha``, whose ``Cargo.lock`` digest matches the approved
  ``cargo_lock_sha256`` of the verified source tree, and that was built by
  release workflows which never enable the ``test-upgrade`` feature.

This checker (``tests/check_sqr472_source.py``) is read-only: it never executes
the candidate and never treats its own output as proof of approval -- it only
reads the independently produced release metadata (``--release-metadata``), the
independent approved object roster (``--approved-objects``), the version faces
and the ``Cargo.lock`` digest.  Every mandatory input fails closed: a missing or
null value is a rejection, never a pass.

Release metadata contract (``libra-release-metadata/1``)
--------------------------------------------------------
    {
      "schema": "libra-release-metadata/1",
      "tag": "v1.2.3",                       # pinned signed tag
      "target_sha": "<40-hex commit id>",
      "source": "github-release",            # github-release | pull-request | branch |
                                             # local-build | source-archive
      "approvals": ["source"],               # may also contain "binary"
      "signed": true,
      "signature_verified": true,
      "attestation_verified": true,
      "checksums": {"algorithm": "sha256", "verified": true},  # BOTH fields required; algorithm has no default
      "revoked": false,                      # must be exactly false
      "paused": false,                       # must be exactly false (missing => rejected)
      "expires_at": "2027-01-01T00:00:00Z",  # REQUIRED, ISO-8601 with offset, strictly in the future
      "roster_generation": 1,               # REQUIRED integer >= 1
      "cargo_lock_sha256": "<64-hex>",      # REQUIRED sha256 of the approved Cargo.lock
      "objects": [{"key": "...", "sha256": "<64-hex>"}]   # non-empty; every entry needs a string key + 64-hex sha256
    }

Every field above is type-checked fail closed: a malformed ``approvals``
(dict, string, number, bool, or a list holding non-strings), a missing
``checksums.algorithm`` / non-object ``checksums``, or a malformed ``objects``
entry is a *rejection* (exit 3 with structured JSON under ``--json``), never a
Python traceback and never an implicit pass.

Release workflow audit (``release.yml``)
---------------------------------------
Both platform steps must build locked release binaries with the exact stable
and beta feature sets, isolated target directories and matching candidate
uploads. Other builds, ``cargo rustc``, default or unresolved feature selection,
and tests in either candidate or upload jobs are rejected.

CLI
---
    check_sqr472_source.py --mode candidate|approved
        [--check-manifest] [--cargo-toml F] [--install-sh F] [--install-ps1 F]
        [--workflows-dir D] [--release-metadata F] [--approved-objects F]
        [--target-sha SHA] [--tag TAG] [--min-roster-generation N] [--json]
    check_sqr472_source.py --guide --readme README.md --lang en|zh

``--mode approved`` additionally requires ``--check-manifest`` (hence
``--cargo-toml``, whose sibling ``Cargo.lock`` is digested), ``--target-sha``
and a non-empty ``--approved-objects`` roster equal to ``metadata["objects"]``.

Exit codes: 0 = classification accepted (candidate is a clean candidate, or
approved source is approved), 2 = usage error, 3 = rejected / not approved /
candidate misrepresenting itself (fail closed), 4 = input file unreadable.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from release_recipe_contract import audit_release_workflow, feature_flags, join_continuations

METADATA_SCHEMA = "libra-release-metadata/1"
EXIT_OK, EXIT_USAGE, EXIT_REJECTED, EXIT_INPUT = 0, 2, 3, 4

SEMVER_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$")
TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
CARGO_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.M)
INSTALL_SH_VERSION_RE = re.compile(r'^DEFAULT_VERSION="([^"]+)"', re.M)
INSTALL_PS1_VERSION_RE = re.compile(r'^\$DefaultVersion\s*=\s*"([^"]+)"', re.M)
FORBIDDEN_RELEASE_FEATURES = ("test-upgrade",)
SOURCE_EXAMPLE_RE = re.compile(
    r"(cargo build\b[^\n]*--release|cargo install\b[^\n]*--path|git clone https://github\.com/libra-tools/libra\.git)"
)


class InputError(Exception):
    """A required input is missing or unreadable (exit 4)."""


class Rejected(Exception):
    """Fail-closed rejection (exit 3)."""


# --------------------------------------------------------------------------- #
# Version faces
# --------------------------------------------------------------------------- #


def read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError as exc:
        raise InputError(f"missing file: {path}") from exc
    except OSError as exc:
        raise InputError(f"unreadable file: {path}: {exc}") from exc


def table_sections(text: str) -> Dict[str, str]:
    """Map each top-level TOML table header to its body (``[workspace]`` -> ``workspace``)."""
    sections: Dict[str, str] = {}
    current = ""
    for line in text.splitlines():
        if re.match(r"^\[[^\]]+\]\s*$", line):
            current = line.strip()[1:-1].strip()
            sections.setdefault(current, "")
            continue
        if current:
            sections[current] += line + "\n"
    return sections


def cargo_package_version(text: str) -> str:
    sections = table_sections(text)
    workspace_version = CARGO_VERSION_RE.search(sections.get("workspace.package", ""))
    package_version = CARGO_VERSION_RE.search(sections.get("package", ""))
    if package_version:
        return package_version.group(1)
    if workspace_version and re.search(r"^version\.workspace\s*=\s*true", sections.get("package", ""), re.M):
        return workspace_version.group(1)
    raise InputError("Cargo.toml has no `version = \"...\"` in [package] or [workspace.package]")


def install_sh_version(text: str) -> str:
    match = INSTALL_SH_VERSION_RE.search(text)
    if not match:
        raise InputError("install.sh has no DEFAULT_VERSION=\"vX.Y.Z\"")
    return match.group(1)


def install_ps1_version(text: str) -> str:
    match = INSTALL_PS1_VERSION_RE.search(text)
    if not match:
        raise InputError("install.ps1 has no $DefaultVersion = \"vX.Y.Z\"")
    return match.group(1)


def strip_v(version: str) -> str:
    return version[1:] if version.startswith("v") else version


def collect_version_faces(args: argparse.Namespace) -> Dict[str, str]:
    faces: Dict[str, str] = {}
    if args.cargo_toml:
        faces["cargo_toml"] = cargo_package_version(read_text(Path(args.cargo_toml)))
    if args.install_sh:
        faces["install_sh"] = strip_v(install_sh_version(read_text(Path(args.install_sh))))
    if args.install_ps1:
        faces["install_ps1"] = strip_v(install_ps1_version(read_text(Path(args.install_ps1))))
    return faces


def check_manifest(faces: Dict[str, str]) -> None:
    missing = [name for name in ("cargo_toml", "install_sh", "install_ps1") if name not in faces]
    if missing:
        raise Rejected(f"version faces incomplete: missing {missing}; all three faces are required")
    values = set(faces.values())
    if len(values) != 1:
        raise Rejected(f"version faces disagree: {faces}")
    version = next(iter(values))
    if not SEMVER_RE.match(version):
        raise Rejected(f"version face {version!r} is not semver")


# --------------------------------------------------------------------------- #
# Release metadata
# --------------------------------------------------------------------------- #


def load_json(path: Path, what: str) -> Any:
    try:
        return json.loads(read_text(path))
    except ValueError as exc:
        raise InputError(f"{what} is not valid JSON: {path}: {exc}") from exc


def load_metadata(path: Path) -> Dict[str, Any]:
    data = load_json(path, "release metadata")
    if not isinstance(data, dict) or data.get("schema") != METADATA_SCHEMA:
        raise InputError(f"release metadata schema must be {METADATA_SCHEMA!r}: {path}")
    return data


def parse_iso(value: str) -> datetime:
    """Parse an ISO-8601 timestamp; a missing UTC offset is rejected (ambiguous bound)."""
    parsed = datetime.fromisoformat(value.strip().replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        raise ValueError("timestamp has no UTC offset")
    return parsed


def file_sha256(path: Path) -> Optional[str]:
    """Hex SHA-256 of a file, or ``None`` when it is missing/unreadable."""
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest()
    except OSError:
        return None


def approvals_list(value: Any) -> Optional[List[str]]:
    """Return ``approvals`` when it is a list of strings, else ``None`` (malformed).

    A dict such as ``{"source": false}``, a bare string, a number or a bool is
    NEVER an approval list; the caller must reject it instead of iterating it.
    """
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        return None
    return value


def object_entry_valid(obj: Any) -> bool:
    """An approved object entry is ``{"key": <non-empty str>, "sha256": <64-hex>}``."""
    if not isinstance(obj, dict):
        return False
    key = obj.get("key")
    sha = obj.get("sha256")
    return isinstance(key, str) and bool(key) and isinstance(sha, str) and bool(HEX64_RE.match(sha))


def candidate_claims_approval(value: Any) -> bool:
    """Does a candidate's ``approvals`` value claim an approval or look malformed?

    * ``None`` / ``[]`` / ``{}`` -- no claim.
    * a list of strings -- a claim iff it contains ``"source"``.
    * a dict -- a claim iff ANY value is truthy (``{"source": true}``), while
      ``{"source": false}`` makes no claim.
    * anything else (``"source"``, ``1``, ``True``) -- malformed, treated as a
      suspicious claim so the candidate is never silently accepted.
    """
    if value is None or value == [] or value == {}:
        return False
    if isinstance(value, dict):
        return any(bool(item) for item in value.values())
    if isinstance(value, list):
        return "source" in value or not all(isinstance(item, str) for item in value)
    return True


def evaluate_candidate(metadata: Optional[Dict[str, Any]]) -> Dict[str, Any]:
    """A candidate passes only if it carries NO approval markers.

    Malformed fields never crash the classification: a malformed ``approvals``
    value (dict, string, number, bool) is inspected without iteration and
    fails closed when it could plausibly claim an approval.
    """
    reasons: List[str] = []
    if metadata is not None:
        approvals = approvals_list(metadata.get("approvals"))
        claims_source = approvals is not None and "source" in approvals
        if claims_source or candidate_claims_approval(metadata.get("approvals")) or metadata.get("installable") is True:
            reasons.append("metadata claims a source approval / installable=true")
        if metadata.get("source") == "github-release" and metadata.get("signature_verified") is True:
            reasons.append("metadata claims a verified signed GitHub release")
        if metadata.get("signed") is True and metadata.get("attestation_verified") is True:
            reasons.append("metadata claims a signed, attested release")
    if reasons:
        return {
            "classification": "candidate",
            "accepted": False,
            "installable": False,
            "reasons": ["candidate is misrepresenting itself as an approved release"] + reasons,
        }
    return {
        "classification": "candidate",
        "accepted": True,
        "installable": False,
        "reasons": ["public source candidate: buildable/readable, NOT an approved installable release"],
    }


def evaluate_approved(
    metadata: Optional[Dict[str, Any]],
    faces: Dict[str, str],
    workflows: Optional[Dict[str, str]],
    cargo_default_features: Optional[List[str]],
    expected_sha: Optional[str],
    expected_tag: Optional[str],
    approved_objects: Optional[List[Dict[str, Any]]],
    cargo_lock_path: Optional[Path] = None,
    min_roster_generation: Optional[int] = None,
) -> Dict[str, Any]:
    reasons: List[str] = []
    # The candidate commit must be explicitly bound to the approved record (P1-01).
    if expected_sha is None:
        reasons.append("--target-sha is required: the candidate commit must be bound to the approved record")
    elif not SHA_RE.match(expected_sha.lower()):
        reasons.append(f"--target-sha {expected_sha!r} is not a 40-hex commit id")
    if not faces or set(faces) != {"cargo_toml", "install_sh", "install_ps1"}:
        reasons.append("all three version faces (Cargo.toml, install.sh, install.ps1) are required")
        version = None
    else:
        try:
            check_manifest(faces)
            version = next(iter(set(faces.values())))
        except Rejected as exc:
            reasons.append(str(exc))
            version = next(iter(set(faces.values()))) if faces else None
    if metadata is None:
        reasons.append("independent release metadata is required for an approved release")
        tag = None
    else:
        tag = metadata.get("tag")
        if not isinstance(tag, str) or not TAG_RE.match(tag):
            reasons.append(f"tag {tag!r} is not a pinned v* semantic-version tag")
        if version is not None and isinstance(tag, str) and strip_v(tag) != version:
            reasons.append(f"tag {tag!r} does not match version faces {version!r}")
        if expected_tag is not None and tag != expected_tag:
            reasons.append(f"tag {tag!r} != expected tag {expected_tag!r}")
        sha = metadata.get("target_sha")
        if not isinstance(sha, str) or not SHA_RE.match(sha):
            reasons.append("target_sha is not a 40-hex commit id")
        elif expected_sha is not None and sha != expected_sha.lower():
            reasons.append(f"target_sha {sha} != candidate commit {expected_sha}")
        if metadata.get("source") != "github-release":
            reasons.append(f"source {metadata.get('source')!r} is not a verified GitHub release")
        approvals = approvals_list(metadata.get("approvals"))
        if approvals is None:
            # A dict (e.g. {"source": false}), a bare string, a number or a bool is
            # never an approval list: reject it instead of indexing/iterating it.
            reasons.append(
                f"approvals {metadata.get('approvals')!r} is malformed: expected a list of strings containing 'source'"
            )
        elif "source" not in approvals:
            reasons.append(
                "no source approval: binary-only approvals never qualify source install"
                if "binary" in approvals
                else "approvals do not include 'source'"
            )
        for flag in ("signed", "signature_verified", "attestation_verified"):
            if metadata.get(flag) is not True:
                reasons.append(f"{flag} is not true")
        checksums = metadata.get("checksums")
        if not isinstance(checksums, dict):
            reasons.append(f"checksums {checksums!r} is malformed: expected an object {{algorithm, verified}}")
        else:
            # No implicit default: an omitted algorithm is as unverified as a wrong one.
            if checksums.get("verified") is not True:
                reasons.append("checksums are not verified (checksums.verified must be exactly true)")
            if checksums.get("algorithm") != "sha256":
                reasons.append(f"checksums algorithm {checksums.get('algorithm')!r} is not 'sha256'")
        # Bounded validity, roster generation and pause state are mandatory (P1-02):
        # a missing value is a rejection, never an implicit pass.
        if metadata.get("revoked") is not False:
            reasons.append("approval has been revoked")
        if metadata.get("paused") is not False:
            reasons.append("approval is paused or its pause state is missing (paused must be explicitly false)")
        expires = metadata.get("expires_at")
        if not isinstance(expires, str) or not expires.strip():
            reasons.append("expires_at is missing or null: a bounded approval validity window is required")
        else:
            try:
                if parse_iso(expires) <= datetime.now(timezone.utc):
                    reasons.append(f"approval expired at {expires}")
            except ValueError as exc:
                reasons.append(f"expires_at {expires!r} is not an ISO-8601 timestamp with UTC offset ({exc})")
        generation = metadata.get("roster_generation")
        if isinstance(generation, bool) or not isinstance(generation, int):
            reasons.append(f"roster_generation {generation!r} is missing or not an integer")
        elif generation < 1:
            reasons.append(f"roster_generation {generation} must be >= 1")
        elif min_roster_generation is not None and generation < min_roster_generation:
            reasons.append(f"roster_generation {generation} is below the required minimum {min_roster_generation}")
        # Approved object roster must be supplied independently and match exactly (P1-01).
        # Malformed entries are reported and never indexed/sorted (no AttributeError/TypeError).
        objects = metadata.get("objects")
        if not isinstance(objects, list) or not objects:
            reasons.append(f"release metadata records no approved objects (objects {objects!r})")
            objects = []
        all_objects_valid = True
        for obj in objects:
            if not object_entry_valid(obj):
                reasons.append(f"malformed object entry {obj!r} (need non-empty string key + 64-hex sha256)")
                all_objects_valid = False
        if approved_objects is None:
            reasons.append("--approved-objects roster is required in approved mode")
        elif not approved_objects:
            reasons.append("--approved-objects roster is empty")
        elif not all(object_entry_valid(entry) for entry in approved_objects):
            reasons.append("--approved-objects roster has malformed entries (need non-empty string key + 64-hex sha256)")
        elif all_objects_valid:
            want = sorted((entry["key"], entry["sha256"]) for entry in approved_objects)
            have = sorted((obj["key"], obj["sha256"]) for obj in objects)
            if want != have:
                reasons.append("release objects differ from the approved object roster")
        # Cargo.lock digest (P1-01): the approved lockfile must equal the verified tree's lockfile.
        lock_digest = metadata.get("cargo_lock_sha256")
        if not isinstance(lock_digest, str) or not HEX64_RE.match(lock_digest):
            reasons.append("cargo_lock_sha256 is missing or not a 64-hex sha256 digest")
            lock_digest = None
        if cargo_lock_path is None:
            reasons.append("Cargo.lock cannot be verified: --cargo-toml (sibling of Cargo.lock) is required in approved mode")
        else:
            actual_lock = file_sha256(cargo_lock_path)
            if actual_lock is None:
                reasons.append(f"Cargo.lock is missing or unreadable: {cargo_lock_path}")
            elif lock_digest is not None and actual_lock != lock_digest:
                reasons.append(f"Cargo.lock sha256 {actual_lock} != approved cargo_lock_sha256 {lock_digest}")
    if cargo_default_features is not None:
        for feature in FORBIDDEN_RELEASE_FEATURES:
            if feature in cargo_default_features:
                reasons.append(f"Cargo.toml default features enable forbidden feature {feature!r}")
    if workflows is None:
        reasons.append("release workflows are required to prove the build recipe")
    else:
        release = workflows.get("release_yml")
        if release is None:
            reasons.append("release.yml is missing")
        else:
            reasons.extend(f"release workflow: {reason}" for reason in audit_release_workflow(release))
    return {
        "classification": "approved",
        "accepted": not reasons,
        "installable": not reasons,
        "version": version,
        "tag": tag if metadata else None,
        "reasons": reasons,
    }


def load_workflows(directory: Path) -> Dict[str, str]:
    workflows: Dict[str, str] = {}
    for name in ("release.yml", "base.yml"):
        path = directory / name
        if path.exists():
            workflows[name.replace(".", "_")] = read_text(path)
    if not workflows:
        raise InputError(f"no workflows found in {directory}")
    return workflows


def cargo_default_features(text: str) -> List[str]:
    match = re.search(r"^default\s*=\s*\[([^\]]*)\]", table_sections(text).get("features", ""), re.M)
    if not match:
        return []
    return [f.strip().strip("\"'") for f in match.group(1).split(",") if f.strip()]


def guide_has_verification_before_source_example(text: str, lang: str) -> Dict[str, Any]:
    """The install guide must tell readers how to verify/pause/revoke/get help BEFORE the
    first source-install example (clone, release build, or ``cargo install --path``)."""
    example = SOURCE_EXAMPLE_RE.search(text)
    if not example:
        return {"accepted": True, "reasons": ["no source-install example in guide"]}
    head = text[: example.start()]
    marker = "<!-- verify-source-approval -->"
    if lang == "zh":
        required = ["核验", "撤销", "暂停"]
    else:
        required = ["verify", "revoke", "pause"]
    reasons = []
    if marker not in head:
        reasons.append("guide lacks the verification notice marker before the first source example")
    lowered = head.lower()
    missing = [word for word in required if word not in lowered and word not in head]
    if missing:
        reasons.append(f"guide lacks required guidance terms {missing} before the first source example")
    return {"accepted": not reasons, "reasons": reasons, "first_example_line": text.count("\n", 0, example.start()) + 1}


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def evaluate(args: argparse.Namespace) -> Dict[str, Any]:
    if args.guide:
        text = read_text(Path(args.readme))
        return {"kind": "guide", "lang": args.lang, **guide_has_verification_before_source_example(text, args.lang)}
    faces = collect_version_faces(args) if args.check_manifest else {}
    if args.mode == "approved" and not args.check_manifest:
        raise Rejected("--check-manifest is mandatory in approved mode")
    metadata = load_metadata(Path(args.release_metadata)) if args.release_metadata else None
    workflows = load_workflows(Path(args.workflows_dir)) if args.workflows_dir else None
    defaults = cargo_default_features(read_text(Path(args.cargo_toml))) if args.cargo_toml else None
    approved_objects = None
    if args.approved_objects:
        approved_objects = load_json(Path(args.approved_objects), "approved objects roster")
        if not isinstance(approved_objects, list):
            raise InputError("approved objects roster must be a JSON list of {key, sha256}")
        for entry in approved_objects:
            if not object_entry_valid(entry):
                raise InputError(f"approved objects roster entry is malformed (need non-empty string key + 64-hex sha256): {entry!r}")
    # The lockfile is the sibling of the supplied Cargo.toml (the verified tree's own Cargo.lock).
    cargo_lock_path = Path(args.cargo_toml).resolve().parent / "Cargo.lock" if args.cargo_toml else None
    if args.mode == "candidate":
        result = evaluate_candidate(metadata)
        result["version_faces"] = faces
        if args.check_manifest:
            try:
                check_manifest(faces)
            except Rejected as exc:
                result["manifest"] = str(exc)
        else:
            result["manifest"] = "not checked (--check-manifest absent)"
    else:
        result = evaluate_approved(
            metadata,
            faces,
            workflows,
            defaults,
            args.target_sha,
            args.tag,
            approved_objects,
            cargo_lock_path=cargo_lock_path,
            min_roster_generation=args.min_roster_generation,
        )
    result["mode"] = args.mode
    return result


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="check_sqr472_source.py",
        description="Qualify a Libra source tree as public candidate or approved installable source (SQR-472).",
    )
    parser.add_argument("--mode", choices=("candidate", "approved"), default="candidate")
    parser.add_argument("--check-manifest", action="store_true", help="require all three version faces to agree")
    parser.add_argument("--cargo-toml", help="Cargo.toml of the verified tree; its sibling Cargo.lock is digested in approved mode")
    parser.add_argument("--install-sh")
    parser.add_argument("--install-ps1")
    parser.add_argument("--workflows-dir", help="directory holding release.yml / base.yml")
    parser.add_argument("--release-metadata", help="independent release metadata JSON (libra-release-metadata/1)")
    parser.add_argument("--approved-objects", help="independent JSON roster [{key, sha256}] that metadata objects must equal (required, non-empty, in approved mode)")
    parser.add_argument("--target-sha", help="commit the candidate claims to be (required in approved mode)")
    parser.add_argument("--tag", help="tag the candidate claims to be")
    parser.add_argument(
        "--min-roster-generation",
        type=int,
        help="approved mode: require metadata roster_generation >= N (N >= 1; the absolute floor is always 1)",
    )
    parser.add_argument("--guide", action="store_true", help="check an install guide instead of a source tree")
    parser.add_argument("--readme", help="guide file for --guide")
    parser.add_argument("--lang", choices=("en", "zh"), default="en")
    parser.add_argument("--json", action="store_true")
    return parser


def run(argv: Optional[List[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.guide and not args.readme:
            raise ValueError("--guide requires --readme")
        if args.min_roster_generation is not None and args.min_roster_generation < 1:
            raise ValueError("--min-roster-generation must be >= 1")
        result = evaluate(args)
    except Rejected as exc:
        result = {"accepted": False, "reasons": [str(exc)]}
    except InputError as exc:
        print(f"INPUT ERROR: {exc}", file=sys.stderr)
        return EXIT_INPUT
    except ValueError as exc:
        print(f"usage error: {exc}", file=sys.stderr)
        return EXIT_USAGE
    if args.json:
        print(json.dumps(result, sort_keys=True))
    else:
        status = "ACCEPTED" if result.get("accepted") else "REJECTED"
        head = f"{status}: mode={result.get('mode', 'guide')} classification={result.get('classification', 'guide')}"
        print(head)
        for reason in result.get("reasons", []):
            print(f"  - {reason}")
        if "installable" in result:
            print(f"  installable={'yes' if result['installable'] else 'no'}")
        if result.get("manifest"):
            print(f"  manifest: {result['manifest']}")
    return EXIT_OK if result.get("accepted") else EXIT_REJECTED


if __name__ == "__main__":
    sys.exit(run())
