#!/usr/bin/env python3
"""GC-14 release action permits (SQR-471 / plan-20261227 GC-14).

A file-backed ledger in which every release action is bound to exactly one
permit.  A permit fixes the tuple

    (permit_id, version, target_sha, action_kind, channel, scope, roster_id)

at issuance time.  The permit may be consumed AT MOST ONCE.  Replaying a
consumed permit, consuming it with a different ``version`` / ``target_sha`` /
``action_kind`` / ``channel`` / ``scope``, or consuming a revoked permit (or a
permit issued by a revoked roster) fails closed with a non-zero exit code and
leaves the ledger byte-for-byte unchanged.

Guarantees
----------
* Atomicity: every mutation (``issue``, ``consume``, ``revoke``,
  ``revoke-roster``) holds an exclusive ``fcntl.flock`` on ``<ledger>.lock``
  for the whole read-modify-write cycle, writes a temp file in the ledger
  directory, ``fsync``s it and atomically ``os.replace``s the ledger.  On
  POSIX the ledger directory is ``fsync``ed too so the rename is durable;
  a failed directory sync is reported as a ledger error (exit 4), never as
  success, so a caller must treat a non-zero exit as "permit not consumable".
* Fail-closed inputs: ``consume`` / ``verify`` never default a missing
  ``--channel`` or ``--scope`` from the permit.  Every tuple element bound at
  issuance (``channel`` for channelled kinds, ``scope`` when present) must be
  supplied explicitly and match, otherwise the permit is rejected (exit 3).
* ``--expect-head`` (``consume`` and ``verify``) pins the ledger to the head
  digest the controller recorded; a mismatch is a ledger error (exit 4) and
  ``consume`` performs no mutation.
* Integrity: the ledger is a hash chain.  Each entry carries the digest of
  the previous entry, so editing ``target_sha`` or ``version`` after issuance
  (or deleting a receipt to replay a permit) breaks the chain and makes
  ``verify`` / ``consume`` / ``status`` fail closed.
* Determinism: receipts are derived from the permit entry digest and the
  consume inputs, so the same inputs always yield the same receipt digest.
* One action, one permit: a second live permit for the same tuple is
  refused unless it explicitly ``--supersedes`` a permit that is already
  terminal (consumed or revoked), which is how a failure takeover is modelled.

CLI
---
    gc14_release_permits.py issue    --ledger L --permit-id P --version V --target-sha SHA
                                         --action-kind K [--channel stable|beta] [--scope S]
                                         [--roster-id R] [--issued-by WHO] [--supersedes OLD]
    gc14_release_permits.py consume --ledger L --permit-id P --version V --target-sha SHA
                                         --action-kind K [--channel C] [--scope S] --consumer WHO
                                         [--expect-head HEAD]
    gc14_release_permits.py verify  --ledger L [--permit-id P --version V --target-sha SHA --action-kind K ...]
    gc14_release_permits.py status  --ledger L [--permit-id P] [--json]   (--json applies to every subcommand)
    gc14_release_permits.py revoke  --ledger L --permit-id P --reason TEXT
    gc14_release_permits.py revoke-roster --ledger L --roster-id R --reason TEXT

Exit codes: 0 = ok, 2 = usage error, 3 = permit rejected (fail closed),
4 = ledger missing / unreadable / integrity failure.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import os
import re
import secrets
import sys
import tempfile
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional

SCHEMA = "gc14-release-permit-ledger/1"
ACTION_KINDS = ("tag-create", "gh-release-create", "release-publish", "website-deploy")
CHANNELS = ("stable", "beta")
CHANNELLED_KINDS = ("release-publish",)
EXIT_OK, EXIT_USAGE, EXIT_REJECTED, EXIT_LEDGER = 0, 2, 3, 4

SHA_RE = re.compile(r"^[0-9a-f]{40}$")
SEMVER_RE = re.compile(
    r"^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$"
)
PERMIT_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$")


class LedgerError(Exception):
    """Ledger missing, unreadable, or failed integrity checks (exit 4)."""


class PermitRejected(Exception):
    """A permit cannot be issued/consumed/verified; fails closed (exit 3)."""


# --------------------------------------------------------------------------- #
# Canonical serialisation and hashing
# --------------------------------------------------------------------------- #


def canonical(obj: Any) -> str:
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def digest_obj(obj: Any) -> str:
    return hashlib.sha256(canonical(obj).encode("utf-8")).hexdigest()


def genesis_digest(ledger_id: str) -> str:
    return hashlib.sha256(f"{SCHEMA}:genesis:{ledger_id}".encode("utf-8")).hexdigest()


def entry_digest(entry: Dict[str, Any]) -> str:
    body = {k: v for k, v in entry.items() if k != "digest"}
    return digest_obj(body)


def now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


# --------------------------------------------------------------------------- #
# Input normalisation / validation
# --------------------------------------------------------------------------- #


def normalize_version(version: str) -> str:
    if not SEMVER_RE.match(version):
        raise ValueError(f"version {version!r} is not a semantic version (e.g. 1.2.3 or v1.2.3)")
    return version if version.startswith("v") else f"v{version}"


def normalize_sha(target_sha: str) -> str:
    sha = target_sha.strip().lower()
    if not SHA_RE.match(sha):
        raise ValueError(f"target_sha {target_sha!r} is not a 40-hex git object id")
    return sha


def normalize_action_kind(kind: str) -> str:
    if kind not in ACTION_KINDS:
        raise ValueError(f"action-kind {kind!r} not in {list(ACTION_KINDS)}")
    return kind


def normalize_channel(kind: str, channel: Optional[str]) -> Optional[str]:
    if kind in CHANNELLED_KINDS:
        if channel is None:
            raise ValueError(f"action-kind {kind!r} requires --channel ({' or '.join(CHANNELS)})")
        if channel not in CHANNELS:
            raise ValueError(f"channel {channel!r} not in {list(CHANNELS)}")
        return channel
    if channel is not None:
        raise ValueError(f"action-kind {kind!r} must not carry a channel (got {channel!r})")
    return None


def normalize_permit_id(permit_id: str) -> str:
    if not PERMIT_ID_RE.match(permit_id):
        raise ValueError("permit-id must be 1-128 chars of [A-Za-z0-9._:-] and start alphanumeric")
    return permit_id


def tuple_of(entry: Dict[str, Any]) -> Dict[str, Any]:
    return {
        "version": entry["version"],
        "target_sha": entry["target_sha"],
        "action_kind": entry["action_kind"],
        "channel": entry["channel"],
        "scope": entry["scope"],
    }


# --------------------------------------------------------------------------- #
# Locking + atomic file replacement
# --------------------------------------------------------------------------- #


@contextmanager
def ledger_lock(ledger: Path, exclusive: bool) -> Iterator[None]:
    lock_path = ledger.with_name(ledger.name + ".lock")
    fd = os.open(str(lock_path), os.O_RDWR | os.O_CREAT, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH)
        try:
            yield
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
    finally:
        os.close(fd)


def atomic_write_json(path: Path, doc: Dict[str, Any]) -> None:
    directory = path.parent
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(directory))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(canonical(doc))
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except FileNotFoundError:
            pass
        raise
    if os.name != "posix":
        return  # directory fsync is a POSIX durability requirement only
    # The rename has happened; if its directory entry cannot be made durable the
    # caller must not treat the mutation as persisted, so propagate instead of
    # swallowing the error.
    dir_fd = os.open(str(directory), os.O_RDONLY)
    try:
        os.fsync(dir_fd)
    except OSError as exc:
        raise LedgerError(
            f"ledger directory sync failed after replacing {path}: {exc}; "
            "the write is not guaranteed durable"
        ) from exc
    finally:
        os.close(dir_fd)


# --------------------------------------------------------------------------- #
# Ledger load / integrity
# --------------------------------------------------------------------------- #


def read_ledger(ledger: Path) -> Dict[str, Any]:
    try:
        raw = ledger.read_text(encoding="utf-8")
    except FileNotFoundError as exc:
        raise LedgerError(f"ledger not found: {ledger}") from exc
    except OSError as exc:
        raise LedgerError(f"ledger unreadable: {ledger}: {exc}") from exc
    try:
        doc = json.loads(raw)
    except ValueError as exc:
        raise LedgerError(f"ledger is not valid JSON: {ledger}: {exc}") from exc
    if not isinstance(doc, dict) or doc.get("schema") != SCHEMA:
        raise LedgerError(f"ledger schema mismatch: expected {SCHEMA!r}")
    try:
        verify_chain(doc)
    except PermitRejected as exc:
        raise LedgerError(f"ledger integrity failure: {ledger}: {exc}") from exc
    return doc


def new_ledger() -> Dict[str, Any]:
    ledger_id = secrets.token_hex(16)
    return {
        "schema": SCHEMA,
        "ledger_id": ledger_id,
        "created_at": now_iso(),
        "entries": [],
        "revoked_rosters": [],
    }


def verify_chain(doc: Dict[str, Any]) -> None:
    """Recompute the hash chain and cross-check all invariants. Raises PermitRejected."""
    entries = doc.get("entries")
    if not isinstance(entries, list):
        raise PermitRejected("ledger entries missing or not a list")
    prev = genesis_digest(doc.get("ledger_id", ""))
    seen_ids: Dict[str, int] = {}
    receipts_for: Dict[str, int] = {}
    permits: Dict[str, Dict[str, Any]] = {}
    for index, entry in enumerate(entries):
        if not isinstance(entry, dict) or "digest" not in entry:
            raise PermitRejected(f"entry #{index} malformed")
        if entry.get("prev_digest") != prev:
            raise PermitRejected(f"entry #{index} (seq {entry.get('seq')}) breaks the hash chain")
        if entry_digest(entry) != entry["digest"]:
            raise PermitRejected(f"entry #{index} (seq {entry.get('seq')}) digest mismatch")
        prev = entry["digest"]
        kind = entry.get("type")
        if kind == "permit-issued":
            pid = entry.get("permit_id")
            if pid in seen_ids:
                raise PermitRejected(f"permit {pid} issued twice")
            seen_ids[pid] = index
            permits[pid] = entry
        elif kind == "permit-consumed":
            pid = entry.get("permit_id")
            if pid not in permits:
                raise PermitRejected(f"receipt for unknown or later-issued permit {pid}")
            if entry.get("permit_digest") != permits[pid]["digest"]:
                raise PermitRejected(f"receipt for {pid} does not reference the issued entry")
            if tuple_of(entry) != tuple_of(permits[pid]):
                raise PermitRejected(f"receipt for {pid} disagrees with the issued tuple")
            if entry.get("receipt_digest") != receipt_digest(entry):
                raise PermitRejected(f"receipt digest for {pid} is not deterministic")
            receipts_for[pid] = receipts_for.get(pid, 0) + 1
        elif kind in ("permit-revoked", "roster-revoked"):
            if kind == "permit-revoked" and entry.get("permit_id") not in permits:
                raise PermitRejected(f"revocation for unknown permit {entry.get('permit_id')}")
            if kind == "roster-revoked" and entry.get("roster_id") not in doc.get("revoked_rosters", []):
                raise PermitRejected("roster-revoked entry not reflected in revoked_rosters")
        else:
            raise PermitRejected(f"entry #{index} has unknown type {kind!r}")
    for pid, count in receipts_for.items():
        if count > 1:
            raise PermitRejected(f"permit {pid} has {count} receipts (must be at most one)")
    revoked_rosters = doc.get("revoked_rosters")
    if not isinstance(revoked_rosters, list) or len(set(revoked_rosters)) != len(revoked_rosters):
        raise PermitRejected("revoked_rosters is not a list of unique ids")


def receipt_digest(entry: Dict[str, Any]) -> str:
    """Deterministic in the consume inputs alone (independent of ledger id and chain position)."""
    return digest_obj(
        {
            "receipt": SCHEMA,
            "permit_id": entry["permit_id"],
            **tuple_of(entry),
            "consumed_at": entry["consumed_at"],
            "consumer": entry["consumer"],
            "evidence": entry.get("evidence"),
        }
    )


def append_entry(doc: Dict[str, Any], entry: Dict[str, Any]) -> Dict[str, Any]:
    entries = doc["entries"]
    prev = entries[-1]["digest"] if entries else genesis_digest(doc["ledger_id"])
    entry = dict(entry)
    entry["seq"] = len(entries) + 1
    entry["prev_digest"] = prev
    entry["digest"] = entry_digest(entry)
    verify_chain(dict(doc, entries=entries + [entry]))
    entries.append(entry)
    return entry


# --------------------------------------------------------------------------- #
# Permit state table
# --------------------------------------------------------------------------- #


def permit_index(doc: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    return {e["permit_id"]: e for e in doc["entries"] if e["type"] == "permit-issued"}


def permit_state(doc: Dict[str, Any], permit_id: str) -> Dict[str, Any]:
    permits = permit_index(doc)
    if permit_id not in permits:
        return {"state": "unknown", "reason": f"permit {permit_id} was never issued"}
    permit = permits[permit_id]
    if any(
        e["type"] == "permit-consumed" and e["permit_id"] == permit_id for e in doc["entries"]
    ):
        return {"state": "consumed", "permit": permit}
    if any(
        e["type"] == "permit-revoked" and e["permit_id"] == permit_id for e in doc["entries"]
    ):
        return {"state": "revoked", "permit": permit}
    if permit.get("roster_id") and permit["roster_id"] in doc.get("revoked_rosters", []):
        return {"state": "roster-revoked", "permit": permit}
    return {"state": "issued", "permit": permit}


def check_consumable(
    doc: Dict[str, Any],
    permit_id: str,
    version: str,
    target_sha: str,
    action_kind: str,
    channel: Optional[str],
    scope: Optional[str],
) -> Dict[str, Any]:
    state = permit_state(doc, permit_id)
    if state["state"] == "unknown":
        raise PermitRejected(state["reason"])
    if state["state"] == "consumed":
        raise PermitRejected(f"permit {permit_id} already consumed; replay refused (fail closed)")
    if state["state"] == "revoked":
        raise PermitRejected(f"permit {permit_id} has been revoked")
    if state["state"] == "roster-revoked":
        raise PermitRejected(
            f"permit {permit_id} was issued by roster {state['permit']['roster_id']} which is revoked"
        )
    permit = state["permit"]
    kind = normalize_action_kind(action_kind)
    if kind in CHANNELLED_KINDS and channel is None:
        raise PermitRejected(f"action-kind {kind!r} requires --channel")
    # Never default a missing channel/scope to the issued value: an omitted flag
    # must not silently inherit the bound tuple element.
    norm_scope = scope if scope not in (None, "") else None
    requested = {
        "version": normalize_version(version),
        "target_sha": normalize_sha(target_sha),
        "action_kind": kind,
        "channel": channel,
        "scope": norm_scope,
    }
    actual = tuple_of(permit)
    mismatches = [key for key in actual if actual[key] != requested[key]]
    if mismatches:
        details = ", ".join(f"{k}: issued={actual[k]!r} requested={requested[k]!r}" for k in mismatches)
        raise PermitRejected(f"permit {permit_id} tuple mismatch ({details}); fail closed")
    return {"state": "issued", "permit": permit, "tuple": actual}


def live_permits_for_tuple(doc: Dict[str, Any], wanted: Dict[str, Any]) -> List[str]:
    """Permits for ``wanted`` that are still live (issued, neither consumed nor revoked)."""
    out = []
    for pid in permit_index(doc):
        state = permit_state(doc, pid)
        if state["state"] == "issued" and tuple_of(state["permit"]) == wanted:
            out.append(pid)
    return out


def permits_for_tuple(doc: Dict[str, Any], wanted: Dict[str, Any]) -> List[str]:
    """Every permit (any state) that ever bound ``wanted``."""
    return [pid for pid, permit in permit_index(doc).items() if tuple_of(permit) == wanted]


# --------------------------------------------------------------------------- #
# Operations (each runs under the exclusive lock)
# --------------------------------------------------------------------------- #


def op_issue(args: argparse.Namespace) -> int:
    permit_id = normalize_permit_id(args.permit_id)
    kind = normalize_action_kind(args.action_kind)
    channel = normalize_channel(kind, args.channel)
    version = normalize_version(args.version)
    target_sha = normalize_sha(args.target_sha)
    scope = args.scope if args.scope not in (None, "") else None
    wanted = {
        "version": version,
        "target_sha": target_sha,
        "action_kind": kind,
        "channel": channel,
        "scope": scope,
    }
    ledger = Path(args.ledger)
    with ledger_lock(ledger, exclusive=True):
        if ledger.exists():
            doc = read_ledger(ledger)
        else:
            doc = new_ledger()
            ledger.parent.mkdir(parents=True, exist_ok=True)
        if permit_id in permit_index(doc):
            raise PermitRejected(f"permit {permit_id} already exists in {ledger}")
        prior = permits_for_tuple(doc, wanted)
        if prior and args.supersedes is None:
            raise PermitRejected(
                f"the action was already permitted ({', '.join(sorted(prior))}); "
                "a replacement is only issued through an explicit --supersedes <terminal permit>"
            )
        live = live_permits_for_tuple(doc, wanted)
        if live:
            raise PermitRejected(
                f"a live permit for the same action already exists ({', '.join(live)}); "
                "revoke it before requesting a takeover permit"
            )
        supersedes = args.supersedes
        if supersedes is not None:
            state = permit_state(doc, supersedes)
            if state["state"] == "unknown":
                raise PermitRejected(f"--supersedes {supersedes}: unknown permit")
            if state["state"] == "issued":
                raise PermitRejected(
                    f"--supersedes {supersedes}: that permit is still live; "
                    "the controller must record its terminal state first"
                )
            old = tuple_of(state["permit"])
            if old != wanted:
                raise PermitRejected("--supersedes: the superseded permit binds a different tuple")
        if args.roster_id and args.roster_id in doc.get("revoked_rosters", []):
            raise PermitRejected(f"roster {args.roster_id} is revoked; no permit may be issued")
        entry = {
            "type": "permit-issued",
            "permit_id": permit_id,
            "version": version,
            "target_sha": target_sha,
            "action_kind": kind,
            "channel": channel,
            "scope": scope,
            "roster_id": args.roster_id,
            "issued_at": args.at or now_iso(),
            "issued_by": args.issued_by,
            "supersedes": supersedes,
        }
        append_entry(doc, entry)
        atomic_write_json(ledger, doc)
    emit(
        args,
        "issued",
        permit_id=permit_id,
        **wanted,
        roster_id=args.roster_id,
        ledger=str(ledger),
        entry_digest=doc["entries"][-1]["digest"],
    )
    return EXIT_OK


def op_consume(args: argparse.Namespace) -> int:
    permit_id = normalize_permit_id(args.permit_id)
    ledger = Path(args.ledger)
    with ledger_lock(ledger, exclusive=True):
        doc = read_ledger(ledger)  # integrity-verified before any mutation
        head = doc["entries"][-1]["digest"] if doc["entries"] else None
        if args.expect_head is not None and args.expect_head != head:
            raise LedgerError(
                f"ledger head {head} != controller-recorded head {args.expect_head}; "
                "ledger truncated or rewritten"
            )
        checked = check_consumable(
            doc, permit_id, args.version, args.target_sha, args.action_kind, args.channel, args.scope
        )
        entry = {
            "type": "permit-consumed",
            "permit_id": permit_id,
            **checked["tuple"],
            "consumed_at": args.at or now_iso(),
            "consumer": args.consumer,
            "evidence": args.evidence,
            "permit_digest": checked["permit"]["digest"],
        }
        entry["receipt_digest"] = receipt_digest(entry)
        append_entry(doc, entry)
        atomic_write_json(ledger, doc)
    receipt = doc["entries"][-1]
    emit(args, "consumed", receipt=receipt, ledger=str(ledger))
    return EXIT_OK


def op_verify(args: argparse.Namespace) -> int:
    ledger = Path(args.ledger)
    with ledger_lock(ledger, exclusive=False):
        doc = read_ledger(ledger)
        head = doc["entries"][-1]["digest"] if doc["entries"] else None
        if args.expect_head is not None and args.expect_head != head:
            raise LedgerError(f"ledger head {head} != controller-recorded head {args.expect_head}; ledger truncated or rewritten")
        summary = {
            "ledger": str(ledger),
            "head": head,
            "ledger_id": doc["ledger_id"],
            "entries": len(doc["entries"]),
            "permits": len(permit_index(doc)),
            "consumed": sum(1 for e in doc["entries"] if e["type"] == "permit-consumed"),
            "revoked_rosters": doc["revoked_rosters"],
            "integrity": "ok",
        }
        if args.permit_id:
            checked = check_consumable(
                doc,
                normalize_permit_id(args.permit_id),
                args.version,
                args.target_sha,
                args.action_kind,
                args.channel,
                args.scope,
            )
            summary["permit"] = {
                "permit_id": args.permit_id,
                "state": checked["state"],
                "consumable": True,
                **checked["tuple"],
            }
    emit(args, "verified", **summary)
    return EXIT_OK


def op_status(args: argparse.Namespace) -> int:
    ledger = Path(args.ledger)
    if not ledger.exists():
        raise LedgerError(f"ledger not found: {ledger}")
    with ledger_lock(ledger, exclusive=False):
        doc = read_ledger(ledger)
        if args.permit_id:
            state = permit_state(doc, normalize_permit_id(args.permit_id))
            emit(args, "status", ledger=str(ledger), permit_id=args.permit_id, **state)
            return EXIT_OK
        table = {}
        for pid in sorted(permit_index(doc)):
            state = permit_state(doc, pid)
            table[pid] = {"state": state["state"], **tuple_of(state["permit"])}
        head = doc["entries"][-1]["digest"] if doc["entries"] else None
        emit(args, "status", ledger=str(ledger), ledger_id=doc["ledger_id"], head=head, permits=table)
    return EXIT_OK


def op_revoke(args: argparse.Namespace) -> int:
    ledger = Path(args.ledger)
    with ledger_lock(ledger, exclusive=True):
        doc = read_ledger(ledger)
        permit_id = normalize_permit_id(args.permit_id)
        state = permit_state(doc, permit_id)
        if state["state"] == "unknown":
            raise PermitRejected(state["reason"])
        if state["state"] == "consumed":
            raise PermitRejected(f"permit {permit_id} already consumed; it cannot be revoked")
        if state["state"] == "revoked":
            raise PermitRejected(f"permit {permit_id} is already revoked")
        append_entry(
            doc,
            {
                "type": "permit-revoked",
                "permit_id": permit_id,
                "revoked_at": args.at or now_iso(),
                "revoked_by": args.revoked_by,
                "reason": args.reason,
            },
        )
        atomic_write_json(ledger, doc)
    emit(args, "revoked", permit_id=permit_id, ledger=str(ledger), reason=args.reason)
    return EXIT_OK


def op_revoke_roster(args: argparse.Namespace) -> int:
    ledger = Path(args.ledger)
    roster_id = args.roster_id.strip()
    if not roster_id:
        raise ValueError("--roster-id must not be empty")
    with ledger_lock(ledger, exclusive=True):
        doc = read_ledger(ledger)
        if roster_id in doc["revoked_rosters"]:
            raise PermitRejected(f"roster {roster_id} is already revoked")
        doc["revoked_rosters"].append(roster_id)
        append_entry(
            doc,
            {
                "type": "roster-revoked",
                "roster_id": roster_id,
                "revoked_at": args.at or now_iso(),
                "revoked_by": args.revoked_by,
                "reason": args.reason,
            },
        )
        verify_chain(doc)
        atomic_write_json(ledger, doc)
    emit(args, "roster-revoked", roster_id=roster_id, ledger=str(ledger), reason=args.reason)
    return EXIT_OK


def emit(args: argparse.Namespace, event: str, **payload: Any) -> None:
    if args.json:
        print(canonical({"event": event, **payload}))
    else:
        parts = [f"{k}={v}" for k, v in payload.items()]
        print(f"{event}: " + " ".join(parts))


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="gc14_release_permits.py",
        description="Single-use GC-14 release action permit ledger (fail closed).",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    issue = sub.add_parser("issue", help="issue a permit bound to (version, sha, kind)")
    issue.add_argument("--ledger", required=True)
    issue.add_argument("--permit-id", required=True)
    issue.add_argument("--version", required=True)
    issue.add_argument("--target-sha", required=True)
    issue.add_argument("--action-kind", required=True, choices=ACTION_KINDS)
    issue.add_argument("--channel", choices=CHANNELS)
    issue.add_argument("--scope", help="object key / script name / channel detail bound to the permit")
    issue.add_argument("--roster-id", help="approval roster that authorises this permit")
    issue.add_argument("--issued-by", required=True, help="controller identity issuing the permit")
    issue.add_argument("--supersedes", help="terminal permit this permit replaces (failure takeover)")
    issue.add_argument("--at", help="ISO timestamp override (deterministic test runs)")
    issue.set_defaults(func=op_issue)

    consume = sub.add_parser("consume", help="consume a permit exactly once")
    consume.add_argument("--ledger", required=True)
    consume.add_argument("--permit-id", required=True)
    consume.add_argument("--version", required=True)
    consume.add_argument("--target-sha", required=True)
    consume.add_argument("--action-kind", required=True, choices=ACTION_KINDS)
    consume.add_argument("--channel", choices=CHANNELS)
    consume.add_argument("--scope")
    consume.add_argument("--consumer", required=True, help="identity performing the action")
    consume.add_argument("--evidence", help="run id / attempt / job id recorded on the receipt")
    consume.add_argument("--at", help="ISO timestamp override (deterministic test runs)")
    consume.add_argument("--expect-head", help="controller-recorded head digest the ledger must end at")
    consume.set_defaults(func=op_consume)

    verify = sub.add_parser("verify", help="verify ledger integrity (and optionally a permit)")
    verify.add_argument("--ledger", required=True)
    verify.add_argument("--permit-id")
    verify.add_argument("--version")
    verify.add_argument("--target-sha")
    verify.add_argument("--action-kind", choices=ACTION_KINDS)
    verify.add_argument("--channel", choices=CHANNELS)
    verify.add_argument("--scope")
    verify.add_argument("--expect-head", help="controller-recorded head digest the ledger must end at")
    verify.set_defaults(func=op_verify)

    status = sub.add_parser("status", help="print permit states without mutating")
    status.add_argument("--ledger", required=True)
    status.add_argument("--permit-id")
    status.set_defaults(func=op_status)

    revoke = sub.add_parser("revoke", help="revoke an unconsumed permit")
    revoke.add_argument("--ledger", required=True)
    revoke.add_argument("--permit-id", required=True)
    revoke.add_argument("--reason", required=True)
    revoke.add_argument("--revoked-by", required=True)
    revoke.add_argument("--at")
    revoke.set_defaults(func=op_revoke)

    roster = sub.add_parser("revoke-roster", help="revoke every unconsumed permit of a roster")
    roster.add_argument("--ledger", required=True)
    roster.add_argument("--roster-id", required=True)
    roster.add_argument("--reason", required=True)
    roster.add_argument("--revoked-by", required=True)
    roster.add_argument("--at")
    roster.set_defaults(func=op_revoke_roster)
    for child in sub.choices.values():
        child.add_argument("--json", action="store_true", help="machine-readable JSON output")
    return parser


def run(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "verify":
            needed = ("version", "target_sha", "action_kind")
            if args.permit_id and any(getattr(args, n) is None for n in needed):
                raise ValueError("--permit-id requires --version, --target-sha and --action-kind")
        return args.func(args)
    except PermitRejected as exc:
        print(f"REJECTED: {exc}", file=sys.stderr)
        return EXIT_REJECTED
    except LedgerError as exc:
        print(f"LEDGER ERROR: {exc}", file=sys.stderr)
        return EXIT_LEDGER
    except ValueError as exc:
        print(f"usage error: {exc}", file=sys.stderr)
        return EXIT_USAGE
    except OSError as exc:
        print(f"ledger I/O error: {exc}", file=sys.stderr)
        return EXIT_LEDGER


if __name__ == "__main__":
    sys.exit(run())
