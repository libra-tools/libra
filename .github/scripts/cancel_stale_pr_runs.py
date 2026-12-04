#!/usr/bin/env python3
"""Cancel active Actions runs whose pull request is closed or superseded.

The scheduled workflow runs from the trusted default branch and never checks
out pull-request code. It uses the Actions API to identify active pull-request
runs, verifies their exact head owner/branch against the pull-request API, and
cancels only runs whose pull request is closed past a grace window or whose
open pull request has advanced to a newer head commit.
"""

from __future__ import annotations

import json
import os
import sys
import time
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from urllib.parse import urlencode

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from cancel_superseded_main_runs import (  # noqa: E402
    ACTIVE_STATUSES,
    ApiError,
    GitHub,
    RateLimitError,
    REPO_RE,
    SHA_RE,
    UnqueuedConflictError,
)

PR_EVENTS = ("pull_request", "pull_request_target")
MAX_PAGES = 10
PAGE_SIZE = 100
DEFAULT_GRACE_SECONDS = 300


@dataclass(frozen=True)
class Context:
    repo: str
    own_run_id: int
    dry_run: bool
    grace_seconds: int


@dataclass(frozen=True)
class RunScan:
    runs: list[dict]
    overflow: bool


@dataclass(frozen=True)
class Decision:
    action: str
    reason: str


@dataclass
class Summary:
    cancelled: list[int] = field(default_factory=list)
    would_cancel: list[int] = field(default_factory=list)
    kept: dict[int, str] = field(default_factory=dict)
    skipped: dict[int, str] = field(default_factory=dict)
    errors: dict[int, str] = field(default_factory=dict)
    overflow: bool = False

    def failed(self) -> bool:
        return self.overflow or bool(self.errors)


class StalePrClient(GitHub):
    """GitHub API client with pagination for runs and pull requests."""

    def active_pr_runs(self) -> RunScan:
        runs: dict[int, dict] = {}
        overflow = False
        for status in ACTIVE_STATUSES:
            for page in range(1, MAX_PAGES + 1):
                query = urlencode({"status": status, "per_page": PAGE_SIZE, "page": page})
                data = self.api("GET", f"{self.base}/actions/runs?{query}")
                if not isinstance(data, dict) or not isinstance(data.get("workflow_runs"), list):
                    raise ApiError("actions run listing returned an invalid payload")
                overflow |= int(data.get("total_count") or 0) > MAX_PAGES * PAGE_SIZE
                batch = data["workflow_runs"]
                for run in batch:
                    if not isinstance(run, dict) or not isinstance(run.get("id"), int):
                        raise ApiError("actions run listing returned an invalid run")
                    runs[run["id"]] = run
                if len(batch) < PAGE_SIZE:
                    break
            else:
                overflow = True
        return RunScan(list(runs.values()), overflow)

    def pull_requests(self, owner: str, branch: str) -> list[dict]:
        pulls: list[dict] = []
        for page in range(1, MAX_PAGES + 1):
            query = urlencode(
                {
                    "state": "all",
                    "head": f"{owner}:{branch}",
                    "per_page": PAGE_SIZE,
                    "page": page,
                }
            )
            data = self.api("GET", f"{self.base}/pulls?{query}")
            if not isinstance(data, list):
                raise ApiError("pull request listing returned an invalid payload")
            for pull in data:
                if not isinstance(pull, dict) or not isinstance(pull.get("number"), int):
                    raise ApiError("pull request listing returned an invalid pull request")
                pulls.append(pull)
            if len(data) < PAGE_SIZE:
                return pulls
        raise ApiError("pull request listing exceeded the safety page cap")


def parse_timestamp(value: object) -> float | None:
    if not isinstance(value, str) or not value:
        return None
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


def head_owner(run: dict) -> str | None:
    repository = run.get("head_repository")
    if not isinstance(repository, dict):
        return None
    owner = repository.get("owner")
    if not isinstance(owner, dict):
        return None
    login = owner.get("login")
    return login if isinstance(login, str) and login else None


def candidate_decision(run: dict, context: Context) -> Decision:
    if run.get("id") == context.own_run_id:
        return Decision("skip", "current cleanup run")
    if run.get("status") not in ACTIVE_STATUSES:
        return Decision("skip", "run is no longer active")
    if run.get("event") not in PR_EVENTS:
        return Decision("skip", "run was not triggered by a pull request")
    branch = run.get("head_branch")
    if not isinstance(branch, str) or not branch:
        return Decision("error", "pull-request run has no head branch")
    if branch == "main" or branch.startswith("release/"):
        return Decision("skip", "protected branch run")
    if not SHA_RE.fullmatch(run.get("head_sha") or ""):
        return Decision("error", "pull-request run has an invalid head SHA")
    if head_owner(run) is None:
        return Decision("error", "pull-request run has no head repository owner")
    return Decision("inspect", "candidate requires pull-request verification")


def classify_pull_requests(
    run_sha: str, pulls: list[dict], now: float, grace_seconds: int
) -> Decision:
    open_heads = {
        pull.get("head", {}).get("sha")
        for pull in pulls
        if pull.get("state") == "open" and isinstance(pull.get("head"), dict)
    }
    if run_sha in open_heads:
        return Decision("keep", "pull request is open at this head")
    if open_heads:
        return Decision("cancel", "open pull request advanced to a newer head")

    closed = [pull for pull in pulls if pull.get("state") == "closed"]
    if not closed:
        return Decision("error", "no pull request found for the run head")
    closed_times = [parse_timestamp(pull.get("closed_at")) for pull in closed]
    if any(value is None for value in closed_times):
        return Decision("error", "closed pull request has no usable close time")
    newest_close = max(value for value in closed_times if value is not None)
    if now - newest_close < grace_seconds:
        return Decision("keep", "pull request closed inside the safety grace window")
    return Decision("cancel", "pull request is closed past the safety grace window")


def run_status(client: object, run_id: int) -> object:
    current = client.run(run_id)
    if not isinstance(current, dict):
        raise ApiError("run lookup returned an invalid payload")
    return current.get("status")


def record(summary: Summary, run_id: int, decision: Decision) -> None:
    if decision.action == "keep":
        summary.kept[run_id] = decision.reason
    elif decision.action == "skip":
        summary.skipped[run_id] = decision.reason
    elif decision.action == "error":
        summary.errors[run_id] = decision.reason


def cleanup(client: object, context: Context, now=time.time) -> Summary:
    summary = Summary()
    scan = client.active_pr_runs()
    summary.overflow = scan.overflow
    for run in scan.runs:
        run_id = run["id"]
        candidate = candidate_decision(run, context)
        if candidate.action != "inspect":
            record(summary, run_id, candidate)
            continue
        owner = head_owner(run)
        branch = run["head_branch"]
        run_sha = run["head_sha"]
        try:
            pulls = client.pull_requests(owner, branch)
            decision = classify_pull_requests(run_sha, pulls, now(), context.grace_seconds)
            if decision.action != "cancel":
                record(summary, run_id, decision)
                continue

            if run_status(client, run_id) not in ACTIVE_STATUSES:
                record(summary, run_id, Decision("skip", "run completed before cancellation"))
                continue
            confirmed = classify_pull_requests(
                run_sha,
                client.pull_requests(owner, branch),
                now(),
                context.grace_seconds,
            )
            if confirmed.action != "cancel":
                record(summary, run_id, confirmed)
                continue
            if context.dry_run:
                summary.would_cancel.append(run_id)
                print(f"would_cancel run_id={run_id} reason={confirmed.reason}")
                continue
            try:
                client.cancel(run_id)
            except ApiError as error:
                if "HTTP 409" not in str(error) and not isinstance(error, UnqueuedConflictError):
                    raise
                if run_status(client, run_id) in ACTIVE_STATUSES:
                    summary.errors[run_id] = "cancel conflicted while the run stayed active"
                else:
                    summary.skipped[run_id] = "run completed before cancellation"
                continue
            summary.cancelled.append(run_id)
            print(f"cancel_requested run_id={run_id} reason={confirmed.reason}")
        except RateLimitError:
            raise
        except ApiError as error:
            summary.errors[run_id] = str(error)
    return summary


def parse_bool(value: str) -> bool:
    normalized = value.strip().lower()
    if normalized in {"1", "true", "yes", "on"}:
        return True
    if normalized in {"0", "false", "no", "off", ""}:
        return False
    raise ValueError(f"invalid boolean value: {value!r}")


def main() -> int:
    repo = os.environ.get("LIBRA_REPO", "")
    if not REPO_RE.fullmatch(repo):
        print("cleanup failed: LIBRA_REPO must be owner/name", file=sys.stderr)
        return 1
    try:
        own_run_id = int(os.environ.get("LIBRA_SELF_RUN_ID", "0"))
        grace_seconds = int(
            os.environ.get("LIBRA_STALE_GRACE_SECONDS", str(DEFAULT_GRACE_SECONDS))
        )
        dry_run = parse_bool(os.environ.get("LIBRA_DRY_RUN", "false"))
    except ValueError as error:
        print(f"cleanup failed: {error}", file=sys.stderr)
        return 1
    if own_run_id <= 0 or grace_seconds < 0:
        print("cleanup failed: invalid run id or grace window", file=sys.stderr)
        return 1

    context = Context(repo, own_run_id, dry_run, grace_seconds)
    try:
        summary = cleanup(StalePrClient(repo), context)
    except (ApiError, RateLimitError) as error:
        print(f"cleanup failed: {error}", file=sys.stderr)
        return 1

    print(
        json.dumps(
            {
                "cancelled": sorted(summary.cancelled),
                "would_cancel": sorted(summary.would_cancel),
                "kept": {str(key): value for key, value in sorted(summary.kept.items())},
                "skipped": {str(key): value for key, value in sorted(summary.skipped.items())},
                "errors": {str(key): value for key, value in sorted(summary.errors.items())},
                "overflow": summary.overflow,
            },
            sort_keys=True,
        )
    )
    return 1 if summary.failed() else 0


if __name__ == "__main__":
    raise SystemExit(main())
