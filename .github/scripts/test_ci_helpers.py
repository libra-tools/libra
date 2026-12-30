"""Exercise the base.yml helpers with isolated runner fixtures."""

from contextlib import redirect_stderr, redirect_stdout, suppress
from io import StringIO
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
from textwrap import dedent
import time
import unittest
from unittest.mock import patch

import audit_ci_coverage_parity as parity
import plan_ci_matrix as planner

SCRIPTS = Path(__file__).resolve().parent
THREAD_KEYS = ("CARGO_BUILD_JOBS", "NEXTEST_TEST_THREADS", "RUST_TEST_THREADS")


class RunnerTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="ci-helper-test-", dir=parity.ROOT)
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.github_env = self.root / "github.env"
        self.env = {"PATH": os.environ["PATH"], "GITHUB_ENV": str(self.github_env)}

    def stub(self, name, body):
        path = self.root / name
        path.write_text("#!/usr/bin/env bash\nset -eu\n" + dedent(body), encoding="utf-8")
        path.chmod(0o755)
        return str(path)

    def run_helper(self, script, *args, **overrides):
        env = {**self.env, **overrides}
        self.github_env.write_text("", encoding="utf-8")
        result = subprocess.run([str(SCRIPTS / script), *args], cwd=self.root, env=env,
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        exported = dict(line.split("=", 1) for line in self.github_env.read_text().splitlines())
        return exported, result.stdout


class CargoTargetTest(RunnerTest):
    def setUp(self):
        super().setUp()
        self.workspace = self.root / "libra" / "libra"
        (self.workspace / "src").mkdir(parents=True)
        for name in ("Cargo.toml", "Cargo.lock", "build.rs", "src/cli.rs"):
            (self.workspace / name).touch()
        self.runner_temp = self.root / "runner temp"
        self.runner_temp.mkdir()
        self.cache = self.workspace.parent / ".lct"
        self.target = self.cache / "p" / "sqlite"
        self.ephemeral = self.runner_temp / "libra-ephemeral-target-sqlite"
        self.env.update(
            GITHUB_WORKSPACE=str(self.workspace), RUNNER_TEMP=str(self.runner_temp),
            GITHUB_EVENT_NAME="push", GITHUB_REF="refs/heads/main", LIBRA_IS_FORK_PR="false",
            LIBRA_CI_CYGPATH_CMD="no-cygpath-for-tests",
            LIBRA_CI_DF_CMD=self.stub("df", '''
                [[ $1 == -Pk && $2 == -- ]]
                echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
                echo "mock 50000000 10000 ${MOCK_FREE_KIB:-30000000} 1% /"
            '''),
            PATH=f"{self.root}{os.pathsep}{self.env['PATH']}",
        )
        self.stub("rustc", '''
            [[ $# == 1 && $1 == -Vv ]]
            printf 'rustc 1.99.0\ncommit-hash: %s\nhost: test-host\n' "${MOCK_RUSTC_HASH:-original}"
        ''')

    def cache_helper(self, phase="prepare", lane="sqlite", **env):
        exported, output = self.run_helper("setup-cargo-target-dir.sh", phase, lane, **env)
        self.assertEqual(exported["CARGO_INCREMENTAL"], "0")
        self.assertRegex(output, rf"cargo_target_cache runner=\S+ trust=\S+ lane={lane} "
                                 r"cache_hit=\w+ lane_mib=\d+ cache_root_mib=\d+ disk_free_gib=\S+")
        return exported, output

    def test_protected_push_and_schedule(self):
        for event in ("push", "schedule"):
            for branch in ("main", "release/0.31/rc1"):
                with self.subTest(event=event, branch=branch):
                    exported, output = self.cache_helper(GITHUB_EVENT_NAME=event,
                                                         GITHUB_REF=f"refs/heads/{branch}")
                    self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.target))
                    self.assertIn("trust=p ", output)

    def test_internal_pr_and_feature_dispatch(self):
        for event, ref in (("pull_request", "refs/pull/23/merge"),
                           ("workflow_dispatch", "refs/heads/feat/x")):
            with self.subTest(event=event, ref=ref):
                exported, output = self.cache_helper(GITHUB_EVENT_NAME=event, GITHUB_REF=ref)
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.cache / "i" / "sqlite"))
                self.assertIn("trust=i ", output)
                self.assertFalse((self.cache / "p").exists())

    def test_untrusted_or_missing_context_uses_ephemeral_and_cleans_up(self):
        cases = (
            ("pull_request", "refs/pull/23/merge", "true", False),
            ("pull_request_target", "refs/heads/main", "false", True),
            ("push", "refs/heads/feature", "false", True),
            ("schedule", "refs/heads/feature", "false", True),
            ("schedule", "refs/heads/release/../main", "false", True),
            ("merge_group", "refs/heads/gh-readonly-queue/main/pr-23-deadbeef", "false", True),
            ("merge_group", "refs/heads/main", "false", True),
            ("workflow_dispatch", "refs/heads/main", "false", True),
            ("workflow_dispatch", "refs/heads/release/0.31/rc1", "false", True),
            ("workflow_dispatch", "refs/tags/v1", "false", True),
            ("workflow_dispatch", "", "false", True),
            ("pull_request", "refs/pull/23/merge", "", True),
            ("pull_request", "", "false", True),
            ("", "refs/heads/main", "false", True),
        )
        for event, ref, fork, warn in cases:
            with self.subTest(event=event, ref=ref, fork=fork):
                env = dict(GITHUB_EVENT_NAME=event, GITHUB_REF=ref, LIBRA_IS_FORK_PR=fork)
                exported, output = self.cache_helper(**env)
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.ephemeral))
                self.assertEqual("::warning::" in output, warn)
                self.assertFalse(self.cache.exists())
                (self.ephemeral / "artifact").touch()
                self.cache_helper("post", **env, LIBRA_CI_EPHEMERAL_LANE=exported["LIBRA_CI_EPHEMERAL_LANE"])
                self.assertFalse(self.ephemeral.exists())

    def test_feature_gate_lanes_are_persistent(self):
        for lane in ("sg", "rg"):
            with self.subTest(lane=lane):
                expected = self.cache / "p" / lane
                exported, _ = self.cache_helper(lane=lane)
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(expected))
                self.cache_helper("post", lane=lane)
                self.assertTrue(expected.is_dir())

    def test_disk_sampler_reports_low_water_mark_and_preserves_test_failure(self):
        self.cache_helper(lane="sg")
        gate_target = self.cache / "p" / "sg" / "base"
        run_script = self.runner_temp / "step script.sh"
        run_script.write_text('touch "$CARGO_TARGET_DIR/low"\nexit 42\n', encoding="utf-8")
        df = self.stub("sample-df", '''
            [[ $1 == -Pk && $2 == -- ]]
            free=30000000
            if [[ -f $3/low ]]; then free=10485760; fi
            echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
            echo "mock 50000000 10000 $free 1% /"
        ''')
        env = dict(self.env, CARGO_TARGET_DIR=str(gate_target), LIBRA_CI_DF_CMD=df)
        command = shlex.split(parity.SAMPLER_SHELL.format(run_script))
        result = subprocess.run(command, cwd=parity.ROOT, env=env, capture_output=True, text=True, timeout=5)
        self.assertEqual(result.returncode, 42, result.stdout + result.stderr)
        self.assertIn("min_disk_free_gib=10.00 crossed_20_gib=true", result.stdout)
        self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])

    def test_disk_sampler_forwards_wrapper_only_cancellation_and_reaps_processes(self):
        self.cache_helper(lane="sg")
        real_sleep = shutil.which("sleep")
        self.assertIsNotNone(real_sleep)
        self.stub("sleep", '''
            if [[ ${1:-} == 15 ]]; then
              printf '%s %s\n' "$PPID" "$$" > "$SAMPLER_PIDS"
            fi
            exec "$REAL_SLEEP" "$@"
        ''')
        run_script = self.runner_temp / "cancel step.sh"
        run_script.write_text(dedent('''
            trap 'wait "$slow" || true; exit 130' INT
            trap 'wait "$slow" || true; exit 143' TERM
            STEP_SHELL_PID=$$ "$TEST_PYTHON" -c '
import os, signal
signal.signal(signal.SIGINT, signal.SIG_DFL)
with open(os.environ["STEP_PIDS"], "w", encoding="utf-8") as handle:
    handle.write("{} {}\\n".format(os.environ["STEP_SHELL_PID"], os.getpid()))
os.execv(os.environ["REAL_SLEEP"], [os.environ["REAL_SLEEP"], "30"])
' &
            slow=$!
            wait "$slow"
        '''), encoding="utf-8")

        def read_pids():
            return [int(pid) for path in pid_files if path.is_file() for pid in path.read_text().split()]

        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=sig):
                pid_files = [self.root / f"{name}-{sig.name}.pids" for name in ("step", "sampler")]
                env = dict(self.env, CARGO_TARGET_DIR=str(self.cache / "p" / "sg" / "base"), REAL_SLEEP=real_sleep,
                           TEST_PYTHON=sys.executable, STEP_PIDS=str(pid_files[0]), SAMPLER_PIDS=str(pid_files[1]))
                process = subprocess.Popen([str(SCRIPTS / "setup-cargo-target-dir.sh"), "sample", str(run_script)],
                                           cwd=self.root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                           text=True)
                try:
                    deadline = time.monotonic() + 3
                    while len(read_pids()) != 4 and process.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.01)
                    pids = read_pids()
                    self.assertEqual(len(pids), 4, "step and sampler did not start")
                    self.assertEqual(os.getpgid(pids[0]), pids[0])
                    self.assertEqual(os.getpgid(pids[1]), pids[0])
                    started = time.monotonic()
                    process.send_signal(sig)
                    stdout, stderr = process.communicate(timeout=3)
                    self.assertLess(time.monotonic() - started, 3)
                    self.assertEqual(process.returncode, 128 + sig, stdout + stderr)
                    self.assertIn("cargo_target_disk", stdout)
                    self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])
                    for pid in pids:
                        with self.assertRaises(ProcessLookupError, msg=f"helper process {pid} still exists"):
                            os.kill(pid, 0)
                finally:
                    if process.poll() is None:
                        # Stop the sleeper first so the test shell can reap it.
                        for path in reversed(pid_files):
                            if path.is_file():
                                for pid in reversed(path.read_text().split()):
                                    with suppress(ProcessLookupError):
                                        os.kill(int(pid), signal.SIGTERM)
                        try:
                            process.communicate(timeout=3)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.communicate(timeout=3)

    def test_disk_sampler_kills_sigterm_ignoring_descendant_after_grace(self):
        self.cache_helper(lane="sg")
        real_sleep = shutil.which("sleep")
        self.assertIsNotNone(real_sleep)
        run_script = self.runner_temp / "stubborn step.sh"
        run_script.write_text(dedent('''
            bash -c 'trap "" TERM; printf "%s\\n" "$$" > "$DESCENDANT_PID"; exec "$REAL_SLEEP" 30' &
            wait "$!"
        '''), encoding="utf-8")
        pid_file = self.root / "descendant.pid"
        env = dict(self.env, CARGO_TARGET_DIR=str(self.cache / "p" / "sg" / "base"),
                   REAL_SLEEP=real_sleep, DESCENDANT_PID=str(pid_file),
                   LIBRA_CI_CANCEL_GRACE_DECISECONDS="3")
        process = subprocess.Popen([str(SCRIPTS / "setup-cargo-target-dir.sh"), "sample", str(run_script)],
                                   cwd=self.root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        descendant = None
        try:
            deadline = time.monotonic() + 3
            while not pid_file.is_file() or not pid_file.read_text().strip():
                self.assertIsNone(process.poll(), "wrapper exited before descendant started")
                self.assertLess(time.monotonic(), deadline, "descendant did not start")
                time.sleep(0.01)
            descendant = int(pid_file.read_text().strip())
            started = time.monotonic()
            process.send_signal(signal.SIGTERM)
            stdout, stderr = process.communicate(timeout=4)
            self.assertLess(time.monotonic() - started, 4)
            self.assertEqual(process.returncode, 143, stdout + stderr)
            self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])
            with self.assertRaises(ProcessLookupError, msg=f"SIGTERM-ignoring descendant {descendant} still alive"):
                os.kill(descendant, 0)
        finally:
            if descendant is not None:
                with suppress(ProcessLookupError):
                    os.kill(descendant, signal.SIGKILL)
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=3)

    def test_disk_sampler_stops_blocked_initial_df_and_cleans_up_on_sigterm(self):
        self.cache_helper(lane="sg")
        real_sleep = shutil.which("sleep")
        self.assertIsNotNone(real_sleep)
        pid_file = self.root / "blocked-df.pid"
        df = self.stub("blocked-df", f'''
            printf '%s\\n' "$$" > "{pid_file}"
            exec "{real_sleep}" 30
        ''')
        run_script = self.runner_temp / "never-reached.sh"
        run_script.write_text("exit 0\n", encoding="utf-8")
        env = dict(self.env, CARGO_TARGET_DIR=str(self.cache / "p" / "sg" / "base"), LIBRA_CI_DF_CMD=df)
        process = subprocess.Popen([str(SCRIPTS / "setup-cargo-target-dir.sh"), "sample", str(run_script)],
                                   cwd=self.root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        df_pid = None
        try:
            deadline = time.monotonic() + 3
            while not pid_file.is_file() or not pid_file.read_text().strip():
                self.assertIsNone(process.poll(), "wrapper exited before blocked df started")
                self.assertLess(time.monotonic(), deadline, "blocked df probe did not start")
                time.sleep(0.01)
            df_pid = int(pid_file.read_text().strip())
            started = time.monotonic()
            process.send_signal(signal.SIGTERM)
            stdout, stderr = process.communicate(timeout=3)
            self.assertLess(time.monotonic() - started, 3)
            self.assertEqual(process.returncode, 143, stdout + stderr)
            self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])
            self.assertEqual(list(self.runner_temp.glob("libra-disk-probe.*")), [])
            with self.assertRaises(ProcessLookupError, msg=f"blocked df probe {df_pid} still alive"):
                os.kill(df_pid, 0)
        finally:
            if df_pid is not None:
                with suppress(ProcessLookupError):
                    os.kill(df_pid, signal.SIGKILL)
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=3)

    def test_disk_sampler_stops_step_when_sigterm_arrives_before_child_pid_capture(self):
        self.cache_helper(lane="sg")
        real_sleep = shutil.which("sleep")
        self.assertIsNotNone(real_sleep)
        script_copy = self.root / "setup-cargo-target-dir-race.sh"
        original = (SCRIPTS / "setup-cargo-target-dir.sh").read_text(encoding="utf-8")
        anchor = '  bash --noprofile --norc -eo pipefail "$1" &\n  child=$!'
        self.assertIn(anchor, original)
        injected = ('  bash --noprofile --norc -eo pipefail "$1" &\n'
                    '  printf "%s\\n" "$!" > "$LAUNCHED_PID"\n'
                    '  kill -TERM "$$"\n'
                    '  child=$!')
        script_copy.write_text(original.replace(anchor, injected, 1), encoding="utf-8")
        script_copy.chmod(0o755)
        launched_pid_file = self.root / "race-launched.pid"
        run_script = self.runner_temp / "race step.sh"
        run_script.write_text(f'exec "{real_sleep}" 30\n', encoding="utf-8")
        env = dict(self.env, CARGO_TARGET_DIR=str(self.cache / "p" / "sg" / "base"),
                   LAUNCHED_PID=str(launched_pid_file), LIBRA_CI_CANCEL_GRACE_DECISECONDS="3")
        result = subprocess.run([str(script_copy), "sample", str(run_script)],
                                cwd=self.root, env=env, capture_output=True, text=True, timeout=4)
        self.assertEqual(result.returncode, 143, result.stdout + result.stderr)
        self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])
        self.assertEqual(list(self.runner_temp.glob("libra-disk-probe.*")), [])
        self.assertTrue(launched_pid_file.is_file())
        step_pid = int(launched_pid_file.read_text().strip())
        try:
            with self.assertRaises(ProcessLookupError, msg=f"launched step {step_pid} still alive after boundary SIGTERM"):
                os.kill(step_pid, 0)
        finally:
            with suppress(ProcessLookupError):
                os.kill(step_pid, signal.SIGKILL)

    def test_disk_sampler_stops_sigterm_ignoring_step_when_signaled_before_supervision_loop(self):
        self.cache_helper(lane="sg")
        real_sleep = shutil.which("sleep")
        self.assertIsNotNone(real_sleep)
        script_copy = self.root / "setup-cargo-target-dir-preloop.sh"
        original = (SCRIPTS / "setup-cargo-target-dir.sh").read_text(encoding="utf-8")
        anchor = "  set +m\n\n  while :; do"
        self.assertIn(anchor, original)
        injected = ('  set +m\n'
                    '  until [[ -s "$READY_PID" ]]; do sleep 0.01; done\n'
                    '  kill -TERM "$$"\n\n'
                    '  while :; do')
        script_copy.write_text(original.replace(anchor, injected, 1), encoding="utf-8")
        script_copy.chmod(0o755)
        ready_pid_file = self.root / "preloop-step.pid"
        run_script = self.runner_temp / "preloop stubborn.sh"
        run_script.write_text(f'trap "" TERM\nprintf "%s\\n" "$$" > "{ready_pid_file}"\nexec "{real_sleep}" 30\n',
                              encoding="utf-8")
        env = dict(self.env, CARGO_TARGET_DIR=str(self.cache / "p" / "sg" / "base"),
                   READY_PID=str(ready_pid_file), LIBRA_CI_CANCEL_GRACE_DECISECONDS="3")
        started = time.monotonic()
        result = subprocess.run([str(script_copy), "sample", str(run_script)],
                                cwd=self.root, env=env, capture_output=True, text=True, timeout=4)
        self.assertLess(time.monotonic() - started, 4)
        self.assertEqual(result.returncode, 143, result.stdout + result.stderr)
        self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])
        self.assertEqual(list(self.runner_temp.glob("libra-disk-probe.*")), [])
        self.assertTrue(ready_pid_file.is_file())
        step_pid = int(ready_pid_file.read_text().strip())
        try:
            with self.assertRaises(ProcessLookupError, msg=f"SIGTERM-ignoring step {step_pid} survived pre-loop SIGTERM"):
                os.kill(step_pid, 0)
        finally:
            with suppress(ProcessLookupError):
                os.kill(step_pid, signal.SIGKILL)

    def test_disk_sampler_returns_143_when_sigterm_arrives_during_final_probe_after_success(self):
        self.cache_helper(lane="sg")
        real_sleep = shutil.which("sleep")
        self.assertIsNotNone(real_sleep)
        count_file = self.root / "df-call-count"
        pid_file = self.root / "final-df.pid"
        desc_pid_file = self.root / "final-descendant.pid"
        df = self.stub("final-blocking-df", f'''
            count=0
            if [[ -f "{count_file}" ]]; then count=$(< "{count_file}"); fi
            ((count += 1))
            printf '%s\\n' "$count" > "{count_file}"
            if (( count == 1 )); then
              echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
              echo 'mock 50000000 10000 30000000 1% /'
              exit 0
            fi
            printf '%s\\n' "$$" > "{pid_file}"
            exec "{real_sleep}" 30
        ''')
        run_script = self.runner_temp / "succeeding step.sh"
        run_script.write_text(dedent(f'''
            bash -c 'trap "" TERM; printf "%s\\n" "$$" > "{desc_pid_file}"; exec "{real_sleep}" 30' </dev/null >/dev/null 2>&1 &
            until [[ -s "{desc_pid_file}" ]]; do "{real_sleep}" 0.01; done
            exit 0
        '''), encoding="utf-8")
        env = dict(self.env, CARGO_TARGET_DIR=str(self.cache / "p" / "sg" / "base"), LIBRA_CI_DF_CMD=df,
                   LIBRA_CI_CANCEL_GRACE_DECISECONDS="3")
        process = subprocess.Popen([str(SCRIPTS / "setup-cargo-target-dir.sh"), "sample", str(run_script)],
                                   cwd=self.root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        df_pid = None
        desc_pid = None
        try:
            deadline = time.monotonic() + 3
            while not pid_file.is_file() or not pid_file.read_text().strip():
                self.assertIsNone(process.poll(), "wrapper exited before final df probe started")
                self.assertLess(time.monotonic(), deadline, "final df probe did not start")
                time.sleep(0.01)
            df_pid = int(pid_file.read_text().strip())
            desc_pid = int(desc_pid_file.read_text().strip())
            os.kill(desc_pid, 0)
            started = time.monotonic()
            process.send_signal(signal.SIGTERM)
            stdout, stderr = process.communicate(timeout=4)
            self.assertLess(time.monotonic() - started, 4)
            self.assertEqual(process.returncode, 143, stdout + stderr)
            self.assertIn("min_disk_free_gib=28.61 crossed_20_gib=false", stdout)
            self.assertEqual(list(self.runner_temp.glob("libra-disk-samples.*")), [])
            self.assertEqual(list(self.runner_temp.glob("libra-disk-probe.*")), [])
            with self.assertRaises(ProcessLookupError, msg=f"final df probe {df_pid} still alive"):
                os.kill(df_pid, 0)
            with self.assertRaises(ProcessLookupError, msg=f"step descendant {desc_pid} still alive after final-probe SIGTERM"):
                os.kill(desc_pid, 0)
        finally:
            for pid in (df_pid, desc_pid):
                if pid is not None:
                    with suppress(ProcessLookupError):
                        os.kill(pid, signal.SIGKILL)
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=3)

    def test_ephemeral_prepare_discards_leftovers_from_an_interrupted_job(self):
        self.ephemeral.mkdir()
        leftover = self.ephemeral / "leftover"
        leftover.touch()
        exported, _ = self.cache_helper(GITHUB_EVENT_NAME="pull_request", GITHUB_REF="refs/pull/23/merge",
                                        LIBRA_IS_FORK_PR="true")
        self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.ephemeral))
        self.assertFalse(leftover.exists())

    def test_full_rustc_fingerprint_drift_wipes_lane(self):
        self.cache_helper()
        artifact = self.target / "artifact"
        artifact.touch()
        _, hit = self.cache_helper()
        self.assertIn("cache_hit=true", hit)
        self.assertTrue(artifact.exists())
        _, miss = self.cache_helper(MOCK_RUSTC_HASH="new-toolchain")
        self.assertIn("cache_hit=false", miss)
        self.assertFalse(artifact.exists())
        self.assertEqual((self.target / ".rustc-vv").read_text(),
                         "rustc 1.99.0\ncommit-hash: new-toolchain\nhost: test-host\n")

    def test_future_mtime_boundary_and_wipe(self):
        now = int((self.workspace / "Cargo.toml").stat().st_mtime)
        self.cache_helper(LIBRA_CI_NOW_EPOCH=str(now))
        artifact = self.target / "artifact"
        artifact.touch()
        source = self.workspace / "src/cli.rs"
        os.utime(source, (now + 60, now + 60))
        self.cache_helper(LIBRA_CI_NOW_EPOCH=str(now))
        self.assertTrue(artifact.exists())
        os.utime(source, (now + 61, now + 61))
        _, output = self.cache_helper(LIBRA_CI_NOW_EPOCH=str(now))
        self.assertIn("::warning::src/cli.rs has a future mtime", output)
        self.assertFalse(artifact.exists())

    def test_lru_prepare_and_post_check(self):
        self.cache_helper()
        oldest = self.cache / "p" / "rg"
        newest = self.cache / "i" / "sg"
        for path, mtime in ((oldest, 100), (newest, 200)):
            path.mkdir(parents=True)
            marker = path / ".last-used"
            marker.touch()
            os.utime(marker, (mtime, mtime))
        du = self.stub("du", '''
            [[ $1 == -sk && $2 == -- ]]
            size=0
            if [[ $3 == */.lct ]]; then
                [[ ! -d $3/p/rg ]] || ((size += 700000))
                [[ ! -d $3/i/sg ]] || ((size += 700000))
                [[ ! -f $3/p/sqlite/artifact ]] || ((size += 2000000))
            elif [[ -f $3/artifact ]]; then
                size=2000000
            fi
            printf '%s\t%s\n' "$size" "$3"
        ''')
        args = dict(LIBRA_CI_DU_CMD=du, LIBRA_CI_CACHE_MAX_GIB="1")
        _, output = self.cache_helper(**args)
        self.assertIn("Evicting Cargo target lane p/rg", output)
        self.assertFalse(oldest.exists())
        self.assertTrue(newest.exists())
        artifact = self.target / "artifact"
        artifact.touch()
        _, output = self.cache_helper("post", **args)
        self.assertIn("Evicting Cargo target lane i/sg", output)
        self.assertIn("cache_root_mib=0", output)
        self.assertFalse(newest.exists())
        self.assertFalse(artifact.exists())
        self.assertTrue(self.target.is_dir())

    def test_insufficient_free_space_after_eviction_uses_ephemeral(self):
        self.cache_helper()
        artifact = self.target / "artifact"
        artifact.touch()
        exported, output = self.cache_helper(MOCK_FREE_KIB="1000")
        self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.ephemeral))
        self.assertIn("remains over budget", output)
        self.assertFalse(artifact.exists())
        self.cache_helper("post", LIBRA_CI_EPHEMERAL_LANE=exported["LIBRA_CI_EPHEMERAL_LANE"])
        self.assertFalse(self.ephemeral.exists())

    def test_symlink_escape_at_cache_root_domain_or_lane_is_rejected(self):
        outside = self.workspace / "outside"
        outside.mkdir()
        marker = outside / "keep"
        marker.touch()
        for path in (self.cache, self.cache / "p", self.target):
            with self.subTest(path=path):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.symlink_to(outside, target_is_directory=True)
                exported, output = self.cache_helper()
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.ephemeral))
                self.assertIn("Unsafe persistent Cargo target path", output)
                self.assertEqual(list(outside.iterdir()), [marker])
                path.unlink()
                self.cache_helper("post", LIBRA_CI_EPHEMERAL_LANE=exported["LIBRA_CI_EPHEMERAL_LANE"])

    def test_eviction_skips_symlink_candidates(self):
        self.cache_helper()
        outside = self.workspace / "outside"
        outside.mkdir()
        marker = outside / "keep"
        marker.touch()
        linked = self.target.parent / "redb"
        linked.symlink_to(outside, target_is_directory=True)
        remaining_lane = self.target.parent / "clippy"
        remaining_lane.mkdir()
        _, output = self.cache_helper("post", MOCK_FREE_KIB="1000")
        self.assertIn("Evicting Cargo target lane p/clippy", output)
        self.assertFalse(remaining_lane.exists())
        self.assertTrue(linked.is_symlink())
        self.assertTrue(marker.exists())

    def test_df_and_du_fail_closed_without_eviction(self):
        self.cache_helper()
        current = self.target / "artifact"
        current.touch()
        sibling = self.cache / "p" / "redb"
        sibling.mkdir()
        for tool in ("DF", "DU"):
            for phase in ("prepare", "post"):
                with self.subTest(tool=tool, phase=phase):
                    exported, output = self.cache_helper(phase, **{f"LIBRA_CI_{tool}_CMD": "false",
                                                                  "LIBRA_CI_CACHE_MAX_GIB": "0"})
                    self.assertEqual(exported["CARGO_TARGET_DIR"], str(self.ephemeral))
                    self.assertIn("skipping eviction", output)
                    self.assertTrue(current.exists())
                    self.assertTrue(sibling.exists())
                    if phase == "prepare":
                        leftover = self.ephemeral / "keep"
                        leftover.touch()
                        fallback, _ = self.cache_helper(**{f"LIBRA_CI_{tool}_CMD": "false"})
                        target = Path(fallback["CARGO_TARGET_DIR"])
                        self.assertEqual(target.parent, self.ephemeral)
                        self.assertEqual(list(target.iterdir()), [])
                        self.assertTrue(leftover.exists())
                        self.cache_helper("post", LIBRA_CI_EPHEMERAL_LANE=fallback["LIBRA_CI_EPHEMERAL_LANE"])

    def test_cygpath_converts_workspace_before_deriving_short_target_path(self):
        cygpath = self.stub("cygpath", r'''
            [[ $# == 2 ]]
            case "$1" in
                -u) [[ $2 == "$GITHUB_WORKSPACE" ]]; printf '%s\n' "$MOCK_POSIX_WORKSPACE" ;;
                -m) [[ $2 == "${MOCK_POSIX_WORKSPACE%/*}/.lct/p/wc" ]];
                    printf '%s\n' "$MOCK_MIXED_TARGET" ;;
                *) exit 2 ;;
            esac
        ''')
        for native, mixed in ((r"D:\a\libra\libra", "D:/a/libra/.lct/p/wc"),
                              (r"D:\agent work\libra\libra", "D:/agent work/libra/.lct/p/wc")):
            with self.subTest(workspace=native):
                exported, _ = self.cache_helper(lane="wc", GITHUB_WORKSPACE=native,
                                                LIBRA_CI_CYGPATH_CMD=cygpath,
                                                MOCK_POSIX_WORKSPACE=str(self.workspace),
                                                MOCK_MIXED_TARGET=mixed)
                self.assertEqual(exported["CARGO_TARGET_DIR"], mixed)
                self.assertTrue((self.cache / "p" / "wc" / ".rustc-vv").is_file())


class ConcurrencyTest(RunnerTest):
    def setUp(self):
        super().setUp()
        self.proc = self.root / "proc"
        self.proc.mkdir()
        self.env.update(zip(THREAD_KEYS, ("12", "10", "9")))
        self.env.update(
            TOKIO_WORKER_THREADS="3", RAYON_NUM_THREADS="5",
            LIBRA_CI_PROC_ROOT=str(self.proc), LIBRA_CI_CGROUP_CPU_MAX="",
            LIBRA_CI_CGROUP_V1_DIR="", LIBRA_CI_GETCONF_CMD="false",
            LIBRA_CI_NPROC_CMD=self.stub("nproc", '''
                if [[ ${1:-} == --all ]]; then
                    echo "${MOCK_CPUS:-24}"
                else
                    echo "${MOCK_AVAILABLE_CPUS:-${MOCK_CPUS:-24}}"
                fi
            '''),
        )

    def workers(self, count, cgroups=None, self_cgroup=None):
        if self_cgroup is not None:
            own = self.proc / "self"
            own.mkdir()
            (own / "cgroup").write_text(self_cgroup)
        for pid in range(700001, 700001 + count):
            entry = self.proc / str(pid)
            entry.mkdir()
            (entry / "cmdline").write_bytes(b"/opt/runner/bin/Runner.Worker\0spawnclient\0")
            if cgroups is not None:
                (entry / "cgroup").write_text(cgroups[pid - 700001])
        unrelated = self.proc / "700100"
        unrelated.mkdir()
        (unrelated / "cmdline").write_bytes(b"/bin/bash\0echo Runner.Worker\0")

    def v2_workers(self, groups, own_group):
        self.workers(len(groups), [f"0::{group}\n" for group in groups], self_cgroup=f"0::{own_group}\n")

    def v2_quota(self, group, cpus):
        root = self.root / "cgroup-v2"
        self.env["LIBRA_CI_CGROUP_V2_ROOT"] = str(root)
        directory = root / group.lstrip("/")
        directory.mkdir(parents=True, exist_ok=True)
        quota = "max" if cpus is None else str(cpus * 100000)
        (directory / "cpu.max").write_text(f"{quota} 100000\n")

    @staticmethod
    def cpu_mask(first, count):
        bits = ((1 << count) - 1) << first
        return ",".join(f"{(bits >> offset) & 0xffffffff:08x}"
                        for offset in reversed(range(0, bits.bit_length(), 32)))

    def write_status(self, worker, mask):
        process = self.proc / str(worker)
        process.mkdir(exist_ok=True)
        (process / "status").write_text(f"Name:\trunner\nCpus_allowed:\t{mask}\n", encoding="utf-8")

    def configure_a315_masks(self, *, uncapped_first=False):
        self.workers(4)
        masks = [self.cpu_mask(index * 26, 26) for index in range(4)]
        if uncapped_first:
            masks[0] = self.cpu_mask(0, 104)
        for pid, mask in enumerate(masks, start=700001):
            self.write_status(pid, mask)
        self.env.update(zip(THREAD_KEYS, ("16", "12", "8")))
        return masks

    def assert_limits(self, expected, **env):
        exported, output = self.run_helper("tune-runner-concurrency.sh", **env)
        # Exporting only these keys leaves the workflow's Tokio and Rayon env intact.
        self.assertEqual(exported, dict(zip(THREAD_KEYS, map(str, expected))))
        return output

    def test_static_slots_override_proc(self):
        self.workers(1)
        output = self.assert_limits((6, 6, 6), LIBRA_RUNNER_SLOTS="4")
        self.assertIn("active_workers=4 source=static", output)

    def test_flat_v2_quota_is_shared_even_when_worker_paths_differ(self):
        groups = [f"/runner-{index}" for index in range(4)]
        self.v2_workers(groups, groups[0])
        cpu_max = self.root / "cpu.max"
        cpu_max.write_text("1600000 100000\n")
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="64", LIBRA_CI_CGROUP_CPU_MAX=str(cpu_max))
        self.assertIn("effective_cpus=16", output)
        self.assertIn("host_cpus=64 cgroup_workers=4", output)

    def test_cgroup_v1_caps_cpu_count_and_getconf_is_used(self):
        (self.root / "cpu.cfs_quota_us").write_text("1200000\n")
        (self.root / "cpu.cfs_period_us").write_text("100000\n")
        getconf = self.stub("getconf", '[[ $1 == _NPROCESSORS_ONLN ]]; echo 32\n')
        output = self.assert_limits((3, 4, 4), LIBRA_RUNNER_SLOTS="4", LIBRA_CI_CGROUP_V1_DIR=str(self.root),
                                    LIBRA_CI_NPROC_CMD="false", LIBRA_CI_GETCONF_CMD=getconf)
        self.assertIn("effective_cpus=12", output)

    def test_unreadable_cgroup_does_not_override_cpu_count(self):
        cpu_max = self.root / "cpu.max"
        if os.geteuid() == 0:
            cpu_max.symlink_to(self.root / "unavailable-quota")
        else:
            cpu_max.write_text("100000 100000\n")
            cpu_max.chmod(0o000)
        output = self.assert_limits((6, 6, 6), LIBRA_RUNNER_SLOTS="4", LIBRA_CI_CGROUP_CPU_MAX=str(cpu_max),
                                    LIBRA_CI_CGROUP_V1_DIR=str(self.root / "unavailable-cgroup"))
        self.assertIn("effective_cpus=24", output)

    def test_one_worker_keeps_configured_values(self):
        self.workers(1)
        output = self.assert_limits((12, 10, 9), MOCK_CPUS="12")
        self.assertIn("active_workers=1 source=proc", output)

    def test_four_workers_throttle_compilation_and_tests(self):
        self.workers(4)
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="19")
        self.assertIn("active_workers=4 source=proc", output)

    def test_per_service_quota_is_shared_only_with_workers_in_that_service(self):
        groups = [f"/system.slice/runner-{index}.service" for index in range(4)]
        self.v2_workers(groups, groups[1])
        self.env.update(zip(THREAD_KEYS, ("16", "12", "8")))
        self.v2_quota("/system.slice", None)
        for group in groups:
            self.v2_quota(group, 26)
        for slots, source in (("", "proc"), ("4", "static")):
            with self.subTest(source=source):
                output = self.assert_limits((16, 12, 8), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="26",
                                            LIBRA_RUNNER_SLOTS=slots)
                self.assertIn(f"effective_cpus=26 active_workers=4 source={source}", output)
                self.assertIn("host_cpus=104 cgroup_workers=1", output)

    def test_shared_container_quota_is_divided_among_all_workers(self):
        group = "/shared-container"
        self.v2_workers([group] * 4, group)
        self.v2_quota(group, 16)
        for slots, source in (("", "proc"), ("4", "static")):
            with self.subTest(source=source):
                output = self.assert_limits((4, 4, 4), MOCK_CPUS="64", LIBRA_RUNNER_SLOTS=slots)
                self.assertIn(f"effective_cpus=16 active_workers=4 source={source}", output)
                self.assertIn("host_cpus=64 cgroup_workers=4", output)

    def test_v1_workers_share_cpu_quota_despite_different_pids_paths(self):
        groups = [f"2:cpu,cpuacct:/shared\n1:pids:/runner-{name}\n" for name in ("a", "b")]
        self.workers(2, groups, self_cgroup=groups[0])
        root = self.root / "cgroup-v1"
        owner = root / "shared"
        owner.mkdir(parents=True)
        (owner / "cpu.cfs_quota_us").write_text("1600000\n")
        (owner / "cpu.cfs_period_us").write_text("100000\n")
        output = self.assert_limits((8, 8, 8), MOCK_CPUS="64", LIBRA_CI_CGROUP_V1_ROOT=str(root))
        self.assertIn("effective_cpus=16 active_workers=2 source=proc", output)
        self.assertIn("host_cpus=64 cgroup_workers=2", output)

    def test_v2_sibling_cgroups_share_parent_quota(self):
        parent = "/kubepods/pod-shared"
        siblings = [f"{parent}/runner-{name}" for name in ("a", "b")]
        self.v2_workers(siblings, siblings[0])
        self.v2_quota(parent, 16)
        for group in siblings:
            self.v2_quota(group, None)
        output = self.assert_limits((8, 8, 8), MOCK_CPUS="64")
        self.assertIn("effective_cpus=16 active_workers=2 source=proc", output)
        self.assertIn("host_cpus=64 cgroup_workers=2", output)

    def test_v2_nested_quotas_use_the_tightest_per_worker_share(self):
        groups = [f"/pool/r{index}" for index in range(1, 5)]
        self.v2_workers(groups, groups[0])
        self.v2_quota("/pool", 16)
        self.v2_quota(groups[0], 12)
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="64", MOCK_AVAILABLE_CPUS="12")
        self.assertIn("effective_cpus=12 active_workers=4 source=proc", output)
        self.assertIn("host_cpus=64 cgroup_workers=4", output)

    def test_v2_counts_only_equal_groups_and_descendants(self):
        groups = ["/pool/runner-a", "/pool", "/pool/runner-b", "/pool-other/runner-c"]
        self.v2_workers(groups, groups[0])
        self.v2_quota("/pool", 24)
        output = self.assert_limits((8, 8, 8), MOCK_CPUS="64")
        self.assertIn("host_cpus=64 cgroup_workers=3", output)

    def test_missing_cpu_path_for_a_worker_falls_back_to_total_workers(self):
        own_group = "0::/runner-a\n"
        self.workers(2, [own_group, "1:pids:/runner-b\n"], self_cgroup=own_group)
        self.v2_quota("/runner-a", 16)
        output = self.assert_limits((8, 8, 8), MOCK_CPUS="64")
        self.assertIn("host_cpus=64 cgroup_workers=2", output)

    def test_affinity_below_all_quotas_is_shared_conservatively(self):
        groups = [f"/runner-{index}" for index in range(4)]
        self.v2_workers(groups, groups[0])
        self.v2_quota(groups[0], 26)
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="16")
        self.assertIn("effective_cpus=16 active_workers=4 source=proc", output)
        self.assertIn("affinity_cpus=unknown affinity_workers=4 binding_constraint=nproc:16:unknown", output)

    def test_uncapped_host_divides_host_cpus_among_all_workers(self):
        groups = ["/runner-one", "/runner-two", "/runner-three", "/runner-four"]
        self.v2_workers(groups, groups[0])
        output = self.assert_limits((8, 8, 8), MOCK_CPUS="32")
        self.assertIn("effective_cpus=32 active_workers=4 source=proc", output)
        self.assertIn("host_cpus=32 cgroup_workers=none", output)

    def test_unreadable_cgroup_membership_uses_total_worker_count(self):
        groups = [f"/runner-{index}" for index in range(4)]
        self.v2_workers(groups, groups[0])
        self.v2_quota(groups[0], 16)
        for directory in ("700004", "self"):
            cgroup = self.proc / directory / "cgroup"
            original = cgroup.read_text()
            if os.geteuid() == 0:
                cgroup.unlink()
            else:
                cgroup.chmod(0o000)
            try:
                with self.subTest(unreadable=directory):
                    output = self.assert_limits((4, 4, 4), MOCK_CPUS="64", MOCK_AVAILABLE_CPUS="16")
                    self.assertIn("active_workers=4 source=proc", output)
                    if directory != "self":
                        self.assertIn("host_cpus=64 cgroup_workers=4", output)
                    else:
                        self.assertIn("binding_constraint=nproc:16:unknown", output)
            finally:
                if cgroup.exists():
                    cgroup.chmod(0o644)
                else:
                    cgroup.write_text(original)

    def test_single_worker_caps_threads_to_its_container_quota(self):
        self.v2_workers(["/small-container"], "/small-container")
        self.v2_quota("/small-container", 4)
        self.env.update(zip(THREAD_KEYS, ("16", "12", "8")))
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="32")
        self.assertIn("effective_cpus=4 active_workers=1 source=proc", output)
        self.assertIn("host_cpus=32 cgroup_workers=1", output)

    def test_static_slots_are_used_when_other_workers_are_hidden(self):
        self.v2_workers(["/container"], "/container")
        self.v2_quota("/container", 16)
        self.write_status("self", self.cpu_mask(0, 16))
        self.write_status(700001, self.cpu_mask(0, 16))
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="64", LIBRA_RUNNER_SLOTS="4")
        self.assertIn("active_workers=4 source=static", output)
        self.assertIn("host_cpus=64 cgroup_workers=4", output)
        self.assertIn("affinity_cpus=16 affinity_workers=4", output)

    def test_disjoint_a315_masks_keep_per_runner_capacity(self):
        masks = self.configure_a315_masks()
        for mask in masks:
            with self.subTest(mask=mask):
                self.write_status("self", mask)
                output = self.assert_limits((16, 12, 8), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="26")
                self.assertIn("affinity_cpus=26 affinity_workers=1 binding_constraint=affinity:26:mask", output)

    def test_uncapped_worker_overlaps_each_of_three_disjoint_masks(self):
        masks = self.configure_a315_masks(uncapped_first=True)
        self.write_status("self", masks[0])
        output = self.assert_limits((16, 12, 8), MOCK_CPUS="104")
        self.assertIn("affinity_cpus=104 affinity_workers=4 binding_constraint=host", output)
        self.write_status("self", masks[3])
        output = self.assert_limits((13, 12, 8), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="26")
        self.assertIn("affinity_cpus=26 affinity_workers=2 binding_constraint=affinity:26:mask", output)

    def test_shared_cpuset_aligns_shorter_masks_on_the_right(self):
        self.workers(4)
        self.write_status("self", "00000000,00000000,0000ffff")
        for pid in range(700001, 700005):
            self.write_status(pid, "FFFF")
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="16")
        self.assertIn("affinity_cpus=16 affinity_workers=4 binding_constraint=affinity:16:mask", output)

    def test_shared_parent_quota_beats_disjoint_affinity_masks(self):
        groups = [f"/parent/r{index}" for index in range(4)]
        self.v2_workers(groups, groups[0])
        self.v2_quota("/parent", 16)
        self.write_status("self", self.cpu_mask(0, 8))
        for index in range(4):
            self.write_status(700001 + index, self.cpu_mask(index * 8, 8))
        output = self.assert_limits((4, 4, 4), MOCK_CPUS="64", MOCK_AVAILABLE_CPUS="8")
        self.assertIn("cgroup_workers=4 affinity_cpus=8 affinity_workers=1 binding_constraint=v2:16:/parent", output)

    def test_missing_worker_affinity_falls_back_to_all_workers(self):
        masks = self.configure_a315_masks()
        self.write_status("self", masks[0])
        (self.proc / "700004" / "status").unlink()
        output = self.assert_limits((6, 6, 6), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="26")
        self.assertIn("affinity_cpus=26 affinity_workers=4 binding_constraint=affinity:26:mask", output)
        static = self.assert_limits((6, 6, 6), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="26", LIBRA_RUNNER_SLOTS="2")
        self.assertIn("active_workers=2 source=static", static)
        self.assertIn("affinity_cpus=26 affinity_workers=4 binding_constraint=affinity:26:mask", static)

    def test_single_worker_build_jobs_are_capped_on_eight_core_host(self):
        self.workers(1)
        self.write_status("self", self.cpu_mask(0, 8))
        self.write_status(700001, self.cpu_mask(0, 8))
        output = self.assert_limits((8, 10, 9), MOCK_CPUS="8", CARGO_BUILD_JOBS="16")
        self.assertIn("affinity_cpus=8 affinity_workers=1 binding_constraint=host", output)

    def test_stricter_nproc_survives_missing_malformed_and_zero_self_masks(self):
        groups = [f"/runner-{index}" for index in range(4)]
        self.v2_workers(groups, groups[0])
        self.v2_quota(groups[0], 26)
        for index in range(4):
            self.write_status(700001 + index, self.cpu_mask(index * 26, 26))
        for mask in (None, "00000001,", "000000001", "1,xyz", "00000000,0"):
            with self.subTest(mask=mask):
                if mask is not None:
                    self.write_status("self", mask)
                output = self.assert_limits((4, 4, 4), MOCK_CPUS="104", MOCK_AVAILABLE_CPUS="16")
                self.assertIn("cgroup_workers=1 affinity_cpus=unknown affinity_workers=4 binding_constraint=nproc:16:unknown", output)

    def test_no_effective_cpu_count_caps_configured_values_without_raising_them(self):
        for detector in ("false", self.stub("invalid-cpu-count", "echo -1\n")):
            with self.subTest(detector=detector):
                env = dict(LIBRA_CI_NPROC_CMD=detector, LIBRA_CI_GETCONF_CMD=detector, LIBRA_RUNNER_SLOTS="1")
                output = self.assert_limits((2, 4, 4), **env)
                self.assertIn("::warning::Cannot determine effective CPUs", output)
                self.assert_limits((1, 3, 2), **env, CARGO_BUILD_JOBS="1",
                                   NEXTEST_TEST_THREADS="3", RUST_TEST_THREADS="2")

    def test_missing_and_invalid_configuration_defaults_to_eight(self):
        for key in THREAD_KEYS:
            del self.env[key]
        for value in (None, "", "invalid", "0", "-4"):
            with self.subTest(value=value):
                env = {} if value is None else dict.fromkeys(THREAD_KEYS, value)
                output = self.assert_limits((8, 8, 8), LIBRA_RUNNER_SLOTS="1", **env)
                for key in THREAD_KEYS:
                    self.assertIn(f"::warning::{key} is missing or invalid; using 8", output)

    def test_unavailable_proc_throttles_only_build_jobs(self):
        if os.geteuid() == 0:
            proc_root = self.root / "unavailable-proc"
        else:
            proc_root = self.proc
            self.addCleanup(proc_root.chmod, 0o700)
            proc_root.chmod(0o000)
        for cpus, jobs in (("18", 9), ("1", 2)):
            with self.subTest(cpus=cpus):
                output = self.assert_limits((jobs, 10, 9), MOCK_CPUS=cpus,
                                            LIBRA_CI_PROC_ROOT=str(proc_root))
                self.assertIn("::warning::Cannot determine active Runner.Worker processes", output)


class MatrixPlannerTest(RunnerTest):
    base, head = "a" * 40, "b" * 40

    def pr_event(self, *, labels=(), head=None):
        path = self.root / "event.json"
        path.write_text(json.dumps({"pull_request": {
            "base": {"sha": self.base}, "head": {"sha": self.head if head is None else head},
            "labels": list(labels),
        }}), encoding="utf-8")
        return str(path)

    def plan_pr(self, paths, *, labels=(), head=None):
        with patch.object(planner.subprocess, "check_output", return_value=paths) as git:
            result = planner.plan("pull_request", "refs/pull/23/merge", "", self.pr_event(labels=labels, head=head))
        return result, git

    def test_exact_prose_allowlist_and_safe_diff_command(self):
        files = (b"CONTRIBUTING.md", b"SECURITY.md", b"CODE_OF_CONDUCT.md")
        self.assertEqual(planner.ALLOWLIST, frozenset(files))
        for paths in (*(path + b"\0" for path in files), b"\0".join(files) + b"\0"):
            with self.subTest(paths=paths):
                result, git = self.plan_pr(paths)
                self.assertEqual(result, ("pr-fast", "pr_fast_allowlist", "ci-gate"))
                self.assertEqual(git.call_args.args[0], ["git", "diff", "--no-renames", "--name-only", "-z",
                                                          f"{self.base}...{self.head}", "--"])

    def test_allowlisted_filenames_are_absent_from_compiled_and_test_inputs(self):
        root = parity.ROOT
        files = [root / "build.rs", root / "Cargo.toml"]
        for directory in ("src", "crates", "tests"):
            files.extend(path for path in (root / directory).rglob("*") if not path.is_symlink() and path.is_file())
        mentions = []
        for path in files:
            data = path.read_bytes()
            relative = path.relative_to(root).as_posix()
            for name in planner.ALLOWLIST:
                if name not in data:
                    continue
                # This tracked DIRC fixture stores a historical index entry. The
                # tree-building test reads that index, never the checkout's prose file.
                if relative == "tests/data/index/index-760" and data.startswith(b"DIRC") and name == b"CODE_OF_CONDUCT.md":
                    continue
                mentions.append((relative, name))
        self.assertEqual(mentions, [])

    def test_pr_escalates_all_other_paths_including_rename_sources(self):
        for path in (b"README.md", b"CHANGELOG.md", b"docs/commands/agent.md", b"docs/development/tracing/agent.md",
                     b"docs/error-codes.md", b"benchmark/worktree_fuse/fuse_holder.rs", b"src/command/merge.rs",
                     b"src/command/status/cache.rs", b"tests/command/branch_test.rs", b"docs/SECURITY.md",
                     b"security.md", b"SECURITY.md\nother"):
            with self.subTest(path=path):
                result, _ = self.plan_pr(path + b"\0SECURITY.md\0")
                self.assertEqual(result, ("full", "path_outside_allowlist", "ci-gate"))

    def test_missing_diff_and_full_matrix_label_fail_closed(self):
        self.assertEqual(self.plan_pr(b"")[0], ("full", "diff_unavailable", "ci-gate"))
        result, git = self.plan_pr(b"SECURITY.md\0", head="")
        self.assertEqual(result, ("full", "diff_unavailable", "ci-gate"))
        git.assert_not_called()
        with patch.object(planner.subprocess, "check_output", side_effect=subprocess.CalledProcessError(128, "git")), \
             patch.object(planner.subprocess, "run", side_effect=subprocess.CalledProcessError(128, "git")) as fetch:
            result = planner.plan("pull_request", "refs/pull/23/merge", "", self.pr_event())
        self.assertEqual(result, ("full", "diff_unavailable", "ci-gate"))
        self.assertEqual(fetch.call_args.args[0],
                         ["git", "fetch", "--no-tags", "origin", "a" * 40, "b" * 40])
        with patch.object(planner.subprocess, "check_output",
                          side_effect=[subprocess.CalledProcessError(128, "git"), b"SECURITY.md\0"]) as diff, \
             patch.object(planner.subprocess, "run") as fetch:
            result = planner.plan("pull_request", "refs/pull/23/merge", "", self.pr_event())
        self.assertEqual(result, ("pr-fast", "pr_fast_allowlist", "ci-gate"))
        self.assertEqual(diff.call_count, 2)
        self.assertEqual(fetch.call_args.args[0],
                         ["git", "fetch", "--no-tags", "origin", "a" * 40, "b" * 40])
        result, git = self.plan_pr(b"SECURITY.md\0", labels=({"name": "ci:full-matrix"},))
        self.assertEqual(result, ("full", "pr_label_full", "ci-gate"))
        git.assert_not_called()

    def test_malformed_label_entries_fail_closed_before_diff_or_label_escalation(self):
        for label in ({"name": None}, {"name": 123}, {}, "ci:full-matrix"):
            with self.subTest(label=label):
                for labels in ((label,), ({"name": "ci:full-matrix"}, label)):
                    result, git = self.plan_pr(b"SECURITY.md\0", labels=labels)
                    self.assertEqual(result, ("full", "diff_unavailable", "ci-gate"))
                    git.assert_not_called()

    def test_event_and_case_sensitive_dispatch_policy(self):
        for event, ref, mode in (
            ("push", planner.DIAGNOSTIC_REF, "pr-fast"),
            ("merge_group", "refs/heads/gh-readonly-queue/main/pr-23", "pr-fast"),
            ("schedule", planner.DIAGNOSTIC_REF, "pr-fast"),
            ("workflow_dispatch", "refs/heads/main", "pr-fast"),
            ("workflow_dispatch", "refs/heads/release/0.31/rc1", "pr-fast"),
            ("workflow_dispatch", "refs/heads/ci/Backend-Agnostic-Optimization", "pr-fast"),
            ("workflow_dispatch", "refs/heads/feature", "pr-fast"),
            ("workflow_dispatch", planner.DIAGNOSTIC_REF, "PR-FAST"),
            ("workflow_dispatch", planner.DIAGNOSTIC_REF, ""),
            ("pull_request", "refs/heads/release/0.31/rc1", ""),
        ):
            with self.subTest(event=event, ref=ref, mode=mode):
                result = planner.plan(event, ref, mode, "")
                self.assertEqual((result[0], result[2]), ("full", "ci-gate"))
        self.assertEqual(planner.plan("workflow_dispatch", planner.DIAGNOSTIC_REF, "pr-fast", ""),
                         ("pr-fast", "dispatch_pr_fast", "ci-diag-gate"))

    def test_cli_writes_matrix_outputs(self):
        output = self.root / "github.output"
        env = dict(self.env, GITHUB_OUTPUT=str(output), GITHUB_EVENT_NAME="workflow_dispatch",
                   GITHUB_REF=planner.DIAGNOSTIC_REF, DISPATCH_MODE="pr-fast")
        result = subprocess.run([str(SCRIPTS / "plan_ci_matrix.py")], cwd=self.root, env=env,
                                capture_output=True, text=True, check=True, timeout=5)
        self.assertIn("ci_matrix matrix_mode=pr-fast", result.stdout)
        self.assertEqual(output.read_text(), "matrix_mode=pr-fast\nmatrix_reason=dispatch_pr_fast\ngate_name=ci-diag-gate\n")


class CoverageAuditTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = (parity.ROOT / parity.WORKFLOW).read_text(encoding="utf-8")

    def test_accepts_current_workflow(self):
        self.assertEqual(parity.audit(self.text), [])

    def test_baseline_ref_head_accepts_identical_v4_workflows(self):
        # Simulate HEAD after the workflow is committed. The actual branch HEAD may still be v3.
        with patch.object(sys, "argv", [parity.__file__, "--baseline-ref", "HEAD"]), \
             patch.object(parity.subprocess, "check_output", side_effect=["a" * 40 + "\n", self.text]) as git, \
             redirect_stdout(StringIO()), redirect_stderr(StringIO()) as stderr:
            result = parity.main()
        self.assertEqual(result, 0, stderr.getvalue())
        self.assertIn("HEAD^{commit}", git.call_args_list[0].args[0])

    def run_gate(self, event, ref, mode, name, dispatch="", format_result="success", overrides=None):
        rules = parity.workflow.jobs(self.text)["ci-gate"]
        step = parity.workflow.required_step(parity.workflow.steps(rules), parity.GATE_STEP)
        results = {job: {"result": "success"} for job in parity.RUNNERS}
        for job, required_mode in parity.MODES.items():
            if required_mode != mode:
                results[job]["result"] = "skipped"
        for job, result in (overrides or {}).items():
            results[job]["result"] = result
        env = dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_REF=ref, MATRIX_MODE=mode, GATE_NAME=name,
                   DISPATCH_MODE=dispatch, FORMAT_RESULT=format_result, CI_JOB_RESULTS=json.dumps(results))
        result = subprocess.run(["bash", "-eo", "pipefail", "-c", dedent(step.run)], env=env, cwd=parity.ROOT,
                                capture_output=True, text=True, timeout=5)
        return result.returncode

    @unittest.skipUnless(shutil.which("jq"), "the hosted ci-gate runner supplies jq")
    def test_gate_independently_enforces_case_sensitive_event_ref_and_planner(self):
        for event, ref, mode, name, dispatch, expected in (
            ("pull_request", "refs/pull/23/merge", "pr-fast", "ci-gate", "", 0),
            ("push", "refs/heads/main", "full", "ci-gate", "", 0),
            ("schedule", "refs/heads/main", "full", "ci-gate", "", 0),
            ("merge_group", "refs/heads/gh-readonly-queue/main/pr-23", "full", "ci-gate", "", 1),
            ("workflow_dispatch", planner.DIAGNOSTIC_REF, "pr-fast", "ci-diag-gate", "pr-fast", 0),
            ("workflow_dispatch", "refs/heads/ci/Backend-Agnostic-Optimization", "full", "ci-gate", "pr-fast", 0),
            ("workflow_dispatch", "refs/heads/unrelated", "full", "ci-gate", "pr-fast", 0),
            ("workflow_dispatch", "refs/heads/main", "pr-fast", "ci-gate", "pr-fast", 1),
            ("workflow_dispatch", "refs/heads/release/0.31/rc1", "pr-fast", "ci-gate", "pr-fast", 1),
            ("workflow_dispatch", "refs/heads/unrelated", "pr-fast", "ci-diag-gate", "pr-fast", 1),
            ("workflow_dispatch", "refs/heads/ci/Backend-Agnostic-Optimization", "pr-fast", "ci-diag-gate", "pr-fast", 1),
            ("workflow_dispatch", planner.DIAGNOSTIC_REF, "full", "ci-gate", "pr-fast", 1),
            ("workflow_dispatch", planner.DIAGNOSTIC_REF, "pr-fast", "ci-diag-gate", "PR-FAST", 1),
            ("merge_group", "refs/heads/queue", "pr-fast", "ci-gate", "", 1),
            ("schedule", "refs/heads/main", "pr-fast", "ci-gate", "", 1),
            ("pull_request", "refs/pull/23/merge", "FULL", "ci-gate", "", 1),
            ("pull_request", "refs/pull/23/merge", "", "", "", 1),
        ):
            with self.subTest(event=event, ref=ref, mode=mode, name=name):
                self.assertEqual(self.run_gate(event, ref, mode, name, dispatch), expected)
        self.assertNotEqual(self.run_gate("pull_request", "refs/pull/23/merge", "full", "ci-gate",
                                         format_result="failure"), 0)

    @unittest.skipUnless(shutil.which("jq"), "the hosted ci-gate runner supplies jq")
    def test_gate_rejects_unexpected_skips_and_results_in_both_modes(self):
        for mode in ("full", "pr-fast"):
            self.assertEqual(self.run_gate("pull_request", "refs/pull/23/merge", mode, "ci-gate"), 0)
            for job in parity.RUNNERS:
                unexpected = "success" if job in parity.MODES and parity.MODES[job] != mode else "skipped"
                with self.subTest(mode=mode, job=job, unexpected=unexpected):
                    self.assertNotEqual(self.run_gate("pull_request", "refs/pull/23/merge", mode, "ci-gate",
                                                      overrides={job: unexpected}), 0)

    def assert_default_audit_rejects_step_mutation(self, step_name, original, replacement, diagnostic):
        marker = f"      - name: {step_name}\n"
        before, found, after = self.text.partition(marker)
        self.assertEqual(found, marker)
        step, next_step, rest = after.partition("\n      - name: ")
        self.assertIn(original, step)
        mutated = before + marker + step.replace(original, replacement, 1) + next_step + rest
        self.assert_audit_rejects(mutated, diagnostic)

    def assert_audit_rejects(self, mutated, diagnostic, *, baseline=False):
        with tempfile.TemporaryDirectory(prefix="ci-helper-test-", dir=parity.ROOT) as scratch:
            root = Path(scratch)
            workflow = root / parity.WORKFLOW
            workflow.parent.mkdir(parents=True)
            workflow.write_text(mutated, encoding="utf-8")
            stderr = StringIO()
            argv = [parity.__file__, "--baseline-ref", "HEAD"] if baseline else [parity.__file__]
            with patch.object(parity, "ROOT", root), patch.object(sys, "argv", argv), \
                 patch.object(parity.subprocess, "check_output", side_effect=["a" * 40 + "\n", self.text]) as git, \
                 redirect_stderr(stderr), redirect_stdout(StringIO()):
                exit_code = parity.main()
        self.assertEqual(git.call_count, 2 if baseline else 0)
        self.assertEqual(exit_code, 1, stderr.getvalue())
        self.assertIn(diagnostic, stderr.getvalue())

    def test_audit_rejects_trigger_and_concurrency_drift_with_or_without_baseline(self):
        for original, replacement, diagnostic in (
            ("  schedule:\n    - cron: '0 19 * * *'\n", "", "base.yml triggers"),
            (", labeled, unlabeled", "", "base.yml triggers"),
            ("    types: [opened, synchronize, reopened, labeled, unlabeled]\n", "", "base.yml triggers"),
            ("  push:\n", "  merge_group:\n  push:\n", "base.yml triggers"),
            ("  push:\n", "  'merge_group': {}\n  push:\n", "base.yml triggers"),
            ("    branches: [main, 'release/**']", "    branches: [main]", "base.yml triggers"),
            ("'0 19 * * *'", "'0 22 * * *'", "base.yml triggers"),
            ("        options: [full, pr-fast]", "        options: [full]", "base.yml triggers"),
            ("        default: full", "        default: pr-fast", "base.yml triggers"),
            ("ci-nightly-{0}", "ci-push-{0}", "base.yml concurrency"),
            ("inputs.matrix_mode || 'full', github.ref", "'full', github.ref", "base.yml concurrency"),
            ("  cancel-in-progress: ${{ github.event_name == 'pull_request' }}",
             "  cancel-in-progress: true", "base.yml concurrency"),
        ):
            self.assertIn(original, self.text)
            mutated = self.text.replace(original, replacement, 1)
            for baseline in (False, True):
                with self.subTest(mutation=original, baseline=baseline):
                    self.assert_audit_rejects(mutated, diagnostic, baseline=baseline)

    def test_audit_rejects_each_noop_quality_step_with_or_without_baseline(self):
        cases = (
            ("format", "Plan test matrix", "python3 .github/scripts/plan_ci_matrix.py"),
            ("format", "Run rustfmt", "rustup run nightly cargo fmt --all --check"),
            ("format", "Run redundancy check", 'echo "✅ No third-party/rust/crates directory to check"'),
            ("format", "Test CI helpers", "PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s .github/scripts -p 'test_*.py'"),
            ("format", "Audit CI coverage parity", "PYTHONDONTWRITEBYTECODE=1 python3 .github/scripts/audit_ci_coverage_parity.py"),
            ("format", "Check backend test accountability", "PYTHONDONTWRITEBYTECODE=1 python3 tests/check_backend_test_accountability.py --strict --summary"),
            ("clippy", "Run cargo clippy", "cargo clippy --all-targets --all-features -- -D warnings"),
            ("clippy", "Check the SQLite and Redb build configurations", "cargo check --lib --bins"),
            ("clippy", "Check the SQLite and Redb build configurations",
             "cargo check --no-default-features --features storage-redb,storage-queue --lib --bins"),
            ("clippy", "Check Rustdoc intra-doc links",
             'RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features'),
            ("windows-clippy", "Run cargo clippy", "cargo clippy --all-targets --all-features -- -D warnings"),
            ("windows-clippy", "Check Rustdoc intra-doc links",
             'RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features'),
        )
        for job, step, command in cases:
            job_start = self.text.index(f"\n  {job}:\n")
            step_start = self.text.index(f"      - name: {step}\n", job_start)
            start = self.text.index(command + "\n", step_start)
            mutated = self.text[:start] + "true" + self.text[start + len(command):]
            for baseline in (False, True):
                with self.subTest(job=job, step=step, command=command, baseline=baseline):
                    self.assert_audit_rejects(mutated, f"{job}: {step}", baseline=baseline)

    def test_audit_rejects_pr_ancestry_checkout_drift_with_or_without_baseline(self):
        for original, replacement, diagnostic in (
            ("          fetch-depth: ${{ github.event_name == 'pull_request' && '0' || '1' }}",
             "          fetch-depth: 1", "format: Checkout repository"),
            ("        with:\n          fetch-depth: ${{ github.event_name == 'pull_request' && '0' || '1' }}\n",
             "", "format: Checkout repository"),
        ):
            self.assertIn(original, self.text)
            mutated = self.text.replace(original, replacement, 1)
            for baseline in (False, True):
                with self.subTest(mutation=original, baseline=baseline):
                    self.assert_audit_rejects(mutated, diagnostic, baseline=baseline)

        checkout_marker = "      - name: Checkout repository\n"
        plan_marker = "      - name: Plan test matrix\n"
        rust_marker = "      - name: Ensure Rust toolchain is available\n"
        checkout_start = self.text.index(checkout_marker)
        plan_start = self.text.index(plan_marker)
        rust_start = self.text.index(rust_marker)
        reordered = (self.text[:checkout_start] + self.text[plan_start:rust_start]
                     + self.text[checkout_start:plan_start] + self.text[rust_start:])
        for baseline in (False, True):
            with self.subTest(mutation="plan-before-checkout", baseline=baseline):
                self.assert_audit_rejects(reordered, "format: Checkout repository must precede Plan test matrix",
                                          baseline=baseline)

    def test_default_audit_rejects_missing_umask(self):
        for step in ("Run tests (L1 + L2 + L3)", "Run default-feature storage backend tests",
                     "Run dual-feature storage and migration gates"):
            with self.subTest(step=step):
                self.assert_default_audit_rejects_step_mutation(step, "          umask 0022\n", "", "umask 0022")

    def test_default_audit_rejects_missing_isolated_home_and_secrets(self):
        for step in ("Run tests (L1 + L2 + L3)", "Run default-feature storage backend tests"):
            for variable in ("HOME", "USERPROFILE", "XDG_CONFIG_HOME", "LIBRA_TEST_GITHUB_TOKEN",
                             "LIBRA_TEST_GITHUB_NAMESPACE", "LIBRA_D1_ACCOUNT_ID", "LIBRA_D1_API_TOKEN",
                             "LIBRA_D1_DATABASE_ID", "LIBRA_STORAGE_ENDPOINT", "LIBRA_STORAGE_BUCKET",
                             "LIBRA_STORAGE_ACCESS_KEY", "LIBRA_STORAGE_SECRET_KEY"):
                with self.subTest(step=step, variable=variable):
                    prefix = f"          {variable}: "
                    anchor = self.text.index(f"      - name: {step}\n")
                    line = next(line for line in self.text[anchor:].splitlines() if line.startswith(prefix))
                    self.assert_default_audit_rejects_step_mutation(step, line + "\n", "", variable)

    def test_default_audit_rejects_libra_test_outside_upgrade(self):
        for step, anchor, replacement in (
            ("Run OTLP telemetry wire test (--features storage-sqlite,otlp)", "        env:\n",
             '        env:\n          LIBRA_TEST: "1"\n'),
            ("Prepare Cargo target", "        run: ", '        env:\n          LIBRA_TEST: "1"\n        run: '),
        ):
            with self.subTest(step=step):
                self.assert_default_audit_rejects_step_mutation(step, anchor, replacement, "LIBRA_TEST=1")

    def test_rejects_removed_or_weakened_coverage(self):
        recipes = parity.list_recipes(parity.workflow.jobs(self.text))
        for recipe in recipes:
            if recipe.argv[1:3] == ("nextest", "run") and recipe.job in ("compat-redb-gates", "compat-redb-smoke"):
                with self.subTest(recipe=recipe.argv):
                    command = shlex.join(recipe.argv)
                    self.assertIn(command, self.text)
                    replacement = command.replace("--no-tests=fail ", "")
                    self.assertTrue(parity.audit(self.text.replace(command, replacement, 1)))
        for old, new in (
            ("count:${{ matrix.shard }}/12", "count:1/12"),
            ("shard: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]", "shard: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]"),
            ("      fail-fast: false", "      fail-fast: true"),
            ("        if: matrix.shard == 1", "        if: matrix.shard == 2"),
            ("        if: matrix.shard == 1\n", ""),
            ("        if: matrix.shard == 1", "        if: matrix.shard == 1\n        continue-on-error: true"),
            ("    if: needs.format.outputs.matrix_mode == 'full'", "    if: needs.format.outputs.matrix_mode != 'pr-fast'"),
            ("    if: needs.format.outputs.matrix_mode == 'pr-fast'", "    if: needs.format.outputs.matrix_mode == 'pr-fast'\n    continue-on-error: true"),
            ("    branches: [main, 'release/**']", "    branches: [main]"),
            ("prepare sg", "prepare sqlite"),
            ("post rg", "post redb"),
            ("${{ env.CARGO_TARGET_DIR }}/upgrade", "${{ env.CARGO_TARGET_DIR }}/base"),
            (parity.SAMPLER_SHELL, "bash"),
            ("storage-sqlite,otlp --test", "storage-sqlite --test"),
            ('LIBRA_TEST: "1"', 'LIBRA_TEST: "0"'),
            ('$jobs[.].result == "success"', '$jobs[.].result != "failure"'),
            ('.["compat-redb-queue"].result == "success"', '.["compat-redb-queue"].result != "failure"'),
            ("needs: [format, clippy, windows-clippy,", "needs: [format, clippy,"),
            ("    if: always()\n    needs: [format, clippy", "    needs: [format, clippy"),
            ("    name: " + parity.GATE_NAME, "    name: ci-gate"),
            ("          FORMAT_RESULT:", "          IGNORED_FORMAT_RESULT:"),
            ("          if [[ $GITHUB_REF == refs/heads/main || $GITHUB_REF == refs/heads/release/* ]]; then",
             "          if [[ $GITHUB_REF == refs/heads/main ]]; then"),
            ("$GITHUB_REF == refs/heads/ci/backend-agnostic-optimization", "$GITHUB_REF == refs/heads/ci/*"),
            ("        env:\n          FORMAT_RESULT:", "        continue-on-error: true\n        env:\n          FORMAT_RESULT:"),
        ):
            with self.subTest(mutation=old):
                self.assertIn(old, self.text)
                self.assertTrue(parity.audit(self.text.replace(old, new, 1)))

    def test_dynamic_partition_unions_reconcile_six_vs_twelve_and_reject_overlap(self):
        def partitions(legs):
            return [parity.Recipe("test", ("cargo", "nextest", "run", "--features", parity.SQLITE,
                                           "--partition", f"count:{index}/{legs}"), {}, False)
                    for index in range(1, legs + 1)]

        def ids(recipe, *_):
            if "--partition" not in recipe.argv:
                return {("libra", str(index)) for index in range(12)}
            part, count = map(int, recipe.argv[-1].split(":")[1].split("/"))
            return {("libra", str(index)) for index in range(part - 1, 12, count)}

        tree, target = Path("fixture"), Path("target")
        with patch.object(parity, "test_ids", side_effect=ids), redirect_stdout(StringIO()):
            original = parity.partition_ids(partitions(6), parity.SQLITE, tree, target, candidate=False)
            current = parity.partition_ids(partitions(12), parity.SQLITE, tree, target, candidate=True)
            self.assertEqual(original, current)
        with patch.object(parity, "test_ids", return_value={("libra", "duplicate")}), redirect_stdout(StringIO()):
            with self.assertRaisesRegex(ValueError, "overlapping"):
                parity.partition_ids(partitions(12), parity.SQLITE, tree, target, candidate=True)

    def test_backend_union_reports_new_ids_and_rejects_missing_baseline_ids(self):
        before = {("libra", "existing")}
        with redirect_stdout(StringIO()) as output:
            parity.compare_ids("SQLite", before, before | {("libra", "new_fixture_test")}, allow_additions=True)
        self.assertIn("new_fixture_test", output.getvalue())
        with self.assertRaisesRegex(ValueError, "missing"):
            parity.compare_ids("SQLite", before, {("libra", "new_fixture_test")}, allow_additions=True)

    def test_dynamic_nextest_listing_keeps_partition_and_filter_matches(self):
        argv = tuple(shlex.split("cargo nextest run --no-tests=fail --lib -E 'test(/^storage::/)' "
                                 "--partition count:2/6 --no-fail-fast --retries 2"))
        cases = {"storage::one": {"filter-match": {"status": "matches"}},
                 "storage::two": {"filter-match": {"status": "mismatch", "reason": "partition"}}}
        listing = json.dumps({"rust-suites": {"libra": {"testcases": cases}}})
        with patch.object(parity, "run_list", return_value=listing) as run:
            ids = parity.test_ids(parity.Recipe("test", argv, {}, False), Path("new"), Path("target"))
        command, tree, env = run.call_args.args
        self.assertEqual(command, ["cargo", "nextest", "list", "--no-pager", "--message-format", "json",
                                   "--lib", "-E", "test(/^storage::/)", "--partition", "count:2/6"])
        self.assertEqual(env["PAGER"], "cat")
        self.assertEqual(tree, Path("new"))
        self.assertEqual(ids, {("libra", "storage::one")})

    def test_dynamic_cargo_listing_keeps_doctests_and_disambiguates_upgrade_targets(self):
        for recipe_argv, expected in (
            ("cargo test --no-default-features --features storage-sqlite --doc", {"doctest"}),
            ("cargo test --no-default-features --features storage-sqlite,test-upgrade --test upgrade_auto_test "
             "--test upgrade_publish_contract_test -- --test-threads=1", {"upgrade_auto_test", "upgrade_publish_contract_test"}),
        ):
            with self.subTest(recipe=recipe_argv):
                argv = tuple(shlex.split(recipe_argv))
                recipe_env = {"LIBRA_TEST": "1"} if "--test" in argv else {}
                with patch.object(parity, "run_list", side_effect=lambda command, *_: (
                    "ignored: test\n" if "--ignored" in command else "ignored: test\nshared: test\n"
                )) as run:
                    ids = parity.test_ids(parity.Recipe("test", argv, recipe_env, False), Path("new"), Path("target"))
                for call in run.call_args_list:
                    command, _, env = call.args
                    self.assertIn("--list", command)
                    self.assertIn(argv[argv.index("--features") + 1], command)
                    self.assertEqual(env.get("LIBRA_TEST"), recipe_env.get("LIBRA_TEST"))
                self.assertEqual(ids, {(target, "shared") for target in expected})


if __name__ == "__main__":
    unittest.main()
