#!/usr/bin/env python3
"""SQR-74 second gate: automatically replay the real public guard, case by case.

Plan Verification spelling:

    python3 tests/test_check_storage_release.py
    python3 tests/test_check_storage_release.py --installer-cases

``--installer-cases`` runs only the shared-installer group; the default run is
the complete set.  ``--qualify`` runs the qualification mode, which requires an
*independently supplied* ``SQR74_EXPECTED_RESULT_SET_DIGEST`` and refuses to
report success when it is absent or does not match.  The module is also a normal
pytest module (``pytest -q tests/test_check_storage_release.py`` collects every
``test_sqr74_*`` function).

Every case is replayed by invoking the *real* public guard
(``tests/check_storage_release.py``) as a subprocess in ``--mode replay``, so
this file never re-implements a verdict: it only builds inputs, drives the guard
and compares the guard's verdict with the frozen expectation in
``tests/fixtures/sqr74_go_cases.json`` and
``tests/fixtures/sqr74_managed_gap.json``.  Replay verdicts are explicitly not
production authorizations, and this module asserts that.

The fifth gate check (``sqr74_result_set_digest_is_stable``) recomputes one
digest over the *complete* sealed record — canonical digests of every evaluated
input, the frozen case manifest, the managed roster, the policy revision, the
applied mutations and the observed results — twice, requires it to be identical,
and requires it to equal the independently pinned
``expected_result_set_digest`` (and ``SQR74_EXPECTED_RESULT_SET_DIGEST`` when
that is supplied).

This module refuses to run under optimized Python: with ``-O`` / ``-OO`` every
``assert`` disappears, so a stripped run could report a successful
qualification without enforcing anything.

Nothing here contacts the network and nothing here fabricates an external
receipt: the upgrade-vector handover is exercised against a synthetic, pinned
backend checkout built under ``TMPDIR`` from this repository's own fixtures, in
the guard's explicitly isolated ``--mode replay`` emission path, which always
marks its receipts ``synthetic``.

Every production-shaped evaluation in this module publishes **both**
``SQR74_CONTROLLER_APPROVAL_REF`` and ``SQR74_CONTROLLER_APPROVAL_DIGEST``,
because the reference alone never authenticates the controller approval's
contents.  Real cryptographic signature verification stays deferred to
``DEP-SQR-*``; the external canonical digest binding completes the local
trust-anchor contract.
"""

from __future__ import annotations

import copy
import json
import os
import re
import subprocess
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
sys.dont_write_bytecode = True

if not __debug__:
    sys.stderr.write(
        "REFUSED: tests/test_check_storage_release.py must not run under optimized Python (-O/-OO); "
        "assertions are stripped and any reported qualification result would be meaningless.\n"
    )
    raise SystemExit(97)

if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import check_storage_release as guard  # noqa: E402

GUARD = HERE / "check_storage_release.py"
GO_CASES = HERE / "fixtures" / "sqr74_go_cases.json"
MANAGED_GAP = HERE / "fixtures" / "sqr74_managed_gap.json"
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release.yml"
UPGRADE_CONTRACT_TEST = HERE / "upgrade_publish_contract_test.rs"

#: The frozen installer floor this gate pins (``sqr74_`` pins the floor).
EXPECTED_INSTALLER_FLOOR = "v0.30.812"

#: Frozen expectation about the real workflow.  ``release.yml`` is owned by the
#: release pipeline and does not invoke the guard yet, so the strict audit must
#: reject it.  This is asserted directly instead of being derived from the
#: guard's own reported boolean; flip it only together with the wiring change.
EXPECT_RELEASE_WORKFLOW_WIRED = False

#: Real workflow surfaces the guard's public exits must map onto.
WORKFLOW_PUBLIC_STEPS = {
    "binary-upload-stable": ("build-and-upload", "Upload dual-channel release objects via the credential broker"),
    "binary-upload-beta": ("build-and-upload", "Upload dual-channel release objects via the credential broker"),
    "installer-upload": ("upload-install-scripts", "Upload install.sh and install.ps1 via the credential broker"),
    "homebrew-tap": ("update-homebrew-tap", "Update Homebrew tap"),
}

#: Real external-fetch surfaces (cold fetches from the public CDN).
WORKFLOW_FETCH_STEPS = {
    "upload-install-scripts": ("Reject stale installer versions", "Verify CDN installer versions"),
}

WORKFLOW_NEEDS = {
    "build-candidates": ["windows-regression-test"],
    "build-and-upload": ["windows-regression-test", "build-candidates"],
    "upload-install-scripts": ["build-and-upload"],
    "update-homebrew-tap": ["build-and-upload"],
}


# --------------------------------------------------------------------------- #
# helpers
# --------------------------------------------------------------------------- #


def require(condition: Any, message: str) -> None:
    """An acceptance-critical check that survives ``python -O``."""
    if not condition:
        raise AssertionError(message)


def _load(path: Path) -> Any:
    return guard.load_json(path)


def _guard(*argv: str, env: Optional[Dict[str, str]] = None) -> subprocess.CompletedProcess:
    environment = dict(os.environ)
    environment.setdefault("PYTHONDONTWRITEBYTECODE", "1")
    # Keep every invocation hermetic: an ambient backend revision, ambient
    # controller attestation or ambient clock must never leak into a case.
    for name in (
        "LIBRA_BACKEND_CHECKOUT",
        "LIBRA_BACKEND_CF_SHA",
        "SQR74_NOW",
        "SQR74_CONTROLLER_APPROVAL_REF",
        "SQR74_CONTROLLER_APPROVAL_DIGEST",
        "SQR74_EXPECTED_RESULT_SET_DIGEST",
    ):
        environment.pop(name, None)
    if env:
        environment.update(env)
    return subprocess.run(
        [sys.executable, "-B", str(GUARD), *argv],
        capture_output=True,
        text=True,
        env=environment,
    )


def _write_json(path: Path, payload: Any) -> Path:
    path.write_text(json.dumps(payload, sort_keys=True), encoding="utf-8")
    return path


def _gate(
    bundle: Dict[str, Any],
    now: str,
    scratch: Path,
    *,
    mode: str = "replay",
    managed_gap: Optional[Path] = None,
    approval_manifest: Optional[Path] = None,
    controller_approval: Optional[Path] = None,
    env: Optional[Dict[str, str]] = None,
) -> Tuple[int, Dict[str, Any]]:
    path = scratch / "bundle.json"
    path.write_text(json.dumps(bundle, sort_keys=True), encoding="utf-8")
    argv = ["--gate", "--mode", mode, "--bundle", str(path), "--now", now, "--json"]
    if managed_gap is not None:
        argv += ["--managed-gap", str(managed_gap)]
    if approval_manifest is not None:
        argv += ["--approval-manifest", str(approval_manifest)]
    if controller_approval is not None:
        argv += ["--controller-approval", str(controller_approval)]
    completed = _guard(*argv, env=env)
    if completed.returncode not in (0, 3):
        raise AssertionError(f"guard exited {completed.returncode}: {completed.stdout}{completed.stderr}")
    require("Traceback" not in completed.stderr, f"the guard must never traceback: {completed.stderr}")
    return completed.returncode, json.loads(completed.stdout)


def _mutations(case: Dict[str, Any]) -> List[Dict[str, Any]]:
    if case.get("mutations"):
        return list(case["mutations"])
    if case.get("mutation"):
        return [case["mutation"]]
    return []


def _case_manifest_digest(document: Dict[str, Any]) -> str:
    return guard.digest_obj({key: value for key, value in document.items() if key != "expected_result_set_digest"})


def _case_approval(document: Dict[str, Any], case: Dict[str, Any]) -> Tuple[Dict[str, Any], List[Dict[str, Any]]]:
    """The frozen replay controller approval plus this case's approval mutations."""
    approval = copy.deepcopy(document["replay_controller_approval"])
    applied = list(case.get("approval_mutations") or [])
    for mutation in applied:
        guard.apply_mutation(approval, mutation)
    return approval, applied


def _replay_cases(transform: Optional[Any] = None) -> List[Dict[str, Any]]:
    document = _load(GO_CASES)
    records: List[Dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="sqr74-replay-") as scratch_name:
        scratch = Path(scratch_name)
        for case in document["cases"]:
            bundle = copy.deepcopy(document["control_bundle"])
            applied = _mutations(case)
            for mutation in applied:
                guard.apply_mutation(bundle, mutation)
            if transform is not None:
                transform(bundle)
            approval, approval_applied = _case_approval(document, case)
            approval_path = _write_json(scratch / "controller-approval.json", approval)
            input_digest = guard.digest_obj(bundle)
            returncode, verdict = _gate(
                bundle, document["now"], scratch, controller_approval=approval_path
            )
            codes = sorted({item["code"] for item in verdict["findings"]})
            exits = {name: ("approved" if item["approved"] else "rejected") for name, item in verdict["exits"].items()}
            records.append(
                {
                    "id": case["id"],
                    "category": case["category"],
                    "mutations_digest": guard.digest_obj(applied),
                    "approval_mutations_digest": guard.digest_obj(approval_applied),
                    "controller_approval_digest": guard.controller_approval_digest(approval),
                    "transform": getattr(transform, "__name__", None),
                    "input_digest": input_digest,
                    "returncode": returncode,
                    "admission": verdict["admission"],
                    "production_authorized": verdict["production_authorized"],
                    "approved": verdict["approved"],
                    "public_uploads": verdict["public_uploads"],
                    "new_public_uploads": verdict["new_public_uploads"],
                    "authorized_public_uploads": verdict["authorized_public_uploads"],
                    "authorized_installer_piece": verdict["authorized_installer_piece"],
                    "exits": exits,
                    "codes": codes,
                    "verdict_digest": verdict["verdict_digest"],
                }
            )
            require(verdict["admission"] == "replay", f"{case['id']}: the replay must stay synthetic")
            require(
                verdict["production_authorized"] is False,
                f"{case['id']}: a replay verdict must never be a production authorization",
            )
            require(
                verdict["authorized_public_uploads"] == [],
                f"{case['id']}: a replay verdict must authorize no upload",
            )
            require(verdict["approved"] == case["expect_approved"], f"{case['id']}: approved mismatch")
            require(
                verdict["public_uploads"] == case["expect_public_uploads"],
                f"{case['id']}: public_uploads {verdict['public_uploads']} != {case['expect_public_uploads']}",
            )
            for name, expected in case["expect_exits"].items():
                require(exits.get(name) == expected, f"{case['id']}: exit {name} is {exits.get(name)}, want {expected}")
            require(
                codes == sorted(set(case["expect_codes"])),
                f"{case['id']}: finding codes {codes} != the frozen expectation {sorted(set(case['expect_codes']))}",
            )
            if not case["expect_approved"]:
                require(returncode == 3, f"{case['id']}: a rejected round must exit 3, got {returncode}")
                require(verdict["new_public_uploads"] == [], f"{case['id']}: a rejected round must upload nothing")
                require(
                    all(item["approved"] is False for item in verdict["exits"].values()),
                    f"{case['id']}: a rejected round must approve no exit",
                )
            else:
                require(returncode == 0, f"{case['id']}: an approved round must exit 0, got {returncode}")
    return records


def _replay_managed_gap(transform: Optional[Any] = None) -> List[Dict[str, Any]]:
    document = _load(GO_CASES)
    gap = _load(MANAGED_GAP)
    records: List[Dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="sqr74-managed-") as scratch_name:
        scratch = Path(scratch_name)
        approval_path = _write_json(
            scratch / "controller-approval.json", copy.deepcopy(document["replay_controller_approval"])
        )
        for group in gap["reject_groups"]:
            bundle = copy.deepcopy(document["control_bundle"])
            applied = [group["mutation"]]
            for mutation in applied:
                guard.apply_mutation(bundle, mutation)
            if transform is not None:
                transform(bundle)
            input_digest = guard.digest_obj(bundle)
            returncode, verdict = _gate(
                bundle, document["now"], scratch, controller_approval=approval_path
            )
            codes = sorted({item["code"] for item in verdict["findings"]})
            require(returncode == 3, f"{group['id']}: expected exit 3, got {returncode}")
            require(verdict["public_uploads"] == 0, f"{group['id']}: public uploads must be zero")
            require(verdict["new_public_uploads"] == [], f"{group['id']}: no exit may be newly released")
            require(
                codes == sorted(set(group["expect_codes"])),
                f"{group['id']}: finding codes {codes} != {sorted(set(group['expect_codes']))}",
            )
            records.append(
                {
                    "id": group["id"],
                    "kind": group["kind"],
                    "mutations_digest": guard.digest_obj(applied),
                    "transform": getattr(transform, "__name__", None),
                    "input_digest": input_digest,
                    "returncode": returncode,
                    "admission": verdict["admission"],
                    "production_authorized": verdict["production_authorized"],
                    "public_uploads": verdict["public_uploads"],
                    "codes": codes,
                    "verdict_digest": verdict["verdict_digest"],
                }
            )
    return records


def _sealed_record(transform: Optional[Any] = None) -> Dict[str, Any]:
    """The complete sealed replay record the fifth-gate digest binds."""
    document = _load(GO_CASES)
    gap = _load(MANAGED_GAP)
    return {
        "schema": "sqr74-sealed-replay/1",
        "policy_revision": guard.POLICY_GENERATION,
        "guard_policy_digest": guard.policy_digest(),
        "case_manifest_digest": _case_manifest_digest(document),
        "roster_digest": guard.digest_obj(gap),
        "records": _replay_cases(transform) + _replay_managed_gap(transform),
    }


def _result_set_digest(transform: Optional[Any] = None) -> str:
    return guard.digest_obj(_sealed_record(transform))


def _workflow_jobs(text: str) -> Dict[str, List[str]]:
    """Map every top-level job to its body lines."""
    jobs: Dict[str, List[str]] = {}
    current: Optional[str] = None
    inside = False
    for line in text.splitlines():
        if line.startswith("jobs:"):
            inside = True
            continue
        if inside and re.match(r"^  [\w-]+:\s*$", line):
            current = line.strip().rstrip(":")
            jobs[current] = []
            continue
        if inside and current is not None and line.startswith("    "):
            jobs[current].append(line)
    return jobs


def _needs_of(body: List[str]) -> List[str]:
    for line in body:
        match = re.match(r"^\s*needs:\s*(.+)$", line)
        if match:
            value = match.group(1).strip()
            if value.startswith("["):
                return [item.strip().strip("'\"") for item in value.strip("[]").split(",") if item.strip()]
            return [value.strip("'\"")]
    return []


def _has_step(body: List[str], name: str) -> bool:
    return any(line.strip() == f"- name: {name}" for line in body)


def _build_backend_checkout(scratch: Path, cf_sha: str) -> Path:
    """A clean, pinned synthetic backend checkout built from this repo's fixtures."""
    checkout = scratch / "backend"
    (checkout / ".git" / "refs" / "heads").mkdir(parents=True, exist_ok=True)
    (checkout / ".git" / "HEAD").write_text("ref: refs/heads/cf\n", encoding="utf-8")
    (checkout / ".git" / "refs" / "heads" / "cf").write_text(cf_sha + "\n", encoding="utf-8")
    for kind in guard.HANDOVER_KINDS:
        target = checkout / guard.BACKEND_FIXTURES[kind]
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes((REPO_ROOT / guard.HANDOVER_FIXTURES[kind]).read_bytes())
    return checkout


EVIDENCE_PROGRAM = (
    "import json;"
    "kinds=['transition','channel'];"
    "[print('SQR74_HANDOVER_EVIDENCE '+json.dumps("
    "{'kind':k,'comparisons_run':1,'skipped':0,'filtered':0,'exit_code':0})) for k in kinds]"
)


# --------------------------------------------------------------------------- #
# cases
# --------------------------------------------------------------------------- #


def test_sqr74_control_round_is_approved() -> None:
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-control-") as scratch_name:
        returncode, verdict = _gate(document["control_bundle"], document["now"], Path(scratch_name))
    require(returncode == 0, str(verdict["findings"]))
    require(verdict["approved"] is True, "the frozen control round must be approved")
    requested = sorted(document["control_bundle"]["requested_exits"])
    require(verdict["public_uploads"] == len(requested), str(verdict["public_uploads"]))
    require(verdict["new_public_uploads"] == requested, str(verdict["new_public_uploads"]))
    require(verdict["findings"] == [], str(verdict["findings"]))
    require(verdict["admission"] == "replay", "the control round is a replay")
    require(verdict["production_authorized"] is False, "a replay must never authorize a production upload")
    require(verdict["authorized_public_uploads"] == [], "a replay authorizes nothing")
    # The authorization names the eligible installer piece, its approved digest,
    # the permit and the attempt -- never an aggregate exit.
    piece = verdict["authorized_installer_piece"]
    require(isinstance(piece, dict), f"the verdict must name the authorized installer piece, got {piece!r}")
    manifest = document["replay_manifest"]
    require(piece["piece"] == "install.sh", str(piece))
    require(piece["version"] == manifest["release"]["tag"], str(piece))
    require(piece["artifact_digest"] == manifest["installers"]["install.sh"]["sha256"], str(piece))
    require(piece["permit_id"] == manifest["permit_scope"]["installer-upload"]["permit_id"], str(piece))
    require(piece["attempt"] == manifest["release"]["attempt"], str(piece))
    for name, item in verdict["exits"].items():
        if name in requested:
            require(item["requested"] is True, f"{name}: the control round requests this exit")
            require(item["already_published"] is False, f"{name}: nothing is published yet")
        else:
            # The two binary exits are authoritative controller-recorded completed
            # publications of this attempt; they are prerequisites, not new uploads.
            require(item["requested"] is False, f"{name}: a completed publication is not requested again")
            require(item["already_published"] is True, f"{name}: the binary exit must be completed")
            require(item["approved"] is False, f"{name}: an already published exit is never approved again")


def test_sqr74_go_case_replay() -> None:
    records = _replay_cases()
    require(records, "the go-case manifest must not be empty")
    for record in records:
        if record["approved"]:
            continue
        require(record["public_uploads"] == 0, str(record))


def test_sqr74_five_single_item_categories_are_covered() -> None:
    document = _load(GO_CASES)
    declared = document["categories"]
    require(len(declared) == 5, str(declared))
    seen = {case["category"] for case in document["cases"]}
    for category in declared:
        require(category in seen, f"no case covers the {category!r} category")
    records = {record["id"]: record for record in _replay_cases()}
    for case in document["cases"]:
        if case["category"] not in declared:
            continue
        record = records[case["id"]]
        require(record["public_uploads"] == 0, f"{case['id']} must not release anything")


def test_sqr74_managed_gap_reject_groups_zero_uploads() -> None:
    gap = _load(MANAGED_GAP)
    kinds = {group["kind"] for group in gap["reject_groups"]}
    for required in ("missing-piece", "substituted-piece", "breached-commitment", "downgraded", "historical-as-current"):
        require(required in kinds, f"the managed-gap manifest must cover {required!r}")
    records = _replay_managed_gap()
    require(len(records) == len(gap["reject_groups"]), "every reject group must be replayed")
    for record in records:
        require(record["public_uploads"] == 0, str(record))


def test_sqr74_result_set_digest_is_stable() -> None:
    """Local deterministic replay: the sealed digest must be reproducible."""
    document = _load(GO_CASES)
    first = _result_set_digest()
    second = _result_set_digest()
    require(first == second, "the replay is not deterministic")
    require(re.fullmatch(r"[0-9a-f]{64}", first) is not None, "the sealed digest must be 64-hex")
    pinned = document["expected_result_set_digest"]
    require(
        first == pinned,
        f"the sealed replay digest {first} != the independently pinned {pinned}; "
        "update tests/fixtures/sqr74_go_cases.json only together with a reviewed policy change",
    )
    print(f"SQR74_RESULT_SET_DIGEST={first}")


def qualify() -> None:
    """Qualification mode: the expected digest must come from *outside* this repository.

    The fixture's own ``expected_result_set_digest`` is candidate-controlled, so
    qualification refuses to run without an independently supplied
    ``SQR74_EXPECTED_RESULT_SET_DIGEST`` and refuses to report success on a
    mismatch.
    """
    supplied = os.environ.get("SQR74_EXPECTED_RESULT_SET_DIGEST")
    if not supplied:
        raise AssertionError(
            "qualification requires the independently supplied SQR74_EXPECTED_RESULT_SET_DIGEST; "
            "the digest pinned in tests/fixtures/sqr74_go_cases.json is candidate-controlled"
        )
    if re.fullmatch(r"[0-9a-f]{64}", supplied) is None:
        raise AssertionError(f"SQR74_EXPECTED_RESULT_SET_DIGEST={supplied!r} is not a 64-hex digest")
    first = _result_set_digest()
    if first != supplied:
        raise AssertionError(
            f"the sealed replay digest {first} != the independently supplied expected digest {supplied}"
        )
    print(f"SQR74_RESULT_SET_DIGEST={first}")


def relabel_records(bundle: Dict[str, Any]) -> None:
    """Relabel every platform record without changing any verdict."""
    for record in bundle.get("platforms", []):
        if isinstance(record, dict) and isinstance(record.get("platform"), str):
            record["record_id"] = f"sqr74-relabelled-{record['platform']}-{record.get('channel')}"


def test_sqr74_sealed_digest_binds_inputs() -> None:
    """An input change must move the sealed digest even when every verdict matches."""
    baseline_record = _sealed_record()
    baseline = guard.digest_obj(baseline_record)
    # ``record_id`` is an identity label: relabelling it leaves every verdict,
    # every finding code and every verdict digest unchanged, but it is still
    # part of the evaluated input.
    mutated_record = _sealed_record(relabel_records)
    mutated = guard.digest_obj(mutated_record)
    require(baseline != mutated, "the sealed digest must bind the complete evaluated inputs")
    for before, after in zip(baseline_record["records"], mutated_record["records"]):
        require(before["id"] == after["id"], "the record sets must stay aligned")
        require(
            before["verdict_digest"] == after["verdict_digest"],
            f"{before['id']}: the relabelled input must not change the verdict",
        )
        require(
            before["input_digest"] != after["input_digest"],
            f"{before['id']}: the relabelled input must change the input digest",
        )


def test_sqr74_release_workflow_dependencies() -> None:
    text = guard.read_text(RELEASE_WORKFLOW)
    jobs = _workflow_jobs(text)
    for job, needs in WORKFLOW_NEEDS.items():
        require(job in jobs, f"release.yml lost the {job} job")
        require(sorted(_needs_of(jobs[job])) == sorted(needs), f"{job}: needs {_needs_of(jobs[job])} != {needs}")
    for exit_name, (job, step) in WORKFLOW_PUBLIC_STEPS.items():
        require(job in jobs, f"{exit_name}: job {job} is missing")
        require(_has_step(jobs[job], step), f"{exit_name}: step {step!r} is missing from {job}")
        require(exit_name in guard.PUBLIC_EXITS, f"{exit_name} is not a guard public exit")
    for job, steps in WORKFLOW_FETCH_STEPS.items():
        for step in steps:
            require(_has_step(jobs[job], step), f"{job}: external fetch step {step!r} is missing")


def test_sqr74_release_profiles_audit() -> None:
    completed = _guard("--release-profiles", "--json")
    require(completed.returncode == 0, completed.stdout + completed.stderr)
    report = json.loads(completed.stdout)
    require(report["ok"] is True, str(report["findings"]))
    phases = report["phases"]
    require(phases[guard.ENABLED_PHASE]["status"] == "enabled", "the bridge phase must stay enabled")
    for name, phase in phases.items():
        if name == guard.ENABLED_PHASE:
            continue
        require(phase["status"] == "pre-verification", f"{name} must stay pre-verification until it is re-frozen")
    require(report["profile_evidence"]["provided"] is False, "no profile evidence is supplied by default")

    strict = _guard("--release-profiles", "--require-profile-evidence", "--json")
    require(strict.returncode == 3, strict.stdout + strict.stderr)
    codes = {item["code"] for item in json.loads(strict.stdout)["findings"]}
    for expected in (
        "profile-evidence-missing",
        "profile-approved-closure-missing",
        "profile-release-approval-missing",
        "profile-controller-approval-missing",
    ):
        require(expected in codes, f"the strict profile-evidence audit must report {expected}, got {sorted(codes)}")
    require(
        len([item for item in json.loads(strict.stdout)["findings"] if item["code"] == "profile-evidence-missing"]) == 8,
        "the strict audit must require complete evidence across all eight platform/channel combinations",
    )


def test_sqr74_release_profiles_negative_control() -> None:
    completed = _guard("--release-profiles", "--negative-control", "--json")
    require(completed.returncode == 0, completed.stdout + completed.stderr)
    report = json.loads(completed.stdout)
    control = report["negative_control"]
    require(control["samples"] > 0, "the negative control must drive samples")
    # ``matched`` counts every sample that produced exactly its expected codes;
    # ``blocked`` counts only the samples that really produced findings, and
    # ``baseline_ok`` the intentionally successful baselines.
    require(control["matched"] == control["samples"], str([item for item in control["results"] if not item["ok"]]))
    require(control["blocked"] == len([item for item in control["results"] if item["blocked"]]), str(control["blocked"]))
    require(
        control["baseline_ok"] == len([item for item in control["results"] if not item["expected_codes"]]),
        str(control["baseline_ok"]),
    )
    require(control["blocked"] + control["baseline_ok"] == control["matched"], str(control))
    for result in control["results"]:
        require(result["ok"] is True, str(result))
        require(
            result["codes"] == result["expected_codes"],
            f"{result['group']}/{result['sample']}: {result['codes']} != {result['expected_codes']}",
        )
    labels = [f"{item['group']}/{item['phase']}/{item['channel']}/{item['platform']}/{item['sample']}" for item in control["results"]]
    require(len(labels) == len(set(labels)), "the negative control must not contain duplicate samples")
    samples = {result["sample"] for result in control["results"]}
    for required in (
        "extra-feature:test-upgrade",
        "missing-feature:keyring",
        "all-features",
        "empty-features",
        "root-only-dependency-closure",
        "unknown-channel",
        "build-identity-unbound",
    ):
        require(required in samples, f"the negative control must exercise {required!r}")
    gate_samples = [item for item in control["results"] if item["group"] == "public-gate"]
    require(len(gate_samples) == 8, f"the complete public gate must be driven across all 8 combinations, got {len(gate_samples)}")
    for item in gate_samples:
        require(
            sorted(item["codes"]) == ["approval-manifest-digest-mismatch", "artifact-digest-not-approved"],
            str(item),
        )


def test_sqr74_guard_wiring_is_reported() -> None:
    completed = _guard("--release-profiles", "--json")
    require(completed.returncode == 0, completed.stdout + completed.stderr)
    report = json.loads(completed.stdout)
    require(isinstance(report["guard_wired"], bool), "the audit must report the wiring state")
    require(
        report["guard_wired"] is EXPECT_RELEASE_WORKFLOW_WIRED,
        "release.yml wiring changed; update EXPECT_RELEASE_WORKFLOW_WIRED together with the workflow change",
    )
    strict = _guard("--release-profiles", "--require-wiring", "--json")
    if EXPECT_RELEASE_WORKFLOW_WIRED:
        require(strict.returncode == 0, strict.stdout + strict.stderr)
    else:
        require(strict.returncode == 3, strict.stdout + strict.stderr)
        codes = {item["code"] for item in json.loads(strict.stdout)["findings"]}
        require("guard-not-wired" in codes, f"the strict audit must report guard-not-wired, got {sorted(codes)}")


def test_sqr74_wiring_detector_negative_controls() -> None:
    """The strict wiring detector must reject every non-enforcing invocation."""
    guard_run = (
        'python3 -B tests/check_storage_release.py --gate --mode production '
        '--bundle "$SQR74_APPROVAL_BUNDLE" '
        '--approval-manifest "$SQR74_APPROVAL_MANIFEST" --managed-gap "$SQR74_MANAGED_GAP" '
        '--controller-approval "$SQR74_CONTROLLER_APPROVAL" --json'
    )
    upload = "      - name: Upload dual-channel release objects via the credential broker\n        run: ./upload.sh\n"

    def workflow(
        *,
        run: str = guard_run,
        block: Optional[str] = None,
        if_line: Optional[str] = None,
        continue_on_error: Optional[str] = None,
        after_upload: bool = False,
        needs: str = "[windows-regression-test, build-candidates]",
        extra_step: str = "",
        shell: Optional[str] = None,
        job_shell: Optional[str] = None,
        defaults_block: Optional[str] = None,
    ) -> str:
        if block is not None:
            body_lines = "".join(f"          {line}\n" for line in block.splitlines())
            step = f"      - name: SQR-74 release guard\n        run: |\n{body_lines}"
        else:
            step = f"      - name: SQR-74 release guard\n        run: {run}\n"
        if shell is not None:
            step += f"        shell: {shell}\n"
        if if_line is not None:
            step += f"        if: {if_line}\n"
        if continue_on_error is not None:
            step += f"        continue-on-error: {continue_on_error}\n"
        body = (upload + step) if after_upload else (step + upload)
        defaults = ""
        if defaults_block is not None:
            defaults = defaults_block
        elif job_shell is not None:
            defaults = f"    defaults:\n      run:\n        shell: {job_shell}\n"
        return (
            "jobs:\n"
            "  build-and-upload:\n"
            f"    needs: {needs}\n"
            f"{defaults}"
            "    steps:\n"
            f"{body}{extra_step}"
            "  upload-install-scripts:\n"
            "    needs: [build-and-upload]\n"
            "    steps:\n"
            f"      - name: SQR-74 release guard\n        run: {guard_run}\n"
            "      - name: Upload install.sh and install.ps1 via the credential broker\n"
            "        run: ./upload-installers.sh\n"
            "  update-homebrew-tap:\n"
            "    needs: [build-and-upload]\n"
            "    steps:\n"
            f"      - name: SQR-74 release guard\n        run: {guard_run}\n"
            "      - name: Update Homebrew tap\n"
            "        run: ./homebrew.sh\n"
        )

    require(guard.wiring_findings(workflow()) == [], "a correctly wired workflow must pass the detector")

    def codes(text: str) -> List[str]:
        return sorted({item["code"] for item in guard.wiring_findings(text)})

    require(
        "guard-not-wired" in codes(workflow(run="echo ok # tests/check_storage_release.py --gate")),
        "a comment must never count as wiring",
    )
    require(
        "guard-not-wired" in codes(workflow(run="echo nothing to see here")),
        "an unrelated command must never count as wiring",
    )
    # A non-executing form that merely *prints* the guard command is refused.
    require(
        "guard-not-wired" in codes(workflow(run=f"echo {guard_run}")),
        "an echo of the guard command must never count as wiring",
    )
    require(
        "guard-wiring-failure-suppressed" in codes(workflow(run=guard_run + " || true")),
        "a failure-suppressing guard invocation must be rejected",
    )
    require(
        "guard-wiring-failure-suppressed" in codes(workflow(run=guard_run + "; true")),
        "a failure-suppressing guard invocation must be rejected",
    )
    require(
        "guard-wiring-failure-suppressed" in codes(workflow(block=f"set +e\n{guard_run}")),
        "a set +e guard step must be rejected",
    )
    require(
        "guard-wiring-step-gated" in codes(workflow(if_line="false")),
        "a skipped guard step must be rejected",
    )
    require(
        "guard-wiring-step-gated" in codes(workflow(continue_on_error="true")),
        "a continue-on-error guard step must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(run=guard_run + " --mode replay")),
        "a replay-mode invocation must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace(' --controller-approval "$SQR74_CONTROLLER_APPROVAL"', ""))
        ),
        "a guard step without the controller approval input must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(run="python3 -B tests/check_storage_release.py --gate")),
        "a guard step without the authenticated inputs must be rejected",
    )
    require(
        "guard-wiring-after-upload" in codes(workflow(after_upload=True)),
        "a guard step after the public upload must be rejected",
    )
    require(
        "guard-wiring-needs-missing" in codes(workflow(needs="[build-candidates]")),
        "a missing job dependency must be rejected",
    )
    require(
        "guard-wiring-step-name" in codes(
            workflow().replace("- name: SQR-74 release guard", "- name: Run the guard", 1)
        ),
        "a renamed guard step must be rejected",
    )
    # The step must reduce to exactly one unconditional, validated command line.
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace("--mode production", "--mode=replay"))
        ),
        "a --mode=replay invocation must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(run=guard_run + " --help")),
        "a help-only invocation must be rejected; it can exit successfully without evaluating the bundle",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(run=guard_run + " -h")),
        "a -h invocation must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(run=guard_run + " --now 2026-12-30T12:00:00Z")),
        "a caller-selected clock must be rejected in a wired production invocation",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(block=f"exit 0\n{guard_run}")),
        "a multiline step with an earlier successful exit must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(block=f"{guard_run}\nexit 0")),
        "a multiline step with a trailing successful exit must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(workflow(run=guard_run + " > guard.log")),
        "a redirected invocation must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace("python3 -B", "python3 -O -B"))
        ),
        "an optimized interpreter invocation must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace('"$SQR74_APPROVAL_BUNDLE"', '"tests/fixtures/sqr74_go_cases.json"'))
        ),
        "a checked-in fixture path must never be an approved production input",
    )

    # P1-13: the exact approved script path is required; ``endswith`` is not
    # enough.
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace("tests/check_storage_release.py", "other/tests/check_storage_release.py"))
        ),
        "an alternative guard script path must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace("tests/check_storage_release.py", "./tests/../tests/check_storage_release.py"))
        ),
        "a traversing guard script path must be rejected",
    )
    require(
        guard.wiring_findings(workflow(run=guard_run.replace("tests/check_storage_release.py", "./tests/check_storage_release.py"))) == [],
        "the explicitly documented equivalent script path must stay accepted",
    )

    # P1-13: the effective step shell must actually execute the guard.
    require(
        "guard-wiring-shell-invalid" in codes(workflow(shell="echo {0}")),
        "a non-executing custom shell must be rejected",
    )
    require(
        "guard-wiring-shell-invalid" in codes(workflow(job_shell="echo {0}")),
        "a non-executing job-level default shell must be rejected",
    )
    require(
        guard.wiring_findings(workflow(shell="bash")) == [],
        "an approved executing shell must stay accepted",
    )
    require(
        guard.wiring_findings(workflow(job_shell="pwsh")) == [],
        "an approved job-level default shell must stay accepted",
    )

    # P1-13: a valid YAML representation of a job default may never hide a
    # non-executing shell.  An unquoted trailing comment must not stop the
    # block keys from being recognized, and an inline / flow value must fail
    # closed because the effective shell cannot be resolved.
    require(
        "guard-wiring-shell-invalid" in codes(
            workflow(defaults_block="    defaults: # Job defaults\n      run:\n        shell: echo {0}\n")
        ),
        "a job default behind an inline comment must still be rejected",
    )
    require(
        "guard-wiring-shell-invalid" in codes(
            workflow(defaults_block='    defaults: {run: {shell: "echo {0}"}}\n')
        ),
        "an equivalent flow-mapping job default must fail closed",
    )
    require(
        "guard-wiring-shell-invalid" in codes(
            workflow(defaults_block='    defaults:\n      run: {shell: "echo {0}"}\n')
        ),
        "an inline run mapping must fail closed",
    )
    require(
        "guard-wiring-shell-invalid" in codes(
            workflow(defaults_block="    defaults:\n      run:\n        shell: echo {0} # prints only\n")
        ),
        "a trailing comment on the job shell value must not hide a non-executing shell",
    )
    require(
        guard.wiring_findings(
            workflow(defaults_block="    defaults: # Job defaults\n      run:\n        shell: bash # approved\n")
        ) == [],
        "a comment-stripped approved job shell must stay accepted",
    )
    require(
        guard.wiring_findings(
            workflow(shell="bash", defaults_block='    defaults: {run: {shell: "echo {0}"}}\n')
        ) == [],
        "an explicit approved step-level shell must keep precedence over an unresolvable job default",
    )
    require(
        "guard-wiring-shell-invalid" in codes(
            workflow(shell="echo {0}", defaults_block='    defaults: {run: {shell: "echo {0}"}}\n')
        ),
        "an explicit non-executing step-level shell must stay rejected",
    )

    # P1-13: a flag-shaped value may never stand in for a production input.
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace('"$SQR74_APPROVAL_BUNDLE"', "--help"))
        ),
        "a flag-shaped bundle value must be rejected",
    )
    require(
        "guard-wiring-command-invalid" in codes(
            workflow(run=guard_run.replace('"$SQR74_APPROVAL_MANIFEST"', "--mode"))
        ),
        "a flag-shaped manifest value must be rejected",
    )


def test_sqr74_installer_version_floor() -> None:
    require(guard.INSTALLER_VERSION_FLOOR == EXPECTED_INSTALLER_FLOOR, "the frozen installer floor drifted")
    cargo_text = guard.read_text(REPO_ROOT / "Cargo.toml")
    install_sh = guard.read_text(REPO_ROOT / "install.sh")
    install_ps1 = guard.read_text(REPO_ROOT / "install.ps1")
    cargo_version = guard.cargo_package_version(cargo_text)
    sh_version = guard.install_sh_version(install_sh)
    ps1_version = guard.install_ps1_version(install_ps1)
    require(sh_version == ps1_version == f"v{cargo_version}", f"{sh_version} {ps1_version} {cargo_version}")
    floor = guard.semver_tuple(EXPECTED_INSTALLER_FLOOR)
    require(guard.semver_tuple(sh_version) >= floor, "the installer fell below the frozen floor")
    # The cross-version lock both installers must keep: a signed manifest older
    # than the installer's own baseline is refused outright.
    require('semver_less "$STABLE_VERSION" "${DEFAULT_VERSION#v}"' in install_sh, "install.sh lost the baseline lock")
    require(
        '[version]$payloadVersion -lt [version]$DefaultVersion.TrimStart("v")' in install_ps1,
        "install.ps1 lost the baseline lock",
    )

    document = _load(GO_CASES)
    bundle = copy.deepcopy(document["control_bundle"])
    bundle["installer"]["install_sh"]["default_version"] = "v0.0.1"
    with tempfile.TemporaryDirectory(prefix="sqr74-floor-") as scratch_name:
        returncode, verdict = _gate(bundle, document["now"], Path(scratch_name))
    require(returncode == 3, "a below-floor installer must be rejected")
    require(verdict["public_uploads"] == 0, "a below-floor installer must upload nothing")
    require("installer-below-floor" in {item["code"] for item in verdict["findings"]}, "installer-below-floor expected")


def test_sqr74_prescribed_handover_command() -> None:
    """Only the exact SQR-74 verification command is an approved comparison."""
    prescribed = list(guard.PRESCRIBED_HANDOVER_ARGV)
    require(guard.approved_handover_command(prescribed), "the prescribed command must be approved")
    require(
        "--features" in prescribed and "storage-sqlite,storage-redb,storage-queue,test-upgrade" in prescribed,
        "the prescribed command must select the storage features and test-upgrade",
    )
    require("--no-default-features" in prescribed, "the prescribed command must disable default features")
    require("--no-tests=fail" in prescribed, "the prescribed command must fail on zero tests")
    require("--retries" in prescribed and prescribed[prescribed.index("--retries") + 1] == "0", "zero retries")
    require(
        prescribed[prescribed.index("--success-output") + 1] == "immediate",
        "immediate successful-test output is mandatory",
    )

    def rejected(command: List[str], label: str) -> None:
        require(not guard.approved_handover_command(command), f"{label} must be refused")
        require(guard.handover_command_findings(command), f"{label} must produce a finding")

    rejected(["cargo", "nextest", "run", "--test", "upgrade_publish_contract_test"], "the abbreviated command")
    retries = list(prescribed)
    retries[retries.index("--retries") + 1] = "2"
    rejected(retries, "--retries 2")
    for option in ("--no-tests=fail", "--no-default-features", "--success-output", "--features", "-p", "--test"):
        dropped = list(prescribed)
        index = dropped.index(option)
        end = index + 2 if option in ("--retries", "--success-output", "--features", "-p", "--test") else index + 1
        rejected(dropped[:index] + dropped[end:], f"a command without {option}")
    filtered = list(prescribed) + ["--exact", "some_test"]
    rejected(filtered, "a filtering command")
    rejected(["cargo", "nextest", "run", "--test", "upgrade_publish_contract_test"] + prescribed[3:], "a reordered command")
    rejected([], "an empty command")
    rejected("cargo nextest run", "a string command")


def test_sqr74_handover_receipts() -> None:
    contract_text = guard.read_text(UPGRADE_CONTRACT_TEST)
    pinned = re.search(r'VECTOR_FILE_SHA256: &str = "([0-9a-f]{64})"', contract_text)
    require(pinned is not None, "upgrade_publish_contract_test.rs must pin the transition vector digest")
    cf_sha = "9c0ffee0deadbeef0123456789abcdef01234567"

    with tempfile.TemporaryDirectory(prefix="sqr74-handover-") as scratch_name:
        scratch = Path(scratch_name)
        checkout = _build_backend_checkout(scratch, cf_sha)
        receipts_path = scratch / "receipts.json"

        def verify(*extra: str, program: str = EVIDENCE_PROGRAM, env: Optional[Dict[str, str]] = None, out: Optional[Path] = None):
            argv = [
                "--verify-handover",
                "--mode",
                "replay",
                "--backend-checkout",
                str(checkout),
                "--backend-cf-sha",
                cf_sha,
                "--now",
                "2026-12-30T12:00:00Z",
                "--json",
            ]
            if out is not None:
                argv += ["--receipt-out", str(out)]
            argv += list(extra)
            argv += ["--", sys.executable, "-c", program]
            return _guard(*argv, env=env or {"LIBRA_TEST": "1"})

        completed = verify(out=receipts_path)
        require(completed.returncode == 0, completed.stdout + completed.stderr)
        doc = json.loads(completed.stdout)
        require(doc["ok"] is True, str(doc["findings"]))
        require(doc["synthetic"] is True, "replay emission must mark its receipts synthetic")
        kinds = [receipt["kind"] for receipt in doc["receipts"]]
        require(sorted(kinds) == sorted(guard.HANDOVER_KINDS), str(kinds))
        require(len(kinds) == len(set(kinds)), "exactly one receipt per kind")
        for receipt in doc["receipts"]:
            require(receipt["cf_sha"] == cf_sha, "every receipt binds the pinned backend revision")
            require(receipt["attempt"] == 1, "every receipt binds the current attempt")
            require(receipt["command_exit_code"] == 0, "every receipt records a zero exit")
            require(receipt["client_fixture_sha256"] == receipt["backend_fixture_sha256"], "fixtures must match")
            require(receipt["evidence"]["comparisons_run"] == 1, "each comparison must have run exactly once")
            require(receipt["evidence"]["skipped"] == 0, "no comparison may be skipped")
            require(receipt["evidence"]["filtered"] == 0, "no comparison may be filtered out")
        transition = next(receipt for receipt in doc["receipts"] if receipt["kind"] == "transition")
        require(
            transition["client_fixture_sha256"] == pinned.group(1),
            "the client's transition vector fixture drifted from the digest pinned in "
            "tests/upgrade_publish_contract_test.rs",
        )

        # A second emission for the same cf version is refused.
        duplicate = verify(out=receipts_path)
        require(duplicate.returncode == 3, duplicate.stdout + duplicate.stderr)
        require(
            "handover-receipt-duplicate" in {item["code"] for item in json.loads(duplicate.stdout)["findings"]},
            "a duplicate emission must be refused",
        )

        # An unapproved wrapped command is refused; production emission runs the
        # command validator before anything else is allowed to proceed.
        unrelated = _guard(
            "--verify-handover",
            "--mode",
            "production",
            "--backend-checkout",
            str(checkout),
            "--backend-cf-sha",
            cf_sha,
            "--json",
            "--",
            sys.executable,
            "-c",
            EVIDENCE_PROGRAM,
            env={"LIBRA_TEST": "1"},
        )
        require(unrelated.returncode == 3, unrelated.stdout + unrelated.stderr)
        require(
            "handover-command-not-approved" in {item["code"] for item in json.loads(unrelated.stdout)["findings"]},
            "an unapproved wrapped command must be refused",
        )
        require(json.loads(unrelated.stdout)["receipts"] == [], "no receipt may be emitted for a refused run")

        # A comparison that emitted no per-comparison evidence is refused.
        silent = verify(program="pass")
        require(silent.returncode == 3, silent.stdout + silent.stderr)
        require(
            "handover-evidence-missing" in {item["code"] for item in json.loads(silent.stdout)["findings"]},
            "a comparison without evidence must be refused",
        )
        require(json.loads(silent.stdout)["receipts"] == [], "no receipt may be emitted without evidence")

        # A skipped comparison is refused even though the command exited zero.
        skipped_program = (
            "import json;"
            "print('SQR74_HANDOVER_EVIDENCE '+json.dumps({'kind':'transition','comparisons_run':1,'skipped':1,'filtered':0,'exit_code':0}));"
            "print('SQR74_HANDOVER_EVIDENCE '+json.dumps({'kind':'channel','comparisons_run':1,'skipped':0,'filtered':0,'exit_code':0}))"
        )
        skipped = verify(program=skipped_program)
        require(skipped.returncode == 3, skipped.stdout + skipped.stderr)
        require(
            "handover-comparison-skipped" in {item["code"] for item in json.loads(skipped.stdout)["findings"]},
            "a skipped comparison must be refused",
        )

        # Restore a clean baseline before each independent mutation below.
        checkout = _build_backend_checkout(scratch / "unpinned", cf_sha)
        unpinned = _guard(
            "--verify-handover",
            "--mode",
            "replay",
            "--backend-checkout",
            str(checkout),
            "--backend-cf-sha",
            "0" * 40,
            "--json",
            "--",
            sys.executable,
            "-c",
            EVIDENCE_PROGRAM,
            env={"LIBRA_TEST": "1"},
        )
        require(unpinned.returncode == 3, "an unpinned checkout must be refused")
        require(json.loads(unpinned.stdout)["receipts"] == [], "no receipt for an unpinned checkout")

        checkout = _build_backend_checkout(scratch / "drifted", cf_sha)
        (checkout / guard.BACKEND_FIXTURES["channel"]).write_bytes(b"{}")
        drifted = _guard(
            "--verify-handover",
            "--mode",
            "replay",
            "--backend-checkout",
            str(checkout),
            "--backend-cf-sha",
            cf_sha,
            "--json",
            "--",
            sys.executable,
            "-c",
            EVIDENCE_PROGRAM,
            env={"LIBRA_TEST": "1"},
        )
        require(drifted.returncode == 3, "a drifted backend fixture must be refused")
        require(
            "handover-fixture-digest-mismatch" in {item["code"] for item in json.loads(drifted.stdout)["findings"]},
            "handover-fixture-digest-mismatch expected",
        )

        # Re-verifying the emitted receipt set succeeds; a tampered one fails.
        ok = _guard(
            "--check-handover-receipts",
            str(receipts_path),
            "--mode",
            "replay",
            "--backend-cf-sha",
            cf_sha,
            "--attempt",
            "1",
            "--now",
            "2026-12-30T12:00:00Z",
            "--allow-synthetic",
            "--json",
        )
        require(ok.returncode == 0, ok.stdout + ok.stderr)
        tampered = json.loads(receipts_path.read_text(encoding="utf-8"))
        tampered["receipts"].append(copy.deepcopy(tampered["receipts"][0]))
        tampered_path = scratch / "tampered.json"
        tampered_path.write_text(json.dumps(tampered), encoding="utf-8")
        bad = _guard(
            "--check-handover-receipts",
            str(tampered_path),
            "--mode",
            "replay",
            "--backend-cf-sha",
            cf_sha,
            "--attempt",
            "1",
            "--now",
            "2026-12-30T12:00:00Z",
            "--allow-synthetic",
            "--json",
        )
        require(bad.returncode == 3, "a tampered receipt set must be refused")
        require(
            "handover-receipt-duplicate" in {item["code"] for item in json.loads(bad.stdout)["findings"]},
            "handover-receipt-duplicate expected",
        )

        # Without the isolated flag the synthetic receipt set is refused outright.
        production = _guard(
            "--check-handover-receipts",
            str(receipts_path),
            "--mode",
            "replay",
            "--backend-cf-sha",
            cf_sha,
            "--attempt",
            "1",
            "--now",
            "2026-12-30T12:00:00Z",
            "--json",
        )
        require(production.returncode == 3, "a synthetic receipt set must never satisfy production revalidation")
        require(
            "handover-synthetic-receipt" in {item["code"] for item in json.loads(production.stdout)["findings"]},
            "handover-synthetic-receipt expected",
        )

        # Without LIBRA_TEST=1 the real comparison must not run at all, and the
        # rejection must be exactly the missing-hooks finding.
        checkout = _build_backend_checkout(scratch / "no-hooks", cf_sha)
        no_hooks = _guard(
            "--verify-handover",
            "--mode",
            "replay",
            "--backend-checkout",
            str(checkout),
            "--backend-cf-sha",
            cf_sha,
            "--json",
            "--",
            sys.executable,
            "-c",
            EVIDENCE_PROGRAM,
            env={"LIBRA_TEST": "0"},
        )
        require(no_hooks.returncode == 3, "a run without LIBRA_TEST=1 must be refused")
        findings = json.loads(no_hooks.stdout)["findings"]
        require(
            sorted({item["code"] for item in findings}) == ["handover-test-hooks-missing"],
            f"the missing-hooks control must produce exactly handover-test-hooks-missing, got {findings}",
        )
        require(json.loads(no_hooks.stdout)["receipts"] == [], "no receipt without the test hooks")

        # Replay emission can never produce a nonsynthetic receipt, whatever
        # flags it is given.
        forced = verify("--synthetic-handover")
        require(forced.returncode == 0, forced.stdout + forced.stderr)
        forced_doc = json.loads(forced.stdout)
        require(forced_doc["synthetic"] is True, "replay emission must stay synthetic")
        require(
            all(receipt["synthetic"] is True for receipt in forced_doc["receipts"]),
            "every replay receipt must be marked synthetic",
        )
        production_synthetic = _guard(
            "--verify-handover",
            "--mode",
            "production",
            "--backend-checkout",
            str(checkout),
            "--backend-cf-sha",
            cf_sha,
            "--synthetic-handover",
            "--json",
            "--",
            sys.executable,
            "-c",
            EVIDENCE_PROGRAM,
            env={"LIBRA_TEST": "1"},
        )
        require(production_synthetic.returncode == 3, production_synthetic.stdout + production_synthetic.stderr)
        require(
            "handover-synthetic-not-production"
            in {item["code"] for item in json.loads(production_synthetic.stdout)["findings"]},
            "a production emission may never be synthetic",
        )


def test_sqr74_handover_receipt_provenance() -> None:
    """Receipt provenance and standalone/public revalidation parity."""
    document = _load(GO_CASES)
    manifest = document["replay_manifest"]
    cf_sha = manifest["backend"]["cf_sha"]
    now = document["now"]

    with tempfile.TemporaryDirectory(prefix="sqr74-provenance-") as scratch_name:
        scratch = Path(scratch_name)
        manifest_path = _write_json(scratch / "manifest.json", manifest)
        approval_path = _write_json(
            scratch / "controller-approval.json", copy.deepcopy(document["replay_controller_approval"])
        )
        receipts = guard.build_handover_receipts(
            cf_sha=cf_sha,
            attempt=1,
            command=list(guard.PRESCRIBED_HANDOVER_ARGV),
            exit_code=0,
            observed_at="2026-12-30T06:00:00Z",
            evidence={
                "transition": {"comparisons_run": 1, "skipped": 0, "filtered": 0, "exit_code": 0},
                "channel": {"comparisons_run": 1, "skipped": 0, "filtered": 0, "exit_code": 0},
            },
            synthetic=True,
        )
        receipts_path = _write_json(scratch / "receipts.json", receipts)

        def standalone(
            doc_path: Path, *extra: str, env: Optional[Dict[str, str]] = None
        ) -> Tuple[int, List[str]]:
            completed = _guard(
                "--check-handover-receipts",
                str(doc_path),
                "--mode",
                "replay",
                "--approval-manifest",
                str(manifest_path),
                "--attempt",
                "1",
                "--now",
                now,
                "--allow-synthetic",
                "--json",
                *extra,
                env=env,
            )
            require(completed.returncode in (0, 3), completed.stdout + completed.stderr)
            return completed.returncode, sorted({item["code"] for item in json.loads(completed.stdout)["findings"]})

        returncode, codes = standalone(receipts_path, "--backend-cf-sha", cf_sha)
        require(returncode == 0, f"the baseline receipt set must revalidate cleanly, got {codes}")

        # The required backend revision is derived from the admitted manifest; a
        # disagreeing caller revision is refused.
        returncode, codes = standalone(receipts_path, "--backend-cf-sha", "1" * 40)
        require(returncode == 3, f"a mismatched caller cf_sha must be refused, got {codes}")
        require("handover-cf-mismatch" in codes, str(codes))

        # R3-P1-01: every configured revision is validated independently, so a
        # matching command-line value can never mask a disagreeing environment
        # value.
        returncode, codes = standalone(
            receipts_path, "--backend-cf-sha", cf_sha, env={"LIBRA_BACKEND_CF_SHA": "1" * 40}
        )
        require(returncode == 3, f"a disagreeing environment cf_sha must be refused, got {codes}")
        require("handover-cf-mismatch" in codes, str(codes))

        returncode, codes = standalone(
            receipts_path, "--backend-cf-sha", "1" * 40, env={"LIBRA_BACKEND_CF_SHA": "2" * 40}
        )
        require(returncode == 3, f"two disagreeing revisions must both be refused, got {codes}")
        require("handover-cf-mismatch" in codes, str(codes))

        # The receipt set's own top-level attempt must match the authorized one.
        stale = copy.deepcopy(receipts)
        stale["attempt"] = 2
        stale_path = _write_json(scratch / "stale-attempt.json", stale)
        returncode, codes = standalone(stale_path, "--backend-cf-sha", cf_sha)
        require(returncode == 3, f"a mismatched top-level attempt must be refused, got {codes}")
        require("handover-attempt-mismatch" in codes, str(codes))

        # The public admission path reports the identical mismatches.
        bundle = copy.deepcopy(document["control_bundle"])
        bundle["handover"]["cf_sha"] = "1" * 40
        bundle["handover"]["attempt"] = 2
        gate_returncode, verdict = _gate(
            bundle,
            now,
            scratch,
            managed_gap=MANAGED_GAP,
            approval_manifest=manifest_path,
            controller_approval=approval_path,
        )
        gate_codes = sorted({item["code"] for item in verdict["findings"]})
        require(gate_returncode == 3, str(gate_codes))
        for expected in ("handover-attempt-mismatch", "handover-cf-mismatch"):
            require(expected in gate_codes, f"{expected} must be reported by the public path, got {gate_codes}")

        # A receipt without an explicit synthetic classification is malformed;
        # it may never default to nonsynthetic and satisfy admission.
        unclassified = copy.deepcopy(receipts)
        for receipt in unclassified["receipts"]:
            del receipt["synthetic"]
        unclassified_path = _write_json(scratch / "unclassified.json", unclassified)
        returncode, codes = standalone(unclassified_path, "--backend-cf-sha", cf_sha)
        require(returncode == 3, f"an unclassified receipt set must be refused, got {codes}")
        require("handover-receipt-malformed" in codes, str(codes))

        # R3-P1-01: a boolean top-level attempt may never satisfy the authorized
        # attempt (``True == 1`` in Python).
        boolean_attempt = copy.deepcopy(receipts)
        boolean_attempt["attempt"] = True
        boolean_path = _write_json(scratch / "boolean-attempt.json", boolean_attempt)
        returncode, codes = standalone(boolean_path, "--backend-cf-sha", cf_sha)
        require(returncode == 3, f"a boolean top-level attempt must be refused, got {codes}")
        require("handover-attempt-mismatch" in codes, str(codes))

        # The public admission path refuses the identical boolean attempt.
        boolean_bundle = copy.deepcopy(document["control_bundle"])
        boolean_bundle["handover"]["attempt"] = True
        gate_returncode, boolean_verdict = _gate(
            boolean_bundle,
            now,
            scratch,
            managed_gap=MANAGED_GAP,
            approval_manifest=manifest_path,
            controller_approval=approval_path,
        )
        boolean_codes = sorted({item["code"] for item in boolean_verdict["findings"]})
        require(gate_returncode == 3, str(boolean_codes))
        require("handover-attempt-mismatch" in boolean_codes, str(boolean_codes))


def test_sqr74_installer_cases() -> None:
    completed = _guard("--installer-cases", "--now", "2026-12-30T12:00:00Z", "--json")
    require(completed.returncode == 0, completed.stdout + completed.stderr)
    report = json.loads(completed.stdout)
    require(report["ok"] is True, str(report["findings"]))
    ids = {case["id"] for case in report["cases"]}
    required_ids = [
        "adjacent-two-versions-both-scripts-happy",
        "reupload-already-published-piece",
        "second-version-transition",
        "mixed-state-old-ps1-against-new-approval",
        "mixed-state-old-ps1-still-approved",
        "withdrawn-after-first-piece",
        "expired-go-of-second-piece-not-masked",
        "valid-go-of-first-piece",
        "expired-approval",
        "wrong-piece",
        "drift-after-approval",
        "missing-go",
        "expired-go",
        "below-version-floor",
        "release-ordering",
        "already-published-piece-is-not-redecided",
        "windows-dual-name-ok",
        "windows-object-missing",
        "windows-object-substituted",
        "windows-object-digest-error",
    ]
    for script in ("install-sh", "install-ps1"):
        for category in guard.INSTALLER_RECEIPT_CATEGORIES:
            required_ids.append(f"individual-receipt-removal-{script}-{category}")
    for required in required_ids:
        require(required in ids, f"the installer matrix must cover {required!r}")
    for case in report["cases"]:
        require(case["ok"] is True, str(case))
        require(case["blocked"] == case["expected_blocked"], str(case))
        if case["expected_codes"]:
            require(case["codes"] == case["expected_codes"], str(case))
    attempts = report["publication_attempts"]
    require(attempts, "the installer matrix must capture publication attempts")
    covered = {(item["piece"], item["version"]) for item in attempts}
    require(len(covered) >= 4, f"the publication attempts must cover both scripts at both versions, got {covered}")


def test_sqr74_cold_fetch_cross_check() -> None:
    document = _load(GO_CASES)
    bundle = copy.deepcopy(document["control_bundle"])
    # A binary-upload round: both channel exits are requested and nothing is
    # published yet, so the channel scope of a cold fetch is observable.
    bundle["publication_state"] = {name: {"status": "not-started"} for name in document["public_exits"]}
    bundle["published_exits"] = []
    bundle["requested_exits"] = ["binary-upload-stable", "binary-upload-beta"]
    # This round requests no installer exit, so it may not carry a piece request.
    bundle.pop("requested_installer", None)
    with tempfile.TemporaryDirectory(prefix="sqr74-coldfetch-") as scratch_name:
        scratch = Path(scratch_name)
        objects = scratch / "objects"
        objects.mkdir()
        for record in bundle["platforms"]:
            name = record["object"]["name"]
            path = objects / name
            path.write_bytes(f"sqr74 synthetic {name}".encode("utf-8"))
            if record["platform"] == "windows-amd64":
                (objects / (name + ".exe")).write_bytes(path.read_bytes())
            digest = guard.sha256_file(path)
            record["object"]["sha256"] = digest
            record["approved_sha256"] = digest
            record["object"]["size"] = path.stat().st_size
        for key, filename in (("install_sh", "install.sh"), ("install_ps1", "install.ps1")):
            path = objects / filename
            path.write_bytes(f"# sqr74 {filename}\n".encode("utf-8"))
            digest = guard.sha256_file(path)
            bundle["installer"][key]["sha256"] = digest
            bundle["installer"][key]["approved_sha256"] = digest
            bundle["installer"][key]["approval"]["sha256"] = digest

        # The cold-fetch round must be approved by a manifest that binds exactly
        # the bytes this test fetched, so the replay manifest is rebuilt for it.
        manifest = copy.deepcopy(document["replay_manifest"])
        sizes = {
            (record["platform"], record["channel"]): record["object"]["size"] for record in bundle["platforms"]
        }
        for artifact in manifest["artifacts"]:
            key = (artifact["platform"], artifact["channel"])
            artifact["sha256"] = next(
                record["object"]["sha256"]
                for record in bundle["platforms"]
                if (record["platform"], record["channel"]) == key
            )
            artifact["size"] = sizes[key]
        for filename, key in (("install.sh", "install_sh"), ("install.ps1", "install_ps1")):
            manifest["installers"][filename]["sha256"] = bundle["installer"][key]["sha256"]
        manifest["approval_digest"] = guard.digest_obj(
            {key: value for key, value in manifest.items() if key != "approval_digest"}
        )
        # Nothing is published in this round, so the authoritative controller
        # ledger records no completed publication at all.
        approval = copy.deepcopy(document["replay_controller_approval"])
        approval["manifest_approval_digest"] = manifest["approval_digest"]
        approval["completed_publications"] = []

        bundle_path = scratch / "bundle.json"
        bundle_path.write_text(json.dumps(bundle, sort_keys=True), encoding="utf-8")
        manifest_path = scratch / "manifest.json"
        manifest_path.write_text(json.dumps(manifest, sort_keys=True), encoding="utf-8")
        approval_path = _write_json(scratch / "controller-approval.json", approval)

        baseline: Dict[str, bytes] = {path.name: path.read_bytes() for path in sorted(objects.iterdir())}

        def restore_baseline() -> None:
            """A clean cold-fetch baseline before every independent mutation."""
            for path in list(objects.iterdir()):
                if path.is_symlink() or path.name not in baseline:
                    path.unlink()
            for name, payload in baseline.items():
                (objects / name).write_bytes(payload)

        def run(channel: Optional[str] = "stable") -> Tuple[int, Dict[str, Any]]:
            argv = [
                "--verify-objects",
                "--mode",
                "replay",
                "--bundle",
                str(bundle_path),
                "--approval-manifest",
                str(manifest_path),
                "--controller-approval",
                str(approval_path),
                "--object-dir",
                str(objects),
                "--expect-tag",
                bundle["tag"],
                "--now",
                document["now"],
                "--json",
            ]
            if channel is not None:
                argv += ["--channel", channel]
            completed = _guard(*argv)
            return completed.returncode, json.loads(completed.stdout)

        returncode, report = run()
        require(returncode == 0, str(report["findings"]))
        require(report["ok"] is True, "the happy cold fetch must pass")
        # A stable-only fetch verifies stable bytes only: it may never report or
        # authorize a beta upload, nor any exit whose own evidence it did not
        # verify.
        require(report["verified_channels"] == ["stable"], str(report["verified_channels"]))
        require(report["new_public_uploads"] == ["binary-upload-stable"], str(report["new_public_uploads"]))
        require(report["public_uploads"] == 1, str(report["public_uploads"]))
        require("binary-upload-beta" in report["unverified_exits"], str(report["unverified_exits"]))
        require(report["authorized_public_uploads"] == [], "a replay cold fetch authorizes nothing")
        require(len(report["object_results"]) == 6, str(report["object_results"]))
        passing_digest = report["verdict_digest"]

        # A whole-round fetch verifies both channels and may then report both
        # binary exits.
        restore_baseline()
        returncode, whole = run(channel=None)
        require(returncode == 0, str(whole["findings"]))
        require(whole["verified_channels"] == ["beta", "stable"], str(whole["verified_channels"]))
        require(whole["new_public_uploads"] == ["binary-upload-beta", "binary-upload-stable"], str(whole))
        require(whole["unverified_exits"] == [], str(whole["unverified_exits"]))

        def expect_rejected(codes: Sequence[str], label: str, mutate) -> Dict[str, Any]:
            restore_baseline()
            mutate()
            returncode, report = run()
            require(returncode == 3, f"{label}: expected exit 3, got {returncode}")
            require(report["ok"] is False, f"{label}: ok must be false")
            require(report["public_uploads"] == 0, f"{label}: a failed cold fetch must report zero uploads")
            require(report["new_public_uploads"] == [], f"{label}: a failed cold fetch must release nothing")
            require(report["authorized_public_uploads"] == [], f"{label}: no authorization on failure")
            require(
                report["verdict_digest"] != passing_digest,
                f"{label}: the final digest must bind the observed object results",
            )
            found = sorted({item["code"] for item in report["findings"]})
            require(found == sorted(set(codes)), f"{label}: expected exactly {sorted(set(codes))}, got {found}")
            return report

        expect_rejected(
            ["cold-fetch-digest-mismatch", "cold-fetch-size-mismatch"],
            "tampered object",
            lambda: (objects / "libra-linux-amd64").write_bytes(b"tampered"),
        )
        expect_rejected(
            ["cold-fetch-object-missing"],
            "missing windows twin",
            lambda: (objects / "libra-windows-amd64.exe").unlink(),
        )
        expect_rejected(
            ["windows-object-substituted"],
            "substituted windows twin",
            lambda: (objects / "libra-windows-amd64.exe").write_bytes(b"a different object"),
        )

        # A symlink must never stand in for a regular fetched object.
        def symlink_twin() -> None:
            (objects / "libra-windows-amd64.exe").unlink()
            (objects / "libra-windows-amd64.exe").symlink_to(objects / "libra-linux-arm64")

        expect_rejected(["cold-fetch-object-not-regular"], "symlinked windows twin", symlink_twin)

        # A malformed object record must be reported, never silently skipped.
        restore_baseline()
        broken = copy.deepcopy(bundle)
        broken["platforms"][0]["object"] = "not-an-object"
        broken_path = scratch / "broken.json"
        broken_path.write_text(json.dumps(broken, sort_keys=True), encoding="utf-8")
        broken_completed = _guard(
            "--verify-objects",
            "--mode",
            "replay",
            "--bundle",
            str(broken_path),
            "--approval-manifest",
            str(manifest_path),
            "--controller-approval",
            str(approval_path),
            "--object-dir",
            str(objects),
            "--channel",
            "stable",
            "--now",
            document["now"],
            "--json",
        )
        require(broken_completed.returncode == 3, broken_completed.stdout + broken_completed.stderr)
        broken_report = json.loads(broken_completed.stdout)
        require("cold-fetch-record-malformed" in {item["code"] for item in broken_report["findings"]}, "malformed record expected")
        require(broken_report["public_uploads"] == 0, "a malformed record must zero the uploads")

        missing_dir = _guard(
            "--verify-objects",
            "--mode",
            "replay",
            "--bundle",
            str(bundle_path),
            "--approval-manifest",
            str(manifest_path),
            "--controller-approval",
            str(approval_path),
            "--object-dir",
            str(scratch / "absent"),
            "--now",
            document["now"],
            "--json",
        )
        require(missing_dir.returncode == 4, "a missing object directory is an input error")

def test_sqr74_cdn_gate_harness() -> None:
    harness = HERE / "harness" / "release_cdn_gate.sh"
    text = harness.read_text(encoding="utf-8")
    # The CDN's own dual-name comparison must survive unchanged.
    require('cmp -s "$WORK/libra-windows-amd64" "$WORK/libra-windows-amd64.exe"' in text, "dual-name compare lost")
    # The SQR-74 cold-fetch cross-check must be wired and fail closed.
    require("--verify-objects" in text, "the cold-fetch cross-check must be wired")
    require("SQR74_APPROVAL_BUNDLE" in text, "the bundle input must be named")
    require("--approval-manifest" in text, "the authenticated manifest must be passed explicitly")
    require("--managed-gap" in text, "the authenticated roster must be passed explicitly")
    require("--controller-approval" in text, "the external controller approval must be passed explicitly")
    require("SQR74_CONTROLLER_APPROVAL" in text, "the controller approval input must be named")
    require("SQR74_CONTROLLER_APPROVAL_REF" in text, "the controller approval reference must be attested")
    require("SQR74_CONTROLLER_APPROVAL_DIGEST" in text, "the controller approval digest must be attested")
    require("--mode production" in text, "the harness must run production admission")
    require('|| fail "SQR-74 cold-fetch cross-check rejected $V"' in text, "the harness must fail closed")
    require("--now" not in text, "the harness must never forward a caller-selected production clock")
    require(
        "tests/fixtures/sqr74_managed_gap.json" not in text,
        "the harness must not fall back to the checked-in replay roster",
    )
    completed = subprocess.run(["bash", "-n", str(harness)], capture_output=True, text=True)
    require(completed.returncode == 0, completed.stderr)

    # An isolated channel-mismatch run must be refused before any network access.
    environment = dict(os.environ)
    environment.update(
        {
            "SQR74_CHANNEL": "beta",
            "LIBRA_CDN_BASE": "http://127.0.0.1:1",
            "LIBRA_BIN": "/nonexistent/libra",
        }
    )
    mismatch = subprocess.run(
        ["bash", str(harness), "v1.2.3"], capture_output=True, text=True, env=environment
    )
    require(mismatch.returncode == 2, f"a beta channel selection must exit 2, got {mismatch.returncode}")
    require("SQR74_CHANNEL" in mismatch.stderr, f"the refusal must name the channel, got {mismatch.stderr}")
    require("curl" not in mismatch.stderr, "the refusal must happen before any network access")


def test_sqr74_guard_fails_closed_on_malformed_input() -> None:
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-malformed-") as scratch_name:
        scratch = Path(scratch_name)

        duplicate_keys = scratch / "duplicate.json"
        duplicate_keys.write_text('{"schema": "sqr74-approval-bundle/2", "schema": "x"}', encoding="utf-8")
        completed = _guard("--gate", "--mode", "replay", "--bundle", str(duplicate_keys), "--now", document["now"], "--json")
        require(completed.returncode == 4, completed.stdout + completed.stderr)

        nonfinite = scratch / "nonfinite.json"
        nonfinite.write_text('{"schema": "sqr74-approval-bundle/2", "attempt": NaN}', encoding="utf-8")
        completed = _guard("--gate", "--mode", "replay", "--bundle", str(nonfinite), "--now", document["now"], "--json")
        require(completed.returncode == 4, completed.stdout + completed.stderr)
        require("nonfinite" in completed.stderr, completed.stderr)

        # A numeric literal that overflows the finite float range must never be
        # silently converted into infinity.
        overflow = scratch / "overflow.json"
        overflow.write_text('{"schema": "sqr74-approval-bundle/2", "attempt": 1e999}', encoding="utf-8")
        completed = _guard("--gate", "--mode", "replay", "--bundle", str(overflow), "--now", document["now"], "--json")
        require(completed.returncode == 4, completed.stdout + completed.stderr)
        require("non-finite" in completed.stderr, completed.stderr)

        try:
            guard.canonical({"value": float("inf")})
        except ValueError:
            pass
        else:  # pragma: no cover - canonical serialisation must refuse nonfinite values
            raise AssertionError("canonical serialisation must refuse nonfinite numbers")

        # The handover evidence parser uses the same strict JSON policy, so a
        # duplicated field can never be silently resolved to its last value.
        records, evidence_findings = guard.parse_handover_evidence(
            'SQR74_HANDOVER_EVIDENCE {"kind":"transition","skipped":0,"skipped":1}'
        )
        require(records == [], "a duplicated evidence field must not be accepted")
        require(
            [item["code"] for item in evidence_findings] == ["handover-evidence-malformed"],
            str(evidence_findings),
        )

        wrong_schema = scratch / "wrong.json"
        wrong_schema.write_text(json.dumps({"schema": "something-else/1"}), encoding="utf-8")
        completed = _guard("--gate", "--mode", "replay", "--bundle", str(wrong_schema), "--now", document["now"], "--json")
        require(completed.returncode == 3, completed.stdout + completed.stderr)
        require(json.loads(completed.stdout)["public_uploads"] == 0, "a wrong schema must upload nothing")

        # A list where a scalar is expected must be a structured rejection, never
        # an uncaught TypeError.
        for label, mutate in (
            ("phase", lambda b: b.__setitem__("phase", ["bridge"])),
            ("tag", lambda b: b.__setitem__("tag", ["v0.30.813"])),
            ("permit-exit", lambda b: b["permits"][0].__setitem__("exit", ["binary-upload-stable"])),
            ("handover-kind", lambda b: b["handover"]["receipts"][0].__setitem__("kind", ["transition"])),
            ("managed-host", lambda b: b["managed_gap"]["receipts"][0].__setitem__("host_id", ["host-0001"])),
            ("platform-name", lambda b: b["platforms"][0].__setitem__("platform", ["linux-amd64"])),
        ):
            malformed = copy.deepcopy(document["control_bundle"])
            mutate(malformed)
            returncode, verdict = _gate(malformed, document["now"], scratch)
            require(returncode == 3, f"{label}: expected exit 3, got {returncode}")
            require(verdict["public_uploads"] == 0, f"{label}: must upload nothing")

        missing_bundle = _guard("--gate", "--json")
        require(missing_bundle.returncode == 2, "a missing --bundle is a usage error")

        no_mode = _guard("--json")
        require(no_mode.returncode == 2, "exactly one mode is required")

        unknown_mutation = copy.deepcopy(document["control_bundle"])
        try:
            guard.apply_mutation(unknown_mutation, {"op": "explode", "path": ["tag"]})
        except guard.InputError:
            pass
        else:  # pragma: no cover - the guard must reject unknown mutations
            raise AssertionError("an unknown mutation op must be refused")


def _controller_env(approval: Dict[str, Any], *, digest: Optional[str] = None) -> Dict[str, str]:
    """The protected-environment attestation of one controller approval."""
    return {
        guard.CONTROLLER_ATTESTATION_ENV: approval["verification"]["reference"],
        guard.CONTROLLER_DIGEST_ENV: digest if digest is not None else guard.controller_approval_digest(approval),
    }


def _production_round(
    scratch: Path,
    document: Dict[str, Any],
    *,
    roster_mutate=None,
    bundle_mutate=None,
    approval_mutate=None,
    now: Optional[datetime] = None,
) -> Dict[str, Any]:
    """A fully authorized production round, re-timed against the trusted clock.

    Every timestamp is derived from the *current* UTC instant so the round never
    depends on a fixed calendar date, and the roster is deliberately not
    byte-identical to the checked-in demonstration inventory.  ``now`` may be
    supplied to prove the helper is calendar independent.
    """
    now = now if now is not None else datetime.now(timezone.utc)
    issued = guard.format_utc(now - timedelta(hours=2))
    expires = guard.format_utc(now + timedelta(days=1))
    start = issued
    observed = guard.format_utc(now - timedelta(hours=1))

    manifest = copy.deepcopy(document["replay_manifest"])
    manifest["synthetic"] = False
    manifest["replay_only"] = False
    manifest["issued_at"] = issued
    manifest["expires_at"] = expires
    manifest["release"]["attempt_started_at"] = start
    for entry in manifest["permit_scope"].values():
        entry["expires_at"] = expires

    roster = copy.deepcopy(_load(MANAGED_GAP))
    roster["replay_only"] = False
    if roster_mutate is None:
        # Make the production inventory genuinely distinct from the checked-in
        # demonstration roster.
        roster["roster"][0]["installed_version"] = "0.30.701"
    else:
        roster_mutate(roster)

    manifest["managed_inventory"]["roster_digest"] = guard.roster_digest(roster)
    manifest["managed_inventory"]["expected_host_count"] = len(roster["roster"])
    manifest["approval_digest"] = guard.digest_obj(
        {key: value for key, value in manifest.items() if key != "approval_digest"}
    )

    bundle = copy.deepcopy(document["control_bundle"])
    bundle["attempt_started_at"] = start
    bundle["evidence_valid_until"] = expires
    for record in bundle["platforms"]:
        record["observed_at"] = observed
    for permit in bundle["permits"]:
        permit["expires_at"] = expires
    bundle["handover"]["attempt"] = manifest["release"]["attempt"]
    bundle["handover"]["synthetic"] = False
    for receipt in bundle["handover"]["receipts"]:
        receipt["observed_at"] = observed
        receipt["synthetic"] = False
    for receipt in bundle["managed_gap"]["receipts"]:
        receipt["observed_at"] = observed
        receipt["commitment"]["due_at"] = guard.format_utc(now + timedelta(days=15))
    for name, entry in bundle["publication_state"].items():
        if entry.get("status") == "completed":
            entry["completed_at"] = observed
            entry["attempt"] = manifest["release"]["attempt"]
    # Every installer piece approval and nested GO is re-timed from ``now`` so
    # the positive control never expires on a fixed calendar date.
    installer_expiry = guard.format_utc(now + timedelta(days=1))
    for key in ("install_sh", "install_ps1"):
        approval_entry = bundle["installer"][key]["approval"]
        approval_entry["expires_at"] = installer_expiry
        approval_entry["go"]["expires_at"] = installer_expiry
    if bundle_mutate is not None:
        bundle_mutate(bundle)

    artifacts = {(item["platform"], item["channel"]): item for item in manifest["artifacts"]}
    completed = [
        {
            "exit": "binary-upload-stable",
            "release_tag": manifest["release"]["tag"],
            "tree_sha": manifest["release"]["tree_sha"],
            "attempt": manifest["release"]["attempt"],
            "artifact_digest": artifacts[("linux-amd64", "stable")]["sha256"],
            "completed_at": observed,
        },
        {
            "exit": "binary-upload-beta",
            "release_tag": manifest["release"]["tag"],
            "tree_sha": manifest["release"]["tree_sha"],
            "attempt": manifest["release"]["attempt"],
            "artifact_digest": artifacts[("linux-amd64", "beta")]["sha256"],
            "completed_at": observed,
        },
    ]
    qualifications = [
        {
            "scope": guard.scope_key(guard.ENABLED_PHASE, channel, platform),
            "release_tag": manifest["release"]["tag"],
            "tree_sha": manifest["release"]["tree_sha"],
            "attempt": manifest["release"]["attempt"],
            "evidence_digest": guard.digest_obj({"scope": guard.scope_key(guard.ENABLED_PHASE, channel, platform)}),
            "qualified_at": observed,
        }
        for channel in guard.CHANNELS
        for platform in guard.PLATFORMS
    ]
    approval = {
        "schema": guard.SCHEMA_CONTROLLER_APPROVAL,
        "synthetic": False,
        "controller": guard.CONTROLLER_ID,
        "controller_key_id": guard.CONTROLLER_KEY_IDS[0],
        "policy_generation": guard.POLICY_GENERATION,
        "approval_id": "sqr74-controller-approval-1",
        "attempt": manifest["release"]["attempt"],
        "attempt_started_at": start,
        "issued_at": issued,
        "expires_at": expires,
        "manifest_approval_digest": manifest["approval_digest"],
        "roster_digest": guard.roster_digest(roster),
        "expected_host_count": len(roster["roster"]),
        "verification": {
            "method": "external-controller-signature",
            "reference": "sqr74-protected-reference-1",
            "verified_at": issued,
            "attested_by": "sqr74-release-environment",
        },
        "completed_publications": completed,
        "profile_qualifications": qualifications,
        "approved_profile_closures": {},
        # The accepted handover execution evidence is bound by the controller,
        # never asserted by the candidate.
        "handover_receipt_set_digest": guard.handover_receipt_set_digest(bundle["handover"]["receipts"]),
        # Per-piece installer GO decisions are controller-owned.
        "installer_go_decisions": {
            filename: {
                "piece": filename,
                "version": manifest["release"]["tag"],
                "artifact_digest": manifest["installers"][filename]["sha256"],
                "permit_id": manifest["permit_scope"]["installer-upload"]["permit_id"],
                "approval_id": bundle["installer"][key]["approval"]["approval_id"],
                "attempt": manifest["release"]["attempt"],
                "expires_at": bundle["installer"][key]["approval"]["expires_at"],
                "withdrawn": bundle["installer"][key]["approval"]["withdrawn"],
                "receipt_categories": list(bundle["installer"][key]["approval"]["receipt_categories"]),
            }
            for key, filename in guard.INSTALLER_PIECES.items()
        },
    }
    if approval_mutate is not None:
        approval_mutate(approval)

    return {
        "manifest": manifest,
        "roster": roster,
        "bundle": bundle,
        "approval": approval,
        "manifest_path": _write_json(scratch / "manifest.json", manifest),
        "roster_path": _write_json(scratch / "roster.json", roster),
        "bundle_path": _write_json(scratch / "bundle.json", bundle),
        "approval_path": _write_json(scratch / "controller-approval.json", approval),
        "env": _controller_env(approval),
    }


def test_sqr74_production_requires_authenticated_inputs() -> None:
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-production-") as scratch_name:
        scratch = Path(scratch_name)

        # 1. production admission without a controller manifest is an input error.
        bare_bundle = _write_json(scratch / "bare-bundle.json", document["control_bundle"])
        absent = _guard("--gate", "--mode", "production", "--bundle", str(bare_bundle), "--json")
        require(absent.returncode == 4, absent.stdout + absent.stderr)
        require("approval-manifest" in absent.stderr, absent.stderr)

        # 2. the checked-in replay fixtures are refused as production inputs.
        fixture = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(bare_bundle),
            "--approval-manifest",
            str(GO_CASES),
            "--managed-gap",
            str(MANAGED_GAP),
            "--json",
        )
        require(fixture.returncode == 4, fixture.stdout + fixture.stderr)
        require("replay fixture" in fixture.stderr, fixture.stderr)

        # 3. a *relocated* sample manifest and roster are refused by content,
        #    even when an attested controller approval binds exactly them.
        relocated_manifest_doc = copy.deepcopy(document["replay_manifest"])
        relocated_roster_doc = copy.deepcopy(_load(MANAGED_GAP))
        relocated_manifest = _write_json(scratch / "relocated-manifest.json", relocated_manifest_doc)
        relocated_roster = _write_json(scratch / "relocated-roster.json", relocated_roster_doc)
        relocated_approval_doc = copy.deepcopy(document["replay_controller_approval"])
        relocated_approval = _write_json(scratch / "relocated-approval.json", relocated_approval_doc)
        relocated = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(bare_bundle),
            "--approval-manifest",
            str(relocated_manifest),
            "--managed-gap",
            str(relocated_roster),
            "--controller-approval",
            str(relocated_approval),
            "--json",
            env=_controller_env(relocated_approval_doc),
        )
        require(relocated.returncode == 3, relocated.stdout + relocated.stderr)
        codes = {item["code"] for item in json.loads(relocated.stdout)["findings"]}
        require("approval-manifest-replay-sample" in codes, f"expected a replay-sample refusal, got {sorted(codes)}")
        require("managed-roster-replay-sample" in codes, f"expected a replay-sample refusal, got {sorted(codes)}")
        require("managed-roster-checked-in-sample" in codes, f"the demonstration inventory must be refused, got {sorted(codes)}")

        # 4. production admission refuses a caller-selected clock outright.
        clock = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(bare_bundle),
            "--approval-manifest",
            str(relocated_manifest),
            "--managed-gap",
            str(relocated_roster),
            "--now",
            document["now"],
            "--json",
        )
        require(clock.returncode == 4, clock.stdout + clock.stderr)
        require("--now" in clock.stderr, clock.stderr)

        base = _production_round(scratch, document)

        def run(
            inputs: Dict[str, Any],
            *,
            env: Optional[Dict[str, str]] = None,
            bundle_path: Optional[Path] = None,
            controller_approval: Optional[Path] = None,
        ) -> Tuple[int, Dict[str, Any]]:
            completed = _guard(
                "--gate",
                "--mode",
                "production",
                "--bundle",
                str(bundle_path or base["bundle_path"]),
                "--approval-manifest",
                str(inputs["manifest_path"]),
                "--managed-gap",
                str(inputs["roster_path"]),
                "--controller-approval",
                str(controller_approval or inputs["approval_path"]),
                "--json",
                env=env if env is not None else base["env"],
            )
            require(completed.returncode in (0, 3, 4), completed.stdout + completed.stderr)
            require("Traceback" not in completed.stderr, completed.stderr)
            if completed.returncode == 4:
                return completed.returncode, {"stderr": completed.stderr, "findings": [], "production_authorized": False}
            return completed.returncode, json.loads(completed.stdout)

        # 5. the baseline round -- every input authenticated and digest-pinned --
        #    authorizes the requested uploads.
        returncode, verdict = run(base)
        require(returncode == 0, str(verdict["findings"]))
        require(verdict["production_authorized"] is True, str(verdict["findings"]))
        require(sorted(verdict["authorized_public_uploads"]) == ["homebrew-tap", "installer-upload"], str(verdict))
        piece = verdict["authorized_installer_piece"]
        require(piece["piece"] == "install.sh", str(piece))
        require(piece["artifact_digest"] == base["manifest"]["installers"]["install.sh"]["sha256"], str(piece))

        # 6. production admission without the controller approval is an input error.
        without_approval = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(base["bundle_path"]),
            "--approval-manifest",
            str(base["manifest_path"]),
            "--managed-gap",
            str(base["roster_path"]),
            "--json",
        )
        require(without_approval.returncode == 4, without_approval.stdout + without_approval.stderr)
        require("--controller-approval" in without_approval.stderr, without_approval.stderr)

        # 7. the protected environment must supply BOTH the reference and the
        #    canonical digest; either one alone fails closed.
        for label, env, expected in (
            ("no-ref", {guard.CONTROLLER_DIGEST_ENV: base["env"][guard.CONTROLLER_DIGEST_ENV]}, "controller-approval-not-attested"),
            ("no-digest", {guard.CONTROLLER_ATTESTATION_ENV: base["env"][guard.CONTROLLER_ATTESTATION_ENV]}, "controller-approval-digest-missing"),
            ("malformed-digest", {**base["env"], guard.CONTROLLER_DIGEST_ENV: "NOT-A-DIGEST"}, "controller-approval-digest-malformed"),
            ("wrong-digest", {**base["env"], guard.CONTROLLER_DIGEST_ENV: "0" * 64}, "controller-approval-digest-mismatch"),
        ):
            returncode, payload = run(base, env=env)
            require(returncode == 3, f"{label}: {payload['findings']}")
            found = {item["code"] for item in payload["findings"]}
            require(expected in found, f"{label}: expected {expected}, got {sorted(found)}")
            require(payload["production_authorized"] is False, f"{label}: nothing may be authorized")

        # 8. re-serialising the approval under an unchanged reference is refused:
        #    the external digest binds the approval's contents.
        def retarget(approval: Dict[str, Any]) -> None:
            approval["approval_id"] = "sqr74-controller-approval-2"

        tampered_approval = copy.deepcopy(base["approval"])
        retarget(tampered_approval)
        tampered_approval_path = _write_json(scratch / "tampered-approval.json", tampered_approval)
        returncode, payload = run(base, controller_approval=tampered_approval_path)
        require(returncode == 3, str(payload["findings"]))
        require(
            "controller-approval-digest-mismatch" in {item["code"] for item in payload["findings"]},
            str(payload["findings"]),
        )
        require(payload["production_authorized"] is False, "a re-serialised approval authorizes nothing")

        # 9. replacing the inventory and recomputing every submitted binding
        #    under an unchanged reference is still refused.
        def swap_inventory(roster: Dict[str, Any]) -> None:
            for host in roster["roster"]:
                host["strategy_generation"] = "sqr74-lock-9"

        def swap_bundle(bundle: Dict[str, Any]) -> None:
            for receipt in bundle["managed_gap"]["receipts"]:
                receipt["strategy_generation"] = "sqr74-lock-9"

        swapped = _production_round(scratch, document, roster_mutate=swap_inventory, bundle_mutate=swap_bundle)
        returncode, payload = run(swapped)
        require(returncode == 3, str(payload["findings"]))
        found = {item["code"] for item in payload["findings"]}
        require("controller-approval-digest-mismatch" in found, str(sorted(found)))
        require(payload["production_authorized"] is False, "a substituted inventory authorizes nothing")

        # 10. relabelling the checked-in demonstration inventory (replay markers
        #     stripped, every submitted digest recomputed) never qualifies.
        def strip_markers(roster: Dict[str, Any]) -> None:
            roster["replay_only"] = False

        relabelled = _production_round(scratch, document, roster_mutate=strip_markers)
        returncode, payload = run(relabelled)
        require(returncode == 3, str(payload["findings"]))
        found = {item["code"] for item in payload["findings"]}
        require("managed-roster-checked-in-sample" in found, str(sorted(found)))
        require(payload["production_authorized"] is False, "a relabelled demonstration inventory authorizes nothing")

        # 11. an emptied inventory is refused without a controller-pinned policy,
        #     and a manifest-local policy override is refused outright.
        def empty_roster(roster: Dict[str, Any]) -> None:
            roster["roster"] = []

        def drop_receipts(bundle: Dict[str, Any]) -> None:
            bundle["managed_gap"]["receipts"] = []

        emptied = _production_round(scratch, document, roster_mutate=empty_roster, bundle_mutate=drop_receipts)
        returncode, payload = run(emptied)
        require(returncode == 3, str(payload["findings"]))
        found = {item["code"] for item in payload["findings"]}
        require("managed-roster-empty" in found, str(sorted(found)))
        require(payload["production_authorized"] is False, "an unauthorised empty inventory authorizes nothing")

        def manifest_local_policy(manifest: Dict[str, Any]) -> None:
            manifest["managed_inventory"]["empty_inventory_policy"] = {
                "authorized": True,
                "authorizer": "sqr74-release-controller",
                "reason": "no managed host is in scope for this release",
                "policy_generation": guard.POLICY_GENERATION,
                "inventory_id": manifest["managed_inventory"]["inventory_id"],
                "roster_generation": manifest["managed_inventory"]["roster_generation"],
                "expires_at": manifest["expires_at"],
            }

        override_manifest = copy.deepcopy(emptied["manifest"])
        manifest_local_policy(override_manifest)
        override_manifest["approval_digest"] = guard.digest_obj(
            {key: value for key, value in override_manifest.items() if key != "approval_digest"}
        )
        override_approval = copy.deepcopy(emptied["approval"])
        override_approval["manifest_approval_digest"] = override_manifest["approval_digest"]
        override = {
            "manifest": override_manifest,
            "roster": emptied["roster"],
            "approval": override_approval,
            "manifest_path": _write_json(scratch / "override-manifest.json", override_manifest),
            "roster_path": emptied["roster_path"],
            "approval_path": _write_json(scratch / "override-approval.json", override_approval),
        }
        returncode, payload = run(override, env=_controller_env(override_approval))
        require(returncode == 3, str(payload["findings"]))
        found = {item["code"] for item in payload["findings"]}
        require("managed-empty-inventory-policy-unbound" in found, str(sorted(found)))
        require("managed-roster-empty" in found, str(sorted(found)))
        require(payload["production_authorized"] is False, "a manifest-local override authorizes nothing")

        # 12. only a digest-pinned controller policy authorises a zero-host
        #     inventory.
        def controller_policy(approval: Dict[str, Any]) -> None:
            approval["empty_inventory_policy"] = {
                "authorized": True,
                "authorizer": "sqr74-release-controller",
                "reason": "no managed host is in scope for this release",
                "policy_generation": guard.POLICY_GENERATION,
                "inventory_id": emptied["manifest"]["managed_inventory"]["inventory_id"],
                "roster_generation": emptied["manifest"]["managed_inventory"]["roster_generation"],
                "expires_at": emptied["manifest"]["expires_at"],
            }

        pinned = _production_round(
            scratch, document, roster_mutate=empty_roster, bundle_mutate=drop_receipts, approval_mutate=controller_policy
        )
        returncode, payload = run(pinned, env=_controller_env(pinned["approval"]))
        require(returncode == 0, str(payload["findings"]))
        require(payload["production_authorized"] is True, "a digest-pinned empty-inventory policy authorizes the round")

        # 13. an approval that does not bind this manifest, roster or denominator
        #     is refused even when the protected environment attests it.
        for label, override, expected in (
            ("forged-manifest", {"manifest_approval_digest": "a" * 64}, "controller-approval-manifest-unbound"),
            ("roster-digest", {"roster_digest": "b" * 64}, "controller-approval-roster-unbound"),
            ("host-count", {"expected_host_count": 3}, "controller-approval-host-count-mismatch"),
        ):
            drifted = copy.deepcopy(base["approval"])
            drifted.update(override)
            drifted_path = _write_json(scratch / f"drifted-{label}.json", drifted)
            returncode, payload = run(base, controller_approval=drifted_path)
            require(returncode == 3, str(payload["findings"]))
            found = {item["code"] for item in payload["findings"]}
            require(expected in found, f"{label}: expected {expected}, got {sorted(found)}")

        # 14. a tampered manifest body breaks its own approval digest.
        tampered_manifest = copy.deepcopy(base["manifest"])
        tampered_manifest["artifacts"][0]["sha256"] = "c" * 64
        tampered_inputs = dict(base)
        tampered_inputs["manifest_path"] = _write_json(scratch / "tampered-manifest.json", tampered_manifest)
        returncode, payload = run(tampered_inputs)
        require(returncode == 3, str(payload["findings"]))
        require(
            "approval-manifest-digest-mismatch" in {item["code"] for item in payload["findings"]},
            "a tampered manifest body must be refused",
        )

        # 15. candidate assertions never establish completion: with an empty
        #     controller ledger the downstream uploads are rejected.
        def clear_ledger(approval: Dict[str, Any]) -> None:
            approval["completed_publications"] = []

        candidate_only = _production_round(scratch, document, approval_mutate=clear_ledger)
        returncode, payload = run(candidate_only, env=_controller_env(candidate_only["approval"]))
        require(returncode == 3, str(payload["findings"]))
        found = {item["code"] for item in payload["findings"]}
        require("publication-state-unverified" in found, str(sorted(found)))
        require("release-ordering" in found, str(sorted(found)))
        require(payload["authorized_public_uploads"] == [], "a candidate-only ledger authorizes nothing")

        # 16. a receipt without an explicit synthetic classification is malformed.
        def drop_synthetic(bundle: Dict[str, Any]) -> None:
            for receipt in bundle["handover"]["receipts"]:
                del receipt["synthetic"]

        unclassified = _production_round(scratch, document, bundle_mutate=drop_synthetic)
        returncode, payload = run(unclassified, env=_controller_env(unclassified["approval"]))
        require(returncode == 3, str(payload["findings"]))
        require(
            "handover-receipt-malformed" in {item["code"] for item in payload["findings"]},
            str(payload["findings"]),
        )

        # 17. public admission requires a digest-pinned profile-qualification
        #     prerequisite receipt for every requested release scope.
        def clear_qualifications(approval: Dict[str, Any]) -> None:
            approval["profile_qualifications"] = []

        unqualified = _production_round(scratch, document, approval_mutate=clear_qualifications)
        returncode, payload = run(unqualified, env=_controller_env(unqualified["approval"]))
        require(returncode == 3, str(payload["findings"]))
        require(
            "profile-qualification-missing" in {item["code"] for item in payload["findings"]},
            str(payload["findings"]),
        )

        # 18. the trusted production clock enforces both sides of the validity
        #     interval: an expired manifest and a future-issued manifest are both
        #     refused, with no caller-selected instant available to hide it.
        for label, mutate, expected in (
            ("expired", "expired", "approval-manifest-expired"),
            ("future-issued", "future", "approval-manifest-not-yet-valid"),
        ):
            now = datetime.now(timezone.utc)
            retimed = _production_round(scratch, document)
            manifest = retimed["manifest"]
            approval = retimed["approval"]
            bundle = retimed["bundle"]
            if mutate == "expired":
                issued_at = guard.format_utc(now - timedelta(days=30))
                expires_at = guard.format_utc(now - timedelta(days=29))
                started_at = guard.format_utc(now - timedelta(days=30))
            else:
                issued_at = guard.format_utc(now + timedelta(days=30))
                expires_at = guard.format_utc(now + timedelta(days=31))
                started_at = guard.format_utc(now + timedelta(days=30))
            manifest["issued_at"] = issued_at
            manifest["expires_at"] = expires_at
            manifest["release"]["attempt_started_at"] = started_at
            for entry in manifest["permit_scope"].values():
                entry["expires_at"] = expires_at
            manifest["approval_digest"] = guard.digest_obj(
                {key: value for key, value in manifest.items() if key != "approval_digest"}
            )
            approval["issued_at"] = issued_at
            approval["expires_at"] = expires_at
            approval["attempt_started_at"] = started_at
            approval["verification"]["verified_at"] = issued_at
            approval["manifest_approval_digest"] = manifest["approval_digest"]
            bundle["attempt_started_at"] = started_at
            bundle["evidence_valid_until"] = expires_at
            for permit in bundle["permits"]:
                permit["expires_at"] = expires_at
            inputs = {
                "manifest": manifest,
                "roster": retimed["roster"],
                "approval": approval,
                "manifest_path": _write_json(scratch / f"{label}-manifest.json", manifest),
                "roster_path": retimed["roster_path"],
                "approval_path": _write_json(scratch / f"{label}-approval.json", approval),
            }
            returncode, payload = run(
                inputs,
                env=_controller_env(approval),
                bundle_path=_write_json(scratch / f"{label}-bundle.json", bundle),
            )
            require(returncode == 3, str(payload["findings"]))
            found = {item["code"] for item in payload["findings"]}
            require(expected in found, f"{label}: expected {expected}, got {sorted(found)}")
            require(payload["production_authorized"] is False, f"{label}: nothing may be authorized")

        # 19. the controller approval reference may never be the candidate's own
        #     bundle, manifest or roster.
        same_file = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(base["bundle_path"]),
            "--approval-manifest",
            str(base["manifest_path"]),
            "--managed-gap",
            str(base["roster_path"]),
            "--controller-approval",
            str(base["manifest_path"]),
            "--json",
        )
        require(same_file.returncode == 4, same_file.stdout + same_file.stderr)
        require("independent input" in same_file.stderr, same_file.stderr)


def _observed_build_identity() -> Dict[str, Any]:
    cargo_text = guard.read_text(REPO_ROOT / "Cargo.toml")
    version = guard.cargo_package_version(cargo_text)
    lock = REPO_ROOT / "Cargo.lock"
    observed: Dict[str, Any] = {
        "artifact_version": f"v{version}",
        "lock_sha256": guard.sha256_file(lock),
        "lock_packages": guard.cargo_lock_packages(guard.read_text(lock)),
    }
    observed["closure_sample"] = f"libra@{version}"
    return observed


def test_sqr74_profile_evidence_scope_is_independent() -> None:
    """The required scope, the approved closure and the release approval are independent inputs.

    Every positive evaluation runs in explicit ``--mode replay`` at the same
    fixed instant the fixture evidence was built at, so the suite never starts
    failing on a fixed calendar date.
    """
    observed = _observed_build_identity()
    document = _load(GO_CASES)
    fixed_now = "2026-12-30T12:00:00Z"
    now = guard.parse_utc(fixed_now)
    scope = (guard.ENABLED_PHASE, "stable", "linux-amd64")
    key = guard.scope_key(*scope)
    approved = guard.synthetic_approved_closure(observed)

    # The authoritative release identity is the supplied manifest's own; it must
    # name the version this repository actually builds.
    manifest = copy.deepcopy(document["replay_manifest"])
    manifest["release"]["tag"] = observed["artifact_version"]
    manifest["approval_digest"] = guard.digest_obj(
        {name: value for name, value in manifest.items() if name != "approval_digest"}
    )
    tree_sha = manifest["release"]["tree_sha"]

    def evidence(**mutations: Any) -> Dict[str, Any]:
        doc = guard.synthetic_profile_evidence(
            phase=scope[0],
            channel=scope[1],
            platform=scope[2],
            observed=observed,
            now=now,
            tree_sha=tree_sha,
            manifest_approval_digest=manifest["approval_digest"],
        )
        doc["synthetic"] = False
        for path, value in mutations.items():
            node = doc
            parts = path.split(".")
            for part in parts[:-1]:
                node = node[part]
            node[parts[-1]] = value
        return doc

    with tempfile.TemporaryDirectory(prefix="sqr74-profile-") as scratch_name:
        scratch = Path(scratch_name)
        manifest_path = _write_json(scratch / "manifest.json", manifest)
        approval = copy.deepcopy(document["replay_controller_approval"])
        approval["manifest_approval_digest"] = manifest["approval_digest"]
        approval["approved_profile_closures"] = {
            key: {"closure": list(approved), "closure_digest": guard.digest_obj(sorted(approved))}
        }
        approval_path = _write_json(scratch / "controller-approval.json", approval)
        closure_path = _write_json(
            scratch / "approved-closure.json",
            {
                "schema": guard.SCHEMA_APPROVED_CLOSURE,
                "scopes": {key: list(approved)},
                "digests": {key: guard.digest_obj(sorted(approved))},
            },
        )

        def run(
            doc: Dict[str, Any],
            *extra: str,
            scope_argument: str = key,
            closure: Optional[Path] = closure_path,
            controller: Optional[Path] = approval_path,
            manifest_file: Optional[Path] = manifest_path,
            now_argument: Optional[str] = fixed_now,
            mode: str = "replay",
        ):
            path = _write_json(scratch / "evidence.json", doc)
            argv = [
                "--release-profiles",
                "--mode",
                mode,
                "--profile-evidence",
                str(path),
                "--profile-scope",
                scope_argument,
                "--json",
            ]
            if now_argument is not None:
                argv += ["--now", now_argument]
            if closure is not None:
                argv += ["--approved-closure", str(closure)]
            if controller is not None:
                argv += ["--controller-approval", str(controller)]
            if manifest_file is not None:
                argv += ["--approval-manifest", str(manifest_file)]
            argv += list(extra)
            completed = _guard(*argv)
            if completed.returncode == 4:
                return completed.returncode, [], {"stderr": completed.stderr}
            report = json.loads(completed.stdout)
            return completed.returncode, sorted({item["code"] for item in report["findings"]}), report

        returncode, codes, report = run(evidence())
        require(returncode == 0, f"a correctly scoped, fully bound evidence document must be accepted: {codes}")
        require(report["profile_evidence"]["scopes"][key] == "accepted", str(report["profile_evidence"]))

        # The required scope is selected by the caller, never by the document.
        returncode, codes, _ = run(evidence(), scope_argument="bridge/nightly/linux-amd64")
        require(returncode == 3, "an unknown required scope must be refused")
        require("profile-scope-unknown" in codes, str(codes))

        returncode, codes, _ = run(evidence(), scope_argument=guard.scope_key(guard.ENABLED_PHASE, "beta", "linux-amd64"))
        require(returncode == 3, "evidence for another scope must not satisfy this scope")
        require("profile-evidence-scope-unknown" in codes, str(codes))

        returncode, codes, _ = run(evidence(channel="nightly"))
        require(returncode == 3, "an unknown channel must be refused")
        require("profile-evidence-scope-unknown" in codes, str(codes))

        # A root-only closure is a subset of Cargo.lock, never the approved closure.
        returncode, codes, _ = run(evidence(**{"dependency_closure.packages": [observed["closure_sample"]]}))
        require(returncode == 3, "a root-only dependency closure must be refused")
        require("profile-dependency-closure-not-exact" in codes, str(codes))

        # The build identity must bind the release approval and the supplied
        # manifest's authoritative tree.
        returncode, codes, _ = run(evidence(**{"release_approval.tree_sha": "1" * 40}))
        require(returncode == 3, "an unbound build identity must be refused")
        require("profile-build-identity-unbound" in codes, str(codes))

        returncode, codes, _ = run(evidence(**{"build_identity.tree_sha": "0" * 40}))
        require(returncode == 3, "a build revision different from the approved tree must be refused")
        require("profile-build-identity-unbound" in codes, str(codes))

        # A release approval naming a different tree than the supplied manifest
        # is refused: the manifest owns the authoritative release identity.
        returncode, codes, _ = run(
            evidence(
                **{
                    "release_approval.tree_sha": "0" * 40,
                    "build_identity.tree_sha": "0" * 40,
                    "build_identity.git_sha": "0" * 40,
                }
            )
        )
        require(returncode == 3, "a mismatched release tree must be refused")
        require("profile-release-approval-unbound" in codes, str(codes))

        # Strict mode needs the controller approval that binds the closure.
        returncode, codes, _ = run(evidence(), "--require-profile-evidence", controller=None)
        require(returncode == 3, "strict evidence mode without the controller approval must fail closed")
        require("profile-controller-approval-missing" in codes, str(codes))

        # A separately supplied closure document that is not bound to the
        # digest-pinned controller approval is refused.
        unbound = _write_json(
            scratch / "unbound-closure.json",
            {
                "schema": guard.SCHEMA_APPROVED_CLOSURE,
                "scopes": {key: list(approved)},
                "digests": {key: "0" * 64},
            },
        )
        returncode, codes, _ = run(evidence(), closure=unbound)
        require(returncode == 3, "an unbound approved-closure document must be refused")
        require("profile-approved-closure-unbound" in codes, str(codes))

        # The stage approval really expires: an intentional expiration case.
        returncode, codes, _ = run(evidence(), now_argument="2027-01-07T00:00:00Z")
        require(returncode == 3, "an expired stage approval must be refused")
        require("profile-stage-approval-expired" in codes, str(codes))

        # Production strict evidence refuses a caller-selected clock outright.
        production_evidence = _write_json(scratch / "prod-evidence.json", evidence())
        completed = _guard(
            "--release-profiles",
            "--mode",
            "production",
            "--require-profile-evidence",
            "--profile-evidence",
            str(production_evidence),
            "--profile-scope",
            key,
            "--approval-manifest",
            str(manifest_path),
            "--controller-approval",
            str(approval_path),
            "--now",
            fixed_now,
            "--json",
        )
        require(completed.returncode == 4, completed.stdout + completed.stderr)
        require("--now" in completed.stderr, completed.stderr)

        # Production strict evidence validates the manifest and the controller
        # approval in full, and requires the external canonical digest binding.
        undigested = _guard(
            "--release-profiles",
            "--mode",
            "production",
            "--require-profile-evidence",
            "--profile-evidence",
            str(production_evidence),
            "--profile-scope",
            key,
            "--approval-manifest",
            str(manifest_path),
            "--controller-approval",
            str(approval_path),
            "--json",
        )
        require(undigested.returncode == 3, undigested.stdout + undigested.stderr)
        undigested_codes = {item["code"] for item in json.loads(undigested.stdout)["findings"]}
        require("controller-approval-digest-missing" in undigested_codes, sorted(undigested_codes))


def test_sqr74_installer_authorization_is_piece_specific() -> None:
    """The verdict names the eligible installer piece; the next piece needs another decision."""
    document = _load(GO_CASES)
    manifest = document["replay_manifest"]
    with tempfile.TemporaryDirectory(prefix="sqr74-piece-") as scratch_name:
        scratch = Path(scratch_name)
        approval_path = _write_json(
            scratch / "controller-approval.json", copy.deepcopy(document["replay_controller_approval"])
        )

        def round_for(piece: str, *, controller_mutate=None) -> Tuple[int, Dict[str, Any]]:
            bundle = copy.deepcopy(document["control_bundle"])
            bundle["requested_installer"] = {
                "piece": piece,
                "version": manifest["release"]["tag"],
                "artifact_digest": manifest["installers"][piece]["sha256"],
            }
            approval = copy.deepcopy(document["replay_controller_approval"])
            if controller_mutate is not None:
                controller_mutate(approval)
            # The candidate's own list must never contradict the controller ledger.
            bundle["installer"]["published_pieces"] = sorted(
                record.get("piece")
                for record in approval["completed_publications"]
                if record.get("exit") == "installer-upload"
            )
            path = _write_json(scratch / f"{piece}-approval.json", approval)
            return _gate(
                bundle,
                document["now"],
                scratch,
                controller_approval=path,
            )

        returncode, shell = round_for("install.sh")
        require(returncode == 0, str(shell["findings"]))
        returncode, powershell = round_for("install.ps1")
        require(returncode == 0, str(powershell["findings"]))

        shell_piece = shell["authorized_installer_piece"]
        powershell_piece = powershell["authorized_installer_piece"]
        require(shell_piece["piece"] == "install.sh", str(shell_piece))
        require(powershell_piece["piece"] == "install.ps1", str(powershell_piece))
        require(
            shell_piece["artifact_digest"] == manifest["installers"]["install.sh"]["sha256"],
            str(shell_piece),
        )
        require(
            powershell_piece["artifact_digest"] == manifest["installers"]["install.ps1"]["sha256"],
            str(powershell_piece),
        )
        require(shell_piece != powershell_piece, "the two pieces must produce distinct authorization payloads")
        require(
            shell["verdict_digest"] != powershell["verdict_digest"],
            "the authorized piece must be bound into the canonical verdict digest",
        )

        # Requesting an already-published piece fails closed.
        def publish_shell(approval: Dict[str, Any]) -> None:
            approval["completed_publications"].append(
                {
                    "exit": "installer-upload",
                    "piece": "install.sh",
                    "release_tag": manifest["release"]["tag"],
                    "tree_sha": manifest["release"]["tree_sha"],
                    "attempt": manifest["release"]["attempt"],
                    "artifact_digest": manifest["installers"]["install.sh"]["sha256"],
                    "completed_at": "2026-12-30T06:00:00Z",
                }
            )

        returncode, republished = round_for("install.sh", controller_mutate=publish_shell)
        require(returncode == 3, str(republished["findings"]))
        found = {item["code"] for item in republished["findings"]}
        require("piece-already-published" in found, str(sorted(found)))
        require(republished["authorized_installer_piece"] is None, "a refused round authorizes no piece")
        require(republished["authorized_public_uploads"] == [], "a refused round authorizes nothing")

        # The other piece is still eligible and needs its own decision.
        returncode, still_pending = round_for("install.ps1", controller_mutate=publish_shell)
        require(returncode == 0, str(still_pending["findings"]))
        require(still_pending["authorized_installer_piece"]["piece"] == "install.ps1", str(still_pending))


def _isolated_round(scratch: Path, document: Dict[str, Any], label: str, **kwargs: Any) -> Dict[str, Any]:
    """A production round written into its own subdirectory so paths never collide."""
    sub = scratch / label
    sub.mkdir(parents=True, exist_ok=True)
    return _production_round(sub, document, **kwargs)


def _production_gate(scratch: Path, base: Dict[str, Any], bundle: Dict[str, Any], label: str) -> Tuple[int, List[str]]:
    path = _write_json(scratch / f"{label}-bundle.json", bundle)
    completed = _guard(
        "--gate",
        "--mode",
        "production",
        "--bundle",
        str(path),
        "--approval-manifest",
        str(base["manifest_path"]),
        "--managed-gap",
        str(base["roster_path"]),
        "--controller-approval",
        str(base["approval_path"]),
        "--json",
        env=base["env"],
    )
    require(completed.returncode in (0, 3), completed.stdout + completed.stderr)
    require("Traceback" not in completed.stderr, completed.stderr)
    return completed.returncode, sorted({item["code"] for item in json.loads(completed.stdout)["findings"]})


def _standalone_receipts(
    scratch: Path, base: Dict[str, Any], doc: Dict[str, Any], label: str
) -> Tuple[int, List[str]]:
    path = _write_json(scratch / f"{label}-receipts.json", doc)
    completed = _guard(
        "--check-handover-receipts",
        str(path),
        "--mode",
        "production",
        "--approval-manifest",
        str(base["manifest_path"]),
        "--controller-approval",
        str(base["approval_path"]),
        "--attempt",
        str(base["manifest"]["release"]["attempt"]),
        "--json",
        env=base["env"],
    )
    require(completed.returncode in (0, 3), completed.stdout + completed.stderr)
    require("Traceback" not in completed.stderr, completed.stderr)
    return completed.returncode, sorted({item["code"] for item in json.loads(completed.stdout)["findings"]})


def test_sqr74_receipt_set_provenance_is_controller_bound() -> None:
    """P1-03: the receipt-set classification and the execution evidence are controller-bound."""
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-receipt-set-") as scratch_name:
        scratch = Path(scratch_name)
        base = _isolated_round(scratch, document, "base")

        returncode, codes = _production_gate(scratch, base, base["bundle"], "baseline")
        require(returncode == 0, f"the baseline production round must be authorized: {codes}")

        # A contradictory top-level classification is refused even though every
        # individual receipt stays nonsynthetic.
        contradictory = copy.deepcopy(base["bundle"])
        contradictory["handover"]["synthetic"] = True
        returncode, codes = _production_gate(scratch, base, contradictory, "contradictory")
        require(returncode == 3, f"a contradictory receipt-set classification must be refused: {codes}")
        require("handover-receipt-set-classification-contradictory" in codes, str(codes))
        require("handover-synthetic-receipt-set" in codes, str(codes))

        # Altered execution evidence under an unchanged controller approval.
        altered = copy.deepcopy(base["bundle"])
        for receipt in altered["handover"]["receipts"]:
            receipt["observed_at"] = guard.format_utc(
                guard.parse_utc(receipt["observed_at"]) - timedelta(minutes=1)
            )
        returncode, codes = _production_gate(scratch, base, altered, "altered")
        require(returncode == 3, f"altered execution evidence must be refused: {codes}")
        require("handover-receipt-set-digest-mismatch" in codes, str(codes))

        # The standalone revalidation path reports the identical refusals.
        doc = {
            "schema": guard.SCHEMA_HANDOVER_RECEIPTS,
            "cf_sha": base["bundle"]["handover"]["cf_sha"],
            "attempt": base["bundle"]["handover"]["attempt"],
            "synthetic": False,
            "receipts": copy.deepcopy(base["bundle"]["handover"]["receipts"]),
        }
        returncode, codes = _standalone_receipts(scratch, base, doc, "baseline")
        require(returncode == 0, f"the baseline receipt set must revalidate cleanly: {codes}")

        contradictory_doc = copy.deepcopy(doc)
        contradictory_doc["synthetic"] = True
        returncode, codes = _standalone_receipts(scratch, base, contradictory_doc, "contradictory")
        require(returncode == 3, f"a contradictory standalone classification must be refused: {codes}")
        require("handover-receipt-set-classification-contradictory" in codes, str(codes))
        require("handover-synthetic-receipt-set" in codes, str(codes))

        altered_doc = copy.deepcopy(doc)
        for receipt in altered_doc["receipts"]:
            receipt["observed_at"] = guard.format_utc(
                guard.parse_utc(receipt["observed_at"]) - timedelta(minutes=1)
            )
        returncode, codes = _standalone_receipts(scratch, base, altered_doc, "altered")
        require(returncode == 3, f"altered standalone execution evidence must be refused: {codes}")
        require("handover-receipt-set-digest-mismatch" in codes, str(codes))


def test_sqr74_publication_ledger_is_strictly_typed() -> None:
    """P1-06: the authoritative ledger must be a real list and the candidate record must agree."""
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-ledger-") as scratch_name:
        scratch = Path(scratch_name)
        base = _isolated_round(scratch, document, "base")
        returncode, codes = _production_gate(scratch, base, base["bundle"], "baseline")
        require(returncode == 0, f"the baseline production round must be authorized: {codes}")

        # An explicitly null ledger may never be read as an authoritative empty
        # ledger: unavailable publication state must fail closed.
        null_ledger = _isolated_round(
            scratch,
            document,
            "null-ledger",
            approval_mutate=lambda approval: approval.__setitem__("completed_publications", None),
        )
        completed = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(null_ledger["bundle_path"]),
            "--approval-manifest",
            str(null_ledger["manifest_path"]),
            "--managed-gap",
            str(null_ledger["roster_path"]),
            "--controller-approval",
            str(null_ledger["approval_path"]),
            "--json",
            env=_controller_env(null_ledger["approval"]),
        )
        require(completed.returncode == 3, completed.stdout + completed.stderr)
        codes = sorted({item["code"] for item in json.loads(completed.stdout)["findings"]})
        require("controller-completed-publications-malformed" in codes, str(codes))

        # A foreign attempt in the candidate completion record is refused under
        # an unchanged controller approval.
        foreign = copy.deepcopy(base["bundle"])
        foreign["publication_state"]["binary-upload-beta"]["attempt"] = 99
        returncode, codes = _production_gate(scratch, base, foreign, "foreign-attempt")
        require(returncode == 3, f"a foreign completion attempt must be refused: {codes}")
        require("publication-state-completion-mismatch" in codes, str(codes))

        # A contradictory completion timestamp is refused too.
        drifted = copy.deepcopy(base["bundle"])
        drifted["publication_state"]["binary-upload-beta"]["completed_at"] = "2035-01-01T00:00:00Z"
        returncode, codes = _production_gate(scratch, base, drifted, "drifted-timestamp")
        require(returncode == 3, f"a contradictory completion timestamp must be refused: {codes}")
        require("publication-state-completion-mismatch" in codes, str(codes))

        # The *authoritative* completion attempt must itself be a strict
        # positive integer.  ``True == 1`` and ``1.0 == 1`` under ordinary
        # Python equality, so a malformed controller record could otherwise
        # satisfy the approved attempt without carrying one.
        for label, malformed in (("boolean", True), ("float", 1.0)):
            def mutate(approval: Dict[str, Any], malformed: Any = malformed) -> None:
                for record in approval["completed_publications"]:
                    if record["exit"] == "binary-upload-beta":
                        record["attempt"] = malformed

            round_for_attempt = _isolated_round(
                scratch, document, f"authoritative-attempt-{label}", approval_mutate=mutate
            )
            completed = _guard(
                "--gate",
                "--mode",
                "production",
                "--bundle",
                str(round_for_attempt["bundle_path"]),
                "--approval-manifest",
                str(round_for_attempt["manifest_path"]),
                "--managed-gap",
                str(round_for_attempt["roster_path"]),
                "--controller-approval",
                str(round_for_attempt["approval_path"]),
                "--json",
                env=_controller_env(round_for_attempt["approval"]),
            )
            require(
                completed.returncode == 3,
                f"a malformed authoritative {label} attempt must be refused: "
                + completed.stdout
                + completed.stderr,
            )
            codes = sorted({item["code"] for item in json.loads(completed.stdout)["findings"]})
            require(
                "controller-completed-publication-attempt-mismatch" in codes,
                f"a malformed authoritative {label} attempt must be reported: {codes}",
            )

        # The integer baseline still authorizes.
        def integer_baseline(approval: Dict[str, Any]) -> None:
            for record in approval["completed_publications"]:
                if record["exit"] == "binary-upload-beta":
                    record["attempt"] = 1

        integer_round = _isolated_round(
            scratch, document, "authoritative-attempt-integer", approval_mutate=integer_baseline
        )
        completed = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(integer_round["bundle_path"]),
            "--approval-manifest",
            str(integer_round["manifest_path"]),
            "--managed-gap",
            str(integer_round["roster_path"]),
            "--controller-approval",
            str(integer_round["approval_path"]),
            "--json",
            env=_controller_env(integer_round["approval"]),
        )
        require(completed.returncode == 0, "the integer authoritative attempt baseline must stay authorized: " + completed.stdout + completed.stderr)


def test_sqr74_aggregate_installer_completion_uses_latest_piece() -> None:
    """R5-P1-01: independently timed installer pieces must not block authorization.

    ``install.sh`` and ``install.ps1`` are authorized and published
    independently, so their authoritative completion instants may legitimately
    differ.  The candidate reports a *single* aggregate ``installer-upload``
    completion instant, which is defined as the latest authoritative piece
    completion; requiring equality with every piece would make a normal
    sequential installer publication permanently un-authorizable.
    """
    document = _load(GO_CASES)

    def aggregate_round(scratch: Path, label: str, mode: str) -> Tuple[int, List[str], str, str]:
        base = _isolated_round(scratch, document, f"{label}-base")
        manifest = base["manifest"]
        attempt = manifest["release"]["attempt"]
        earlier = next(record["completed_at"] for record in base["approval"]["completed_publications"])
        later = guard.format_utc(guard.parse_utc(earlier) + timedelta(seconds=30))
        aggregate = {"latest": later, "earlier": earlier, "mismatch": "2026-01-01T00:00:00Z"}[mode]

        def approval_mutate(approval: Dict[str, Any]) -> None:
            for piece, when in (("install.sh", earlier), ("install.ps1", later)):
                approval["completed_publications"].append(
                    {
                        "exit": "installer-upload",
                        "piece": piece,
                        "release_tag": manifest["release"]["tag"],
                        "tree_sha": manifest["release"]["tree_sha"],
                        "attempt": attempt,
                        "artifact_digest": manifest["installers"][piece]["sha256"],
                        "completed_at": when,
                    }
                )

        def bundle_mutate(bundle: Dict[str, Any]) -> None:
            # A valid Homebrew-only request after both installer pieces have
            # already been published independently.
            bundle["requested_exits"] = ["homebrew-tap"]
            bundle.pop("requested_installer", None)
            bundle["publication_state"]["installer-upload"] = {
                "status": "completed",
                "attempt": attempt,
                "completed_at": aggregate,
            }
            bundle["published_exits"] = [
                "binary-upload-beta",
                "binary-upload-stable",
                "installer-upload",
            ]
            bundle["installer"]["published_pieces"] = ["install.ps1", "install.sh"]

        round_for_aggregate = _isolated_round(
            scratch, document, label, bundle_mutate=bundle_mutate, approval_mutate=approval_mutate
        )
        completed = _guard(
            "--gate",
            "--mode",
            "production",
            "--bundle",
            str(round_for_aggregate["bundle_path"]),
            "--approval-manifest",
            str(round_for_aggregate["manifest_path"]),
            "--managed-gap",
            str(round_for_aggregate["roster_path"]),
            "--controller-approval",
            str(round_for_aggregate["approval_path"]),
            "--json",
            env=_controller_env(round_for_aggregate["approval"]),
        )
        require(completed.returncode in (0, 3), completed.stdout + completed.stderr)
        require("Traceback" not in completed.stderr, completed.stderr)
        return (
            completed.returncode,
            sorted({item["code"] for item in json.loads(completed.stdout)["findings"]}),
            earlier,
            later,
        )

    with tempfile.TemporaryDirectory(prefix="sqr74-aggregate-") as scratch_name:
        scratch = Path(scratch_name)

        # The aggregate completion instant equal to the *latest* authoritative
        # piece completion authorizes the round.
        returncode, codes, earlier, later = aggregate_round(scratch, "latest", "latest")
        require(earlier != later, "the two installer pieces must complete at different instants")
        require(
            returncode == 0,
            f"an aggregate completion at the latest piece instant must be authorized: {codes}",
        )

        # An earlier piece instant is not the aggregate completion.
        returncode, codes, _, _ = aggregate_round(scratch, "earlier", "earlier")
        require(returncode == 3, f"an earlier aggregate completion instant must be refused: {codes}")
        require("publication-state-completion-mismatch" in codes, str(codes))

        # A wholly unrelated instant is refused too.
        returncode, codes, _, _ = aggregate_round(scratch, "mismatch", "mismatch")
        require(returncode == 3, f"a mismatched aggregate completion instant must be refused: {codes}")
        require("publication-state-completion-mismatch" in codes, str(codes))


def test_sqr74_sample_roster_digest_is_frozen() -> None:
    """P1-08: the sample-inventory rejection must fail closed, never silently disappear."""
    document = _load(GO_CASES)
    roster = _load(MANAGED_GAP)
    manifest = document["replay_manifest"]
    approval = document["replay_controller_approval"]
    now = guard.parse_utc(document["now"])

    require(
        guard.sample_roster_digest() == guard.CHECKED_IN_SAMPLE_ROSTER_DIGEST,
        "the guard must report the frozen sample-inventory digest",
    )
    require(
        guard.roster_identity_digest(roster) == guard.CHECKED_IN_SAMPLE_ROSTER_DIGEST,
        "the checked-in sample roster no longer digests to the frozen policy constant "
        f"{guard.CHECKED_IN_SAMPLE_ROSTER_DIGEST}",
    )

    relabelled = copy.deepcopy(roster)
    relabelled["replay_only"] = False

    original = guard.MANAGED_GAP_FIXTURE
    with tempfile.TemporaryDirectory(prefix="sqr74-sample-") as scratch_name:
        scratch = Path(scratch_name)
        malformed = scratch / "sqr74_managed_gap.json"
        malformed.write_text("{ not json", encoding="utf-8")
        for label, substitute in (
            ("missing", scratch / "absent" / "sqr74_managed_gap.json"),
            ("unreadable", scratch),
            ("malformed", malformed),
        ):
            guard.MANAGED_GAP_FIXTURE = substitute
            try:
                require(
                    guard.sample_roster_digest() == guard.CHECKED_IN_SAMPLE_ROSTER_DIGEST,
                    f"{label}: an unavailable reference fixture must never disable the sample-inventory check",
                )
                findings = guard.managed_roster_findings(
                    relabelled, manifest, now=now, mode="production", controller_approval=approval
                )
            finally:
                guard.MANAGED_GAP_FIXTURE = original
            codes = {item["code"] for item in findings}
            require(
                "managed-roster-checked-in-sample" in codes,
                f"{label}: the relabelled demonstration inventory must still be refused, got {sorted(codes)}",
            )


def test_sqr74_installer_go_decisions_are_controller_bound() -> None:
    """P1-10: per-piece installer GO decisions live inside the digest-pinned controller approval."""
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-go-decision-") as scratch_name:
        scratch = Path(scratch_name)
        base = _isolated_round(scratch, document, "base")
        returncode, codes = _production_gate(scratch, base, base["bundle"], "baseline")
        require(returncode == 0, f"the baseline production round must be authorized: {codes}")

        # 1. cross-piece GO substitution
        cross_piece = copy.deepcopy(base["bundle"])
        cross_piece["installer"]["install_sh"]["approval"]["go"] = copy.deepcopy(
            cross_piece["installer"]["install_ps1"]["approval"]["go"]
        )
        returncode, codes = _production_gate(scratch, base, cross_piece, "cross-piece")
        require(returncode == 3, f"a cross-piece GO substitution must be refused: {codes}")
        require("go-piece-mismatch" in codes, str(codes))
        require("installer-go-decision-mismatch" in codes, str(codes))

        # 2. approval identifier swap
        swapped = copy.deepcopy(base["bundle"])
        swapped["installer"]["install_sh"]["approval"]["approval_id"] = "sqr74-unrelated-approval-9"
        returncode, codes = _production_gate(scratch, base, swapped, "approval-id")
        require(returncode == 3, f"an unrelated approval identifier must be refused: {codes}")
        require("installer-go-decision-mismatch" in codes, str(codes))

        # 3. expiry extension
        extended = copy.deepcopy(base["bundle"])
        later = guard.format_utc(guard.parse_utc(extended["installer"]["install_sh"]["approval"]["expires_at"]) + timedelta(days=10))
        extended["installer"]["install_sh"]["approval"]["expires_at"] = later
        extended["installer"]["install_sh"]["approval"]["go"]["expires_at"] = later
        returncode, codes = _production_gate(scratch, base, extended, "expiry-extension")
        require(returncode == 3, f"an extended approval expiry must be refused: {codes}")
        require("installer-go-decision-mismatch" in codes, str(codes))

        # 4. withdrawal removal: the controller withdrew the piece, the candidate
        #    still presents it as live.
        def withdraw(approval: Dict[str, Any]) -> None:
            approval["installer_go_decisions"]["install.sh"]["withdrawn"] = True

        withdrawn = _isolated_round(scratch, document, "withdrawn", approval_mutate=withdraw)
        returncode, codes = _production_gate(
            scratch,
            {**withdrawn, "env": _controller_env(withdrawn["approval"])},
            withdrawn["bundle"],
            "withdrawal-removed",
        )
        require(returncode == 3, f"a removed withdrawal must be refused: {codes}")
        require("installer-go-decision-mismatch" in codes, str(codes))


def test_sqr74_production_handover_binds_manifest_fixtures() -> None:
    """R4-P1-01: production emission validates against the admitted manifest fixture digests."""
    document = _load(GO_CASES)
    with tempfile.TemporaryDirectory(prefix="sqr74-handover-manifest-") as scratch_name:
        scratch = Path(scratch_name)
        base = _isolated_round(scratch, document, "base")
        manifest = copy.deepcopy(base["manifest"])
        approval = copy.deepcopy(base["approval"])
        cf_sha = manifest["backend"]["cf_sha"]
        checkout = _build_backend_checkout(scratch / "backend", cf_sha)

        def run(manifest_doc: Dict[str, Any], approval_doc: Dict[str, Any], label: str) -> Tuple[int, List[str]]:
            manifest_path = _write_json(scratch / f"{label}-manifest.json", manifest_doc)
            approval_path = _write_json(scratch / f"{label}-approval.json", approval_doc)
            receipt_out = scratch / f"{label}-receipts.json"
            completed = _guard(
                "--verify-handover",
                "--mode",
                "production",
                "--backend-checkout",
                str(checkout),
                "--backend-cf-sha",
                cf_sha,
                "--attempt",
                str(manifest_doc["release"]["attempt"]),
                "--approval-manifest",
                str(manifest_path),
                "--controller-approval",
                str(approval_path),
                "--receipt-out",
                str(receipt_out),
                "--json",
                "--",
                *guard.PRESCRIBED_HANDOVER_ARGV,
                env={**_controller_env(approval_doc), "LIBRA_TEST": "1"},
            )
            require(completed.returncode in (0, 3), completed.stdout + completed.stderr)
            require("Traceback" not in completed.stderr, completed.stderr)
            payload = json.loads(completed.stdout)
            require(payload["receipts"] == [], f"{label}: a refused emission writes no receipt")
            require(not receipt_out.exists(), f"{label}: no receipt file may be written for a refused emission")
            return completed.returncode, sorted({item["code"] for item in payload["findings"]})

        # The local client and backend fixture bytes agree with each other, but
        # the controller approves a different fixture revision: the guard must
        # refuse *before* the comparison runs.
        drifted_manifest = copy.deepcopy(manifest)
        drifted_manifest["handover_fixtures"]["transition"]["sha256"] = "a" * 64
        drifted_manifest["approval_digest"] = guard.digest_obj(
            {key: value for key, value in drifted_manifest.items() if key != "approval_digest"}
        )
        drifted_approval = copy.deepcopy(approval)
        drifted_approval["manifest_approval_digest"] = drifted_manifest["approval_digest"]

        returncode, codes = run(drifted_manifest, drifted_approval, "drifted")
        require(returncode == 3, f"a controller-approved fixture digest drift must be refused: {codes}")
        require("handover-fixture-not-approved" in codes, str(codes))
        require(
            "handover-evidence-missing" not in codes and "handover-command-failed" not in codes,
            f"the comparison must never run when the approved fixtures do not match: {codes}",
        )


def test_sqr74_production_round_survives_a_future_calendar() -> None:
    """R4-P2-01: the production helper must never depend on a fixed calendar date."""
    document = _load(GO_CASES)
    future = datetime(2027, 1, 7, 12, 0, 0, tzinfo=timezone.utc)
    with tempfile.TemporaryDirectory(prefix="sqr74-future-") as scratch_name:
        scratch = Path(scratch_name)
        inputs = _isolated_round(scratch, document, "future", now=future)
        for key in ("install_sh", "install_ps1"):
            approval = inputs["bundle"]["installer"][key]["approval"]
            require(
                approval["expires_at"] != "2026-12-31T00:00:00Z",
                f"{key}: the approval expiry must be re-timed, not frozen",
            )
            require(
                approval["go"]["expires_at"] != "2026-12-31T00:00:00Z",
                f"{key}: the GO expiry must be re-timed, not frozen",
            )
            decision = inputs["approval"]["installer_go_decisions"][guard.INSTALLER_PIECES[key]]
            require(
                decision["expires_at"] == approval["expires_at"],
                f"{key}: the controller-pinned decision expiry must be re-timed together with the approval",
            )
        verdict = guard.evaluate_bundle(
            inputs["bundle"],
            now=future,
            manifest=inputs["manifest"],
            roster=inputs["roster"],
            mode="production",
            controller_approval=inputs["approval"],
            attestation=inputs["env"][guard.CONTROLLER_ATTESTATION_ENV],
            expected_digest=inputs["env"][guard.CONTROLLER_DIGEST_ENV],
        )
        require(
            verdict["findings"] == [],
            f"the production helper must stay valid on a future calendar date: {verdict['findings']}",
        )
        require(verdict["production_authorized"] is True, "a future-calendar round must still be authorized")


def test_sqr74_negative_control_cannot_bypass_the_production_clock() -> None:
    """R2-P1-01: deterministic negative controls are mutually exclusive with strict production evidence."""
    for label, extra, env in (
        ("cli", ["--now", "2026-12-30T12:00:00Z"], None),
        ("env", [], {"SQR74_NOW": "2026-12-30T12:00:00Z"}),
    ):
        completed = _guard(
            "--release-profiles",
            "--mode",
            "production",
            "--require-profile-evidence",
            "--negative-control",
            "--json",
            *extra,
            env=env,
        )
        require(
            completed.returncode == 4,
            f"{label}: strict production evidence must refuse a caller-selected clock, got "
            f"{completed.returncode}: {completed.stdout}{completed.stderr}",
        )
        require("--now" in completed.stderr or "SQR74_NOW" in completed.stderr, completed.stderr)


def test_sqr74_managed_roster_is_strictly_validated() -> None:
    document = _load(GO_CASES)
    roster = _load(MANAGED_GAP)

    def run(mutate, *, manifest_mutate=None, approval_mutate=None) -> Dict[str, Any]:
        """Evaluate the control round against a mutated roster.

        The controller binding (manifest digest, roster digest and expected host
        count) is recomputed for every mutation so the specific roster finding
        under test is never masked by an unrelated digest mismatch.
        """
        mutated = copy.deepcopy(roster)
        mutate(mutated)
        manifest = copy.deepcopy(document["replay_manifest"])
        manifest["managed_inventory"]["roster_digest"] = guard.roster_digest(mutated)
        manifest["managed_inventory"]["expected_host_count"] = len(mutated["roster"])
        if manifest_mutate is not None:
            manifest_mutate(manifest)
        manifest["approval_digest"] = guard.digest_obj(
            {key: value for key, value in manifest.items() if key != "approval_digest"}
        )
        approval = copy.deepcopy(document["replay_controller_approval"])
        approval["manifest_approval_digest"] = manifest["approval_digest"]
        approval["roster_digest"] = guard.roster_digest(mutated)
        approval["expected_host_count"] = len(mutated["roster"])
        if approval_mutate is not None:
            approval_mutate(approval)
        with tempfile.TemporaryDirectory(prefix="sqr74-roster-") as scratch_name:
            scratch = Path(scratch_name)
            roster_path = _write_json(scratch / "roster.json", mutated)
            manifest_path = _write_json(scratch / "manifest.json", manifest)
            approval_path = _write_json(scratch / "controller-approval.json", approval)
            returncode, verdict = _gate(
                document["control_bundle"],
                document["now"],
                scratch,
                managed_gap=roster_path,
                approval_manifest=manifest_path,
                controller_approval=approval_path,
            )
        require(returncode == 3, "an invalid roster must be rejected")
        require(verdict["public_uploads"] == 0, "an invalid roster must upload nothing")
        return verdict

    def codes(verdict: Dict[str, Any]) -> List[str]:
        return sorted({item["code"] for item in verdict["findings"]})

    require(
        codes(run(lambda r: r.__setitem__("roster", [])))
        == ["managed-receipt-unknown-host", "managed-roster-empty"],
        "an empty roster must be refused",
    )

    def drop_expected(mutated: Dict[str, Any]) -> None:
        del mutated["roster"][1]["expected_piece_digests"]["lock-receipt"]

    require(
        codes(run(drop_expected)) == ["managed-expected-digests-incomplete"],
        "an incomplete expected-digest map must be refused",
    )

    require(
        codes(run(lambda r: r.__setitem__("policy_generation", "sqr74-policy-9")))
        == ["managed-policy-generation-mismatch"],
        "a roster policy-generation drift must be refused",
    )
    require(
        codes(run(lambda r: r.__setitem__("inventory_id", "sqr74-inventory-9"))) == ["managed-inventory-unknown"],
        "an unapproved inventory identity must be refused",
    )

    def duplicate_host(mutated: Dict[str, Any]) -> None:
        mutated["roster"].append(copy.deepcopy(mutated["roster"][0]))

    require(
        "managed-roster-duplicate-host" in codes(run(duplicate_host)),
        "a duplicate host must be refused",
    )
    require(
        codes(run(lambda r: r.__setitem__("required_pieces", ["lock-receipt"])))
        == ["managed-piece-unknown", "managed-required-pieces-mismatch", "managed-sample-spec-invalid"],
        "an incomplete required-piece set must be refused",
    )

    def forbidden_field(mutated: Dict[str, Any]) -> None:
        mutated["roster"][0]["hostname"] = "leaked.example"

    require(
        codes(run(forbidden_field)) == ["managed-forbidden-field"],
        "a desensitisation breach must be refused",
    )

    # A roster may never authorise its own emptiness.
    def self_authorized_empty(mutated: Dict[str, Any]) -> None:
        mutated["roster"] = []
        mutated["empty_roster_authorization"] = {
            "policy_generation": guard.POLICY_GENERATION,
            "authorizer": "sqr74-release-controller",
            "reason": "no managed host is in scope for this release",
            "expires_at": "2027-01-01T00:00:00Z",
        }

    self_authorized = codes(run(self_authorized_empty))
    require("managed-empty-roster-self-authorized" in self_authorized, str(self_authorized))
    require("managed-roster-empty" in self_authorized, str(self_authorized))

    # A manifest-local empty-inventory policy is an unauthenticated override and
    # is refused outright: only the digest-pinned controller approval may carry
    # that decision.
    def manifest_policy(manifest: Dict[str, Any]) -> None:
        manifest["managed_inventory"]["empty_inventory_policy"] = {
            "authorized": True,
            "authorizer": "sqr74-release-controller",
            "reason": "no managed host is in scope for this release",
            "policy_generation": guard.POLICY_GENERATION,
            "inventory_id": manifest["managed_inventory"]["inventory_id"],
            "roster_generation": manifest["managed_inventory"]["roster_generation"],
            "expires_at": "2027-01-01T00:00:00Z",
        }

    overridden = codes(run(lambda r: r.__setitem__("roster", []), manifest_mutate=manifest_policy))
    require("managed-empty-inventory-policy-unbound" in overridden, str(overridden))
    require("managed-roster-empty" in overridden, str(overridden))

    # Only the digest-pinned controller approval's own policy authorises a
    # zero-host inventory.
    def controller_policy(approval: Dict[str, Any]) -> None:
        approval["empty_inventory_policy"] = {
            "authorized": True,
            "authorizer": "sqr74-release-controller",
            "reason": "no managed host is in scope for this release",
            "policy_generation": guard.POLICY_GENERATION,
            "inventory_id": document["replay_manifest"]["managed_inventory"]["inventory_id"],
            "roster_generation": document["replay_manifest"]["managed_inventory"]["roster_generation"],
            "expires_at": "2027-01-01T00:00:00Z",
        }

    authorized = codes(
        run(lambda r: r.__setitem__("roster", []), approval_mutate=controller_policy)
    )
    require("managed-roster-empty" not in authorized, "a controller-authorised empty roster must be accepted")
    require("managed-receipt-unknown-host" in authorized, "receipts for absent hosts must still be refused")

    # A controller policy that does not bind this inventory is refused.
    def foreign_policy(approval: Dict[str, Any]) -> None:
        controller_policy(approval)
        approval["empty_inventory_policy"]["inventory_id"] = "sqr74-inventory-9"

    foreign = codes(run(lambda r: r.__setitem__("roster", []), approval_mutate=foreign_policy))
    require("controller-empty-inventory-policy-unbound" in foreign, str(foreign))
    require("managed-roster-empty" in foreign, str(foreign))

    # The installed-base denominator is controller-owned: a roster whose host
    # count drifts from the approved one is refused even when its own schema is
    # perfect.
    def drift_count(manifest: Dict[str, Any]) -> None:
        manifest["managed_inventory"]["expected_host_count"] = 5

    require(
        codes(run(lambda r: None, manifest_mutate=drift_count)) == ["managed-host-count-mismatch"],
        "a host-count drift from the controller approval must be refused",
    )


def test_sqr74_qualification_requires_external_digest() -> None:
    """Qualification fails closed without an independently supplied digest."""
    digest = _result_set_digest()
    script = str(Path(__file__).resolve())

    def run(expected: Optional[str]) -> subprocess.CompletedProcess:
        environment = dict(os.environ)
        environment.setdefault("PYTHONDONTWRITEBYTECODE", "1")
        environment.pop("SQR74_EXPECTED_RESULT_SET_DIGEST", None)
        if expected is not None:
            environment["SQR74_EXPECTED_RESULT_SET_DIGEST"] = expected
        return subprocess.run(
            [sys.executable, "-B", script, "--qualify"], capture_output=True, text=True, env=environment
        )

    missing = run(None)
    require(missing.returncode != 0, "qualification without an external digest must fail closed")
    require("SQR74_EXPECTED_RESULT_SET_DIGEST" in missing.stderr, missing.stderr)
    require("SQR74_RESULT_SET_DIGEST" not in missing.stdout, "a refused qualification prints no digest")

    wrong = run("0" * 64)
    require(wrong.returncode != 0, "a mismatching external digest must fail closed")
    require("SQR74_RESULT_SET_DIGEST" not in wrong.stdout, "a refused qualification prints no digest")

    matching = run(digest)
    require(matching.returncode == 0, matching.stdout + matching.stderr)
    require(f"SQR74_RESULT_SET_DIGEST={digest}" in matching.stdout, matching.stdout)


def test_sqr74_optimized_execution_fails_closed() -> None:
    environment = dict(os.environ)
    environment.setdefault("PYTHONDONTWRITEBYTECODE", "1")
    for target in (str(Path(__file__).resolve()), str(GUARD)):
        completed = subprocess.run(
            [sys.executable, "-OB", target],
            capture_output=True,
            text=True,
            env=environment,
        )
        require(completed.returncode == 97, f"optimized execution of {target} must refuse with exit 97")
        require("optimized Python" in completed.stderr, completed.stderr)
        require("SQR74_RESULT_SET_DIGEST" not in completed.stdout, "no digest may be printed by a refused run")


# --------------------------------------------------------------------------- #
# runner
# --------------------------------------------------------------------------- #

CASES = {
    "sqr74_control_round_is_approved": test_sqr74_control_round_is_approved,
    "sqr74_go_case_replay": test_sqr74_go_case_replay,
    "sqr74_five_single_item_categories_are_covered": test_sqr74_five_single_item_categories_are_covered,
    "sqr74_managed_gap_reject_groups_zero_uploads": test_sqr74_managed_gap_reject_groups_zero_uploads,
    "sqr74_result_set_digest_is_stable": test_sqr74_result_set_digest_is_stable,
    "sqr74_qualification_requires_external_digest": test_sqr74_qualification_requires_external_digest,
    "sqr74_sealed_digest_binds_inputs": test_sqr74_sealed_digest_binds_inputs,
    "sqr74_release_workflow_dependencies": test_sqr74_release_workflow_dependencies,
    "sqr74_release_profiles_audit": test_sqr74_release_profiles_audit,
    "sqr74_profile_evidence_scope_is_independent": test_sqr74_profile_evidence_scope_is_independent,
    "sqr74_release_profiles_negative_control": test_sqr74_release_profiles_negative_control,
    "sqr74_guard_wiring_is_reported": test_sqr74_guard_wiring_is_reported,
    "sqr74_wiring_detector_negative_controls": test_sqr74_wiring_detector_negative_controls,
    "sqr74_installer_version_floor": test_sqr74_installer_version_floor,
    "sqr74_prescribed_handover_command": test_sqr74_prescribed_handover_command,
    "sqr74_handover_receipts": test_sqr74_handover_receipts,
    "sqr74_handover_receipt_provenance": test_sqr74_handover_receipt_provenance,
    "sqr74_installer_cases": test_sqr74_installer_cases,
    "sqr74_cold_fetch_cross_check": test_sqr74_cold_fetch_cross_check,
    "sqr74_cdn_gate_harness": test_sqr74_cdn_gate_harness,
    "sqr74_guard_fails_closed_on_malformed_input": test_sqr74_guard_fails_closed_on_malformed_input,
    "sqr74_production_requires_authenticated_inputs": test_sqr74_production_requires_authenticated_inputs,
    "sqr74_managed_roster_is_strictly_validated": test_sqr74_managed_roster_is_strictly_validated,
    "sqr74_installer_authorization_is_piece_specific": test_sqr74_installer_authorization_is_piece_specific,
    "sqr74_receipt_set_provenance_is_controller_bound": test_sqr74_receipt_set_provenance_is_controller_bound,
    "sqr74_publication_ledger_is_strictly_typed": test_sqr74_publication_ledger_is_strictly_typed,
    "sqr74_aggregate_installer_completion_uses_latest_piece": (
        test_sqr74_aggregate_installer_completion_uses_latest_piece
    ),
    "sqr74_sample_roster_digest_is_frozen": test_sqr74_sample_roster_digest_is_frozen,
    "sqr74_installer_go_decisions_are_controller_bound": test_sqr74_installer_go_decisions_are_controller_bound,
    "sqr74_production_handover_binds_manifest_fixtures": test_sqr74_production_handover_binds_manifest_fixtures,
    "sqr74_production_round_survives_a_future_calendar": test_sqr74_production_round_survives_a_future_calendar,
    "sqr74_negative_control_cannot_bypass_the_production_clock": (
        test_sqr74_negative_control_cannot_bypass_the_production_clock
    ),
    "sqr74_optimized_execution_fails_closed": test_sqr74_optimized_execution_fails_closed,
}

INSTALLER_GROUP = (
    "sqr74_installer_version_floor",
    "sqr74_installer_cases",
)


def main(argv: List[str]) -> int:
    if not __debug__:
        sys.stderr.write("REFUSED: optimized Python cannot produce a qualification result.\n")
        return 97
    if "--qualify" in argv:
        try:
            qualify()
        except AssertionError as exc:
            sys.stderr.write(f"QUALIFICATION REFUSED: {exc}\n")
            return 98
        return 0
    installer_only = "--installer-cases" in argv
    selected = [name for name in CASES if (not installer_only or name in INSTALLER_GROUP)]
    failures = []
    for name in selected:
        try:
            CASES[name]()
        except AssertionError as exc:
            failures.append((name, str(exc)))
            print(f"FAIL {name}: {exc}")
        else:
            print(f"ok   {name}")
    print(f"{len(selected) - len(failures)}/{len(selected)} sqr74_ cases passed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
