"""Deterministic safety tests for stale pull-request run cleanup."""

from __future__ import annotations

import importlib.util
import io
import sys
import unittest
from contextlib import redirect_stdout
from datetime import timezone
from pathlib import Path

SCRIPT = Path(__file__).with_name("cancel_stale_pr_runs.py")
SPEC = importlib.util.spec_from_file_location("stale_pr_cleanup", SCRIPT)
stale = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = stale
SPEC.loader.exec_module(stale)

ApiError = stale.ApiError
UnqueuedConflictError = stale.UnqueuedConflictError

A = "a" * 40
B = "b" * 40
NOW = 1_800_000_000.0
CTX = stale.Context("libra-tools/libra", 900, False, 300)


def pull(number, state, sha, closed_at=None):
    return {
        "number": number,
        "state": state,
        "head": {"sha": sha},
        "closed_at": closed_at,
    }


def run(
    run_id=10,
    sha=A,
    branch="fix/example",
    event="pull_request",
    status="queued",
    owner="Lingbou",
):
    result = {
        "id": run_id,
        "head_sha": sha,
        "head_branch": branch,
        "event": event,
        "status": status,
    }
    if owner is not None:
        result["head_repository"] = {"owner": {"login": owner}}
    return result


class Fake:
    def __init__(
        self,
        runs,
        pulls,
        *,
        overflow=False,
        run_states=None,
        cancel_error=None,
        pull_sequences=None,
    ):
        self.runs = list(runs)
        self.pulls = pulls
        self.overflow = overflow
        self.run_states = run_states or {}
        self.cancel_error = cancel_error
        self.pull_sequences = pull_sequences or {}
        self.pull_calls = []
        self.run_calls = []
        self.cancelled = []

    def active_pr_runs(self):
        return stale.RunScan(self.runs, self.overflow)

    def pull_requests(self, owner, branch):
        self.pull_calls.append((owner, branch))
        sequence = self.pull_sequences.get((owner, branch))
        if sequence:
            return sequence.pop(0)
        return self.pulls.get((owner, branch), [])

    def run(self, run_id):
        self.run_calls.append(run_id)
        state = self.run_states.get(run_id)
        if state is None:
            return next(item for item in self.runs if item["id"] == run_id)
        return state

    def cancel(self, run_id):
        self.cancelled.append(run_id)
        if self.cancel_error is not None:
            raise self.cancel_error


def invoke(fake, context=CTX):
    return stale.cleanup(fake, context, now=lambda: NOW)


class DecisionTests(unittest.TestCase):
    def test_open_pull_request_at_run_head_is_kept(self):
        fake = Fake([run()], {("Lingbou", "fix/example"): [pull(1, "open", A)]})
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [])
        self.assertEqual(summary.kept[10], "pull request is open at this head")
        self.assertFalse(summary.failed())

    def test_open_pull_request_newer_head_makes_run_stale(self):
        fake = Fake([run()], {("Lingbou", "fix/example"): [pull(1, "open", B)]})
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [10])
        self.assertEqual(summary.cancelled, [10])

    def test_closed_pull_request_past_grace_is_cancelled(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 301, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
        )
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [10])
        self.assertEqual(summary.cancelled, [10])

    def test_closed_pull_request_inside_grace_is_kept(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 299, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
        )
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [])
        self.assertIn(10, summary.kept)
        self.assertFalse(summary.failed())

    def test_missing_pull_request_is_an_error_without_cancel(self):
        fake = Fake([run()], {})
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [])
        self.assertIn("no pull request found", summary.errors[10])
        self.assertTrue(summary.failed())

    def test_reopened_pull_request_before_cancel_is_kept(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 1000, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {},
            pull_sequences={
                ("Lingbou", "fix/example"): [
                    [pull(1, "closed", A, closed_at)],
                    [pull(1, "open", A)],
                ]
            },
        )
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [])
        self.assertIn(10, summary.kept)
        self.assertFalse(summary.failed())

    def test_run_completed_before_cancel_is_skipped(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 1000, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
            run_states={10: {"id": 10, "status": "completed"}},
        )
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [])
        self.assertIn(10, summary.skipped)

    def test_incomplete_pull_request_metadata_is_an_error(self):
        for candidate in [run(owner=None), run(sha="invalid"), run(branch="")]:
            fake = Fake([candidate], {})
            summary = invoke(fake)
            self.assertEqual(fake.cancelled, [])
            self.assertIn(candidate["id"], summary.errors)
            self.assertTrue(summary.failed())

    def test_non_pr_protected_and_self_runs_are_skipped(self):
        fake = Fake(
            [
                run(1, event="push"),
                run(2, branch="main"),
                run(3, branch="release/1"),
                run(900),
            ],
            {},
        )
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [])
        self.assertEqual(set(summary.skipped), {1, 2, 3, 900})
        self.assertFalse(summary.failed())

    def test_dry_run_reports_without_cancel(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 1000, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
        )
        context = stale.Context("libra-tools/libra", 900, True, 300)
        with redirect_stdout(io.StringIO()):
            summary = invoke(fake, context)
        self.assertEqual(fake.cancelled, [])
        self.assertEqual(summary.would_cancel, [10])

    def test_cancel_error_is_visible(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 1000, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
            cancel_error=ApiError("cancel rejected"),
        )
        summary = invoke(fake)
        self.assertEqual(fake.cancelled, [10])
        self.assertIn("cancel rejected", summary.errors[10])
        self.assertTrue(summary.failed())

    def test_cancel_conflict_after_completion_is_benign(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 1000, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
            run_states={10: {"id": 10, "status": "completed"}},
            cancel_error=UnqueuedConflictError("not queued"),
        )
        summary = invoke(fake)
        self.assertEqual(summary.errors, {})
        self.assertIn(10, summary.skipped)

    def test_generic_409_after_completion_is_benign(self):
        closed_at = stale.datetime.fromtimestamp(NOW - 1000, timezone.utc).isoformat()
        fake = Fake(
            [run()],
            {("Lingbou", "fix/example"): [pull(1, "closed", A, closed_at)]},
            run_states={10: {"id": 10, "status": "completed"}},
            cancel_error=ApiError("cancel conflict: HTTP 409"),
        )
        summary = invoke(fake)
        self.assertEqual(summary.errors, {})
        self.assertIn(10, summary.skipped)

    def test_overflow_is_visible(self):
        fake = Fake([run()], {}, overflow=True)
        summary = invoke(fake)
        self.assertTrue(summary.overflow)
        self.assertTrue(summary.failed())


class ClientPaginationTests(unittest.TestCase):
    class Pages(stale.StalePrClient):
        def __init__(self, run_pages, pull_pages):
            super().__init__("libra-tools/libra")
            self.run_pages = run_pages
            self.pull_pages = pull_pages
            self.paths = []

        def api(self, method, path):
            self.paths.append(path)
            if "/actions/runs?" in path:
                status = path.split("status=")[1].split("&")[0]
                page = int(path.split("&page=")[1])
                pages = self.run_pages[status]
                batch = pages[page - 1] if page <= len(pages) else []
                return {
                    "total_count": len(self.run_pages[status]),
                    "workflow_runs": batch,
                }
            page = int(path.split("&page=")[1])
            return self.pull_pages[page - 1]

    def test_run_pagination_collects_each_active_status(self):
        client = self.Pages(
            {
                "requested": [],
                "waiting": [],
                "pending": [],
                "queued": [[run(i) for i in range(1, 101)], [run(101)]],
                "in_progress": [[run(102)]],
            },
            [[]],
        )
        scan = client.active_pr_runs()
        self.assertEqual(sorted(item["id"] for item in scan.runs), list(range(1, 103)))
        self.assertFalse(scan.overflow)

    def test_pull_pagination_and_encoded_head_query(self):
        client = self.Pages(
            {
                "requested": [],
                "waiting": [],
                "pending": [],
                "queued": [],
                "in_progress": [],
            },
            [
                [pull(number, "closed", A) for number in range(1, 101)],
                [pull(101, "closed", A)],
            ],
        )
        pulls = client.pull_requests("Lingbou", "fix/example")
        self.assertEqual(len(pulls), 101)
        query = next(path for path in client.paths if "/pulls?" in path)
        self.assertIn("head=Lingbou%3Afix%2Fexample", query)

    def test_run_overflow_is_reported(self):
        client = self.Pages(
            {
                "requested": [],
                "waiting": [],
                "pending": [],
                "queued": [[run(i) for i in range(1, 101)] for _ in range(10)],
                "in_progress": [],
            },
            [[]],
        )
        scan = client.active_pr_runs()
        self.assertTrue(scan.overflow)


if __name__ == "__main__":
    unittest.main()
