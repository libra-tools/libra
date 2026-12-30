"""GC-14 release permit ledger tests (SQR-471).

Run with ``pytest -v tests/test_gc14_release_permits.py`` or directly
(``python3 tests/test_gc14_release_permits.py`` runs the same cases).
"""

from __future__ import annotations

import contextlib
import errno
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

# The permit tool lives beside its test in ``tests/`` and is imported from there.
SCRIPT = Path(__file__).resolve().parent / "gc14_release_permits.py"
sys.path.insert(0, str(SCRIPT.parent))
import gc14_release_permits as permits  # noqa: E402

SHA = "a783f7912a29d550b9771e6b06d9b8e97825a11f"
OTHER_SHA = "b783f7912a29d550b9771e6b06d9b8e97825a11f"


def run(*argv: str) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(SCRIPT), *argv], capture_output=True, text=True)


class LedgerHarness(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="gc14-permits-")
        self.addCleanup(self.scratch.cleanup)
        self.ledger = Path(self.scratch.name) / "ledger.json"
        self.extra_files_before = set(os.listdir(self.scratch.name))

    def _run(self, verb, pid, kw, *extra, argv_extra=()):
        version = kw.get("version", "0.30.812" if verb == "issue" else "v0.30.812")
        kind = kw.get("kind", "release-publish")
        channel = kw.get("channel", "stable")
        argv = [verb, "--ledger", str(self.ledger), "--permit-id", pid, "--version", version, "--target-sha", kw.get("sha", SHA), "--action-kind", kind, "--json"]
        if verb == "issue":
            argv += ["--issued-by", "controller"]
        else:
            argv += ["--consumer", kw.get("consumer", "job")]
        if channel:
            argv += ["--channel", channel]
        return run(*argv, *extra, *argv_extra)

    def issue(self, *extra, pid="rel-1", **kw):
        return self._run("issue", pid, kw, *extra)

    def consume(self, *extra, pid="rel-1", **kw):
        return self._run("consume", pid, kw, *extra)

    def status(self, pid=None):
        argv = ["status", "--ledger", str(self.ledger), "--json"]
        if pid:
            argv += ["--permit-id", pid]
        return json.loads(run(*argv).stdout)

    def head(self):
        return self.status()["head"]

    def verify(self, pid, *extra, channel="stable", scope=None):
        argv = ["verify", "--ledger", str(self.ledger), "--permit-id", pid, "--version", "v0.30.812", "--target-sha", SHA, "--action-kind", "release-publish"]
        if channel:
            argv += ["--channel", channel]
        if scope:
            argv += ["--scope", scope]
        return run(*argv, *extra)

    def bytes(self) -> bytes:
        return self.ledger.read_bytes()

    def scratch_names(self):
        return set(os.listdir(self.scratch.name)) - self.extra_files_before


class HappyPathTest(LedgerHarness):
    def test_issue_consume_and_status(self):
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(self.status("rel-1")["state"], "issued")
        consumed = self.consume()
        self.assertEqual(consumed.returncode, 0, consumed.stderr)
        receipt = json.loads(consumed.stdout)["receipt"]
        self.assertEqual(receipt["permit_id"], "rel-1")
        self.assertEqual(receipt["target_sha"], SHA)
        self.assertEqual(receipt["version"], "v0.30.812")
        self.assertEqual(receipt["channel"], "stable")
        self.assertEqual(self.status("rel-1")["state"], "consumed")
        self.assertEqual(run("verify", "--ledger", str(self.ledger)).returncode, 0)

    def test_version_without_v_prefix_is_normalised(self):
        self.assertEqual(self.issue(version="1.2.3", kind="tag-create", channel="").returncode, 0)
        self.assertEqual(self.consume(version="v1.2.3", kind="tag-create", channel="").returncode, 0)

    def test_receipts_are_deterministic(self):
        """Same permit + same consume inputs => same receipt digest in two independent ledgers."""
        other = Path(self.scratch.name) / "other.json"
        digests = []
        for ledger in (self.ledger, other):
            for argv in (
                ["issue", "--ledger", str(ledger), "--permit-id", "p", "--version", "1.0.0", "--target-sha", SHA, "--action-kind", "tag-create", "--issued-by", "ctl", "--at", "2026-01-01T00:00:00Z"],
                ["consume", "--ledger", str(ledger), "--permit-id", "p", "--version", "1.0.0", "--target-sha", SHA, "--action-kind", "tag-create", "--consumer", "job", "--at", "2026-01-02T00:00:00Z", "--json"],
            ):
                self.assertEqual(run(*argv).returncode, 0)
            doc = json.loads(ledger.read_text())
            digests.append(doc["entries"][-1]["receipt_digest"])
        self.assertEqual(digests[0], digests[1])

    def test_consume_leaves_no_temp_files_and_creates_lock(self):
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(self.consume().returncode, 0)
        names = set(os.listdir(self.scratch.name))
        self.assertEqual(names - self.extra_files_before, {"ledger.json", "ledger.json.lock"})
        self.assertEqual(oct(self.ledger.stat().st_mode & 0o777), "0o600")

    def test_concurrent_consumers_exactly_one_wins(self):
        self.assertEqual(self.issue().returncode, 0)
        argv = [sys.executable, str(SCRIPT), "consume", "--ledger", str(self.ledger), "--permit-id", "rel-1", "--version", "v0.30.812", "--target-sha", SHA, "--action-kind", "release-publish", "--channel", "stable", "--consumer", "racer", "--json"]
        procs = [subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for _ in range(8)]
        codes = sorted(p.wait() for p in procs)
        self.assertEqual(codes.count(0), 1, codes)
        self.assertEqual(codes.count(3), 7, codes)
        self.assertEqual(len([e for e in json.loads(self.ledger.read_text())["entries"] if e["type"] == "permit-consumed"]), 1)


class ReplayAndMismatchTest(LedgerHarness):
    def setUp(self):
        super().setUp()
        self.assertEqual(self.issue().returncode, 0)

    def test_replaying_consumed_permit_fails_closed_and_leaves_ledger_unchanged(self):
        self.assertEqual(self.consume().returncode, 0)
        before = self.bytes()
        replay = self.consume(consumer="other-job")
        self.assertEqual(replay.returncode, 3)
        self.assertIn("replay refused", replay.stderr)
        self.assertEqual(self.bytes(), before)

    def test_changed_target_sha_fails_closed(self):
        result = self.consume(sha=OTHER_SHA)
        self.assertEqual(result.returncode, 3)
        self.assertIn("target_sha", result.stderr)
        self.assertEqual(self.status("rel-1")["state"], "issued")

    def test_changed_version_fails_closed(self):
        self.assertEqual(self.consume(version="v0.30.813").returncode, 3)

    def test_changed_action_kind_fails_closed(self):
        self.assertEqual(self.consume(kind="gh-release-create", channel="").returncode, 3)

    def test_changed_channel_fails_closed(self):
        self.assertEqual(self.consume(channel="beta").returncode, 3)

    def test_editing_target_sha_in_the_file_after_issuance_breaks_integrity(self):
        doc = json.loads(self.ledger.read_text())
        doc["entries"][0]["target_sha"] = OTHER_SHA
        self.ledger.write_text(json.dumps(doc))
        tampered = self.consume(sha=OTHER_SHA)
        self.assertEqual(tampered.returncode, 4)
        self.assertIn("integrity", tampered.stderr)
        self.assertEqual(self.consume().returncode, 4)

    def test_truncated_ledger_fails_against_recorded_head(self):
        self.assertEqual(self.consume().returncode, 0)
        head = json.loads(self.ledger.read_text())["entries"][-1]["digest"]
        doc = json.loads(self.ledger.read_text())
        doc["entries"] = doc["entries"][:-1]
        self.ledger.write_text(json.dumps(doc))
        self.assertEqual(self.consume(consumer="re-entry").returncode, 0, "without the recorded head a truncated tail is indistinguishable")
        truncated = Path(self.scratch.name) / "truncated.json"
        doc["entries"] = doc["entries"][:-1]
        truncated.write_text(json.dumps(doc))
        verify = run("verify", "--ledger", str(truncated), "--expect-head", head)
        self.assertEqual(verify.returncode, 4)
        self.assertIn("truncated", verify.stderr)

    def test_verify_without_consuming_reports_consumable(self):
        result = self.verify("rel-1", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(json.loads(result.stdout)["permit"]["consumable"])
        self.assertEqual(self.status("rel-1")["state"], "issued", "verify must not consume")

    def test_verify_after_consume_reports_rejected(self):
        self.assertEqual(self.consume().returncode, 0)
        result = self.verify("rel-1")
        self.assertEqual(result.returncode, 3)

    def test_omitting_channel_on_channelled_action_fails_closed_in_verify_and_consume(self):
        """P1-07: a channelled permit must not inherit its channel from the ledger."""
        before = self.bytes()
        verified = self.verify("rel-1", channel=None)
        self.assertEqual(verified.returncode, 3, verified.stderr)
        self.assertIn("requires --channel", verified.stderr)
        consumed = self.consume(channel="")
        self.assertEqual(consumed.returncode, 3, consumed.stderr)
        self.assertIn("requires --channel", consumed.stderr)
        self.assertEqual(self.bytes(), before)
        self.assertEqual(self.status("rel-1")["state"], "issued")


class ScopeBindingTest(LedgerHarness):
    """P1-07: ``scope`` is part of the permit tuple and is never defaulted."""

    def issue_scoped(self, pid, scope):
        result = self.issue(pid=pid, *("--scope", scope))
        self.assertEqual(result.returncode, 0, result.stderr)
        return self.bytes()

    def test_omitting_scope_on_scoped_permit_fails_consume_and_verify(self):
        for pid, scope in (("put-install.sh", "install.sh"), ("put-install.ps1", "install.ps1")):
            with self.subTest(scope=scope):
                before = self.issue_scoped(pid, scope)
                consumed = self.consume(pid=pid)  # no --scope at all
                self.assertEqual(consumed.returncode, 3, consumed.stderr)
                self.assertIn("scope", consumed.stderr)
                self.assertIn(f"issued={scope!r}", consumed.stderr)
                self.assertEqual(self.bytes(), before, "rejected consume must not mutate the ledger")
                verified = self.verify(pid, scope=None)
                self.assertEqual(verified.returncode, 3, verified.stderr)
                self.assertIn("scope", verified.stderr)
                self.assertEqual(self.bytes(), before)
                self.assertEqual(self.status(pid)["state"], "issued")

    def test_empty_scope_on_scoped_permit_fails_consume(self):
        before = self.issue_scoped("put", "install.ps1")
        self.assertEqual(self.consume(pid="put", *("--scope", "")).returncode, 3)
        self.assertEqual(self.bytes(), before)

    def test_wrong_scope_fails_consume(self):
        before = self.issue_scoped("put", "install.ps1")
        wrong = self.consume(pid="put", *("--scope", "install.sh"))
        self.assertEqual(wrong.returncode, 3, wrong.stderr)
        self.assertIn("scope", wrong.stderr)
        self.assertEqual(self.bytes(), before)
        self.assertEqual(self.status("put")["state"], "issued")

    def test_matching_explicit_scope_consumes_and_writes_exact_receipt(self):
        self.issue_scoped("put", "install.ps1")
        result = self.consume(*("--scope", "install.ps1", "--evidence", "run-42", "--json"), pid="put", consumer="publisher")
        self.assertEqual(result.returncode, 0, result.stderr)
        receipt = json.loads(result.stdout)["receipt"]
        issued = json.loads(self.ledger.read_text())["entries"][0]
        self.assertEqual(receipt["permit_id"], "put")
        self.assertEqual(receipt["scope"], "install.ps1")
        self.assertEqual(receipt["channel"], "stable")
        self.assertEqual(receipt["consumer"], "publisher")
        self.assertEqual(receipt["evidence"], "run-42")
        self.assertEqual(permits.tuple_of(receipt), permits.tuple_of(issued), "receipt binds exactly the issued tuple")
        self.assertEqual(receipt["permit_digest"], issued["digest"])
        self.assertEqual(receipt["receipt_digest"], permits.receipt_digest(receipt))
        self.assertEqual(json.loads(self.ledger.read_text())["entries"][-1], receipt)
        self.assertEqual(self.status("put")["state"], "consumed")
        self.assertEqual(self.verify("put", "--scope", "install.ps1").returncode, 3, "consumed permit is no longer consumable")

    def test_unscoped_permit_still_consumes_without_scope(self):
        """A permit issued without ``--scope`` binds scope=None and matches an omitted flag."""
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(self.consume().returncode, 0)
        self.assertEqual(self.verify("rel-1", scope="install.sh").returncode, 3, "a stray --scope must not match an unscoped permit")


class ConsumeExpectHeadTest(LedgerHarness):
    """P1-08: ``consume --expect-head`` fails closed before any mutation."""

    def test_stale_expect_head_on_consume_fails_closed_with_zero_mutation(self):
        self.assertEqual(self.issue().returncode, 0)
        stale_head = self.head()
        self.assertEqual(self.issue(pid="rel-2", kind="tag-create", channel="").returncode, 0)
        current_head = self.head()
        self.assertNotEqual(stale_head, current_head)
        before = self.bytes()
        result = self.consume(*("--expect-head", stale_head), "--json")
        self.assertEqual(result.returncode, 4, result.stderr)
        self.assertIn("head", result.stderr)
        self.assertEqual(result.stdout, "", "no receipt may be emitted")
        self.assertEqual(self.bytes(), before)
        self.assertEqual(self.status("rel-1")["state"], "issued")
        self.assertEqual(self.scratch_names(), {"ledger.json", "ledger.json.lock"})
        # The recorded current head is accepted and the permit is consumed exactly once.
        ok = self.consume(*("--expect-head", current_head), "--json")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(self.status("rel-1")["state"], "consumed")

    def test_expect_head_mismatch_on_empty_ledger_head_is_reported(self):
        doc = permits.new_ledger()
        self.ledger.write_text(json.dumps(doc))
        before = self.bytes()
        result = self.consume(*("--expect-head", "0" * 64))
        self.assertEqual(result.returncode, 4)
        self.assertIn("None", result.stderr)
        self.assertEqual(self.bytes(), before)


class DurabilityTest(LedgerHarness):
    """P1-08: a failed directory fsync must never surface as a successful consume."""

    def _consume_in_process(self, fsync):
        argv = ["consume", "--ledger", str(self.ledger), "--permit-id", "rel-1", "--version", "v0.30.812", "--target-sha", SHA, "--action-kind", "release-publish", "--channel", "stable", "--consumer", "job", "--json"]
        out = io.StringIO()
        with mock.patch.object(permits.os, "fsync", fsync), contextlib.redirect_stdout(out):
            code = permits.run(argv)
        return code, out.getvalue()

    def test_directory_fsync_failure_fails_closed_without_emitting_receipt(self):
        self.assertEqual(self.issue().returncode, 0)
        real_fsync = os.fsync
        calls = []

        def failing_dir_fsync(fd):
            calls.append(fd)
            if len(calls) == 1:  # file-content fsync succeeds; the directory fsync fails
                return real_fsync(fd)
            raise OSError(errno.EIO, "simulated directory fsync failure")

        code, stdout = self._consume_in_process(failing_dir_fsync)
        self.assertEqual(code, permits.EXIT_LEDGER, "durability failure must not exit 0")
        self.assertGreaterEqual(len(calls), 2)
        self.assertEqual(stdout, "", "no `consumed` receipt may be emitted")
        # No partial state: no temp files, the ledger is complete JSON with an intact chain.
        self.assertEqual(self.scratch_names(), {"ledger.json", "ledger.json.lock"})
        doc = json.loads(self.ledger.read_text())
        permits.verify_chain(doc)
        # Fail-closed direction: the file rename preceded the failed sync, so the
        # receipt is on disk and a retry is refused as a replay (never a double consume).
        self.assertEqual(self.status("rel-1")["state"], "consumed")
        self.assertEqual(self.consume(consumer="retry").returncode, 3)
        self.assertEqual(self._consume_in_process(real_fsync)[0], 3, "unpatched fsync: still a replay")

    def test_file_fsync_failure_leaves_ledger_untouched(self):
        self.assertEqual(self.issue().returncode, 0)
        before = self.bytes()

        def always_failing(fd):
            raise OSError(errno.EIO, "simulated fsync failure")

        code, stdout = self._consume_in_process(always_failing)
        self.assertEqual(code, permits.EXIT_LEDGER)
        self.assertEqual(stdout, "")
        self.assertEqual(self.bytes(), before)
        self.assertEqual(self.scratch_names(), {"ledger.json", "ledger.json.lock"})


class IssuanceRulesTest(LedgerHarness):
    def test_duplicate_permit_id_rejected(self):
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(self.issue(pid="rel-1").returncode, 3)

    def test_one_live_permit_per_action(self):
        self.assertEqual(self.issue().returncode, 0)
        second = self.issue(pid="rel-2")
        self.assertEqual(second.returncode, 3)
        self.assertIn("already permitted", second.stderr)

    def test_replacement_requires_explicit_supersedes_of_terminal_permit(self):
        self.assertEqual(self.issue().returncode, 0)
        live = self.issue(pid="rel-2", *("--supersedes", "rel-1"))
        self.assertEqual(live.returncode, 3, "a live permit cannot be superseded")
        self.assertEqual(run("revoke", "--ledger", str(self.ledger), "--permit-id", "rel-1", "--reason", "roster withdrawn", "--revoked-by", "ctl").returncode, 0)
        replacement = self.issue(pid="rel-2", *("--supersedes", "rel-1"))
        self.assertEqual(replacement.returncode, 0, replacement.stderr)
        self.assertEqual(self.consume(pid="rel-2").returncode, 0)
        self.assertEqual(self.consume(pid="rel-1").returncode, 3)

    def test_supersedes_must_bind_the_same_tuple(self):
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(run("revoke", "--ledger", str(self.ledger), "--permit-id", "rel-1", "--reason", "x", "--revoked-by", "ctl").returncode, 0)
        result = self.issue(pid="rel-2", sha=OTHER_SHA, *("--supersedes", "rel-1"))
        self.assertEqual(result.returncode, 3)
        self.assertIn("different tuple", result.stderr)

    def test_revoked_permit_cannot_be_consumed(self):
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(run("revoke", "--ledger", str(self.ledger), "--permit-id", "rel-1", "--reason", "withdrawn", "--revoked-by", "ctl").returncode, 0)
        self.assertEqual(self.status("rel-1")["state"], "revoked")
        self.assertEqual(self.consume().returncode, 3)

    def test_revoked_roster_blocks_every_member_permit(self):
        self.assertEqual(self.issue(*("--roster-id", "first")).returncode, 0)
        self.assertEqual(run("revoke-roster", "--ledger", str(self.ledger), "--roster-id", "first", "--reason", "withdrawn", "--revoked-by", "ctl").returncode, 0)
        self.assertEqual(self.status("rel-1")["state"], "roster-revoked")
        self.assertEqual(self.consume().returncode, 3)
        late = run("issue", "--ledger", str(self.ledger), "--permit-id", "late", "--version", "1.0.0", "--target-sha", SHA, "--action-kind", "website-deploy", "--issued-by", "ctl", "--roster-id", "first")
        self.assertEqual(late.returncode, 3)

    def test_consumed_permit_cannot_be_revoked(self):
        self.assertEqual(self.issue().returncode, 0)
        self.assertEqual(self.consume().returncode, 0)
        self.assertEqual(run("revoke", "--ledger", str(self.ledger), "--permit-id", "rel-1", "--reason", "x", "--revoked-by", "ctl").returncode, 3)


class InputValidationTest(LedgerHarness):
    def test_release_publish_requires_channel(self):
        result = run("issue", "--ledger", str(self.ledger), "--permit-id", "p", "--version", "1.0.0", "--target-sha", SHA, "--action-kind", "release-publish", "--issued-by", "ctl")
        self.assertEqual(result.returncode, 2)
        result = run("issue", "--ledger", str(self.ledger), "--permit-id", "p", "--version", "1.0.0", "--target-sha", SHA, "--action-kind", "tag-create", "--issued-by", "ctl", "--channel", "beta")
        self.assertEqual(result.returncode, 2)

    def test_bad_inputs_are_usage_errors_without_creating_ledger(self):
        for version, sha, pid in (("not-semver", SHA, "p"), ("1.0.0", "deadbeef", "p"), ("1.0.0", SHA, "bad id with spaces")):
            result = run("issue", "--ledger", str(self.ledger), "--permit-id", pid, "--version", version, "--target-sha", sha, "--action-kind", "tag-create", "--issued-by", "ctl")
            self.assertEqual(result.returncode, 2, result.stderr)
        self.assertFalse(self.ledger.exists())

    def test_missing_ledger_is_an_error_not_a_silent_create(self):
        self.assertEqual(self.consume().returncode, 4)
        self.assertFalse(self.ledger.exists())

    def test_corrupt_json_is_ledger_error(self):
        self.ledger.write_text("{not json")
        self.assertEqual(run("status", "--ledger", str(self.ledger)).returncode, 4)


class DirectModuleTest(unittest.TestCase):
    """In-process checks of the primitives the CLI relies on."""

    def test_atomic_write_is_replace_not_rewrite(self):
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / "ledger.json"
            permits.atomic_write_json(path, {"a": 1})
            first_inode = path.stat().st_ino
            permits.atomic_write_json(path, {"a": 2})
            self.assertEqual(json.loads(path.read_text()), {"a": 2})
            if os.name == "posix":
                self.assertNotEqual(path.stat().st_ino, first_inode, "os.replace must swap the inode")

    def test_check_consumable_rejects_tuple_mismatch(self):
        doc = permits.new_ledger()
        permits.append_entry(doc, {"type": "permit-issued", "permit_id": "p", "version": "v1.0.0", "target_sha": SHA, "action_kind": "tag-create", "channel": None, "scope": None, "roster_id": None, "issued_at": "t", "issued_by": "c", "supersedes": None})
        with self.assertRaises(permits.PermitRejected):
            permits.check_consumable(doc, "p", "1.0.0", OTHER_SHA, "tag-create", None, None)
        ok = permits.check_consumable(doc, "p", "1.0.0", SHA, "tag-create", None, None)
        self.assertEqual(ok["tuple"]["target_sha"], SHA)

    def test_check_consumable_never_defaults_scope_or_channel_from_the_permit(self):
        doc = permits.new_ledger()
        permits.append_entry(doc, {"type": "permit-issued", "permit_id": "p", "version": "v1.0.0", "target_sha": SHA, "action_kind": "release-publish", "channel": "beta", "scope": "install.ps1", "roster_id": None, "issued_at": "t", "issued_by": "c", "supersedes": None})
        for label, channel, scope in (("scope", "beta", None), ("empty scope", "beta", ""), ("channel", None, "install.ps1"), ("both", None, None)):
            with self.subTest(omitted=label), self.assertRaises(permits.PermitRejected):
                permits.check_consumable(doc, "p", "1.0.0", SHA, "release-publish", channel, scope)
        with self.assertRaisesRegex(permits.PermitRejected, "requires --channel"):
            permits.check_consumable(doc, "p", "1.0.0", SHA, "release-publish", None, "install.ps1")
        exact = permits.check_consumable(doc, "p", "1.0.0", SHA, "release-publish", "beta", "install.ps1")
        self.assertEqual(exact["tuple"]["scope"], "install.ps1")

    def test_atomic_write_json_propagates_directory_fsync_failure(self):
        if os.name != "posix":
            self.skipTest("directory fsync is POSIX-only")
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / "ledger.json"
            real_fsync = os.fsync
            calls = []

            def failing_dir_fsync(fd):
                calls.append(fd)
                if len(calls) == 1:
                    return real_fsync(fd)
                raise OSError(errno.EIO, "simulated directory fsync failure")

            with mock.patch.object(permits.os, "fsync", failing_dir_fsync):
                with self.assertRaises(permits.LedgerError) as caught:
                    permits.atomic_write_json(path, {"a": 1})
            self.assertIsInstance(caught.exception.__cause__, OSError)
            self.assertEqual(sorted(os.listdir(scratch)), ["ledger.json"], "no temp file may be left behind")
            self.assertEqual(json.loads(path.read_text()), {"a": 1}, "the replaced file itself is complete, not partial")
            permits.atomic_write_json(path, {"a": 2})  # a healthy fsync still succeeds
            self.assertEqual(json.loads(path.read_text()), {"a": 2})

    def test_verify_chain_detects_reordering(self):
        doc = permits.new_ledger()
        for pid in ("a", "b"):
            permits.append_entry(doc, {"type": "permit-issued", "permit_id": pid, "version": "v1.0.0", "target_sha": SHA, "action_kind": "tag-create", "channel": None, "scope": None, "roster_id": None, "issued_at": "t", "issued_by": "c", "supersedes": None})
        doc["entries"].reverse()
        with self.assertRaises(permits.PermitRejected):
            permits.verify_chain(doc)


if __name__ == "__main__":
    unittest.main(verbosity=2)
