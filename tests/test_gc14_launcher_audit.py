"""Unit tests for the per-command Rust launcher isolation audit (GC-14 P1-07).

Run with ``pytest -v -p no:cacheprovider tests/test_gc14_launcher_audit.py``.
The engine under test is ``tests/gc14_launcher_audit.py``; every case below is a
synthetic Rust fixture written to a temporary scan root, so no build of the
repository is needed.  Negative controls must produce exactly the finding for
the offending command (and nothing for its siblings); positive controls must
pass without findings.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tests" / "gc14_launcher_audit.py"
sys.path.insert(0, str(SCRIPT.parent))
import gc14_launcher_audit as audit  # noqa: E402

LIBRA = 'env!("CARGO_BIN_EXE_libra")'
PREAMBLE = "use std::process::Command;\nuse std::path::Path;\n\n"
STATS_KEYS = {"entries", "libra_launches_checked", "env_clear_sites_checked", "helper_delegations"}


def run(*argv: str) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, "-B", str(SCRIPT), *argv], capture_output=True, text=True)


class LauncherAuditCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="gc14-launcher-audit-")
        self.root = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)

    def fixture(self, body: str, name: str = "fixture.rs", subdir: str = "") -> Path:
        target = self.root / subdir if subdir else self.root
        target.mkdir(parents=True, exist_ok=True)
        path = target / name
        path.write_text(PREAMBLE + body, encoding="utf-8")
        return path

    def findings(self, name: str = "fixture.rs") -> list:
        findings, stats = audit.audit_launchers(self.root)
        self.assertEqual(set(stats), STATS_KEYS, stats)
        self.assertTrue(all(isinstance(v, int) for v in stats.values()), stats)
        return [f for f in findings if f.startswith(f"{self.root.name}/{name}:")]

    @staticmethod
    def lines(findings: list) -> list:
        return [int(f.split(":", 2)[1]) for f in findings]

    # ------------------------------------------------------------------ #
    # Execution-point and path-sensitive checks
    # ------------------------------------------------------------------ #

    def check_flow(self, body, lines, program="libra", helper=""):
        source = f'fn run() {{\nlet mut cmd = Command::new("{program}");\n{body}\n}}\n{helper}'
        findings, _ = audit.audit_source("case.rs", source)
        self.assertEqual(self.lines(findings), lines, (source, findings))
        return findings

    def test_each_execution_has_its_own_line(self):
        self.check_flow('cmd.status();\ncmd.env("HOME", tmp.path());\ncmd.status();', [3])
        self.check_flow('cmd.arg("x").spawn();\ncmd.output();\ncmd.exec();', [3, 4, 5])
        self.check_flow('cmd.env("HOME", p); cmd.status(); cmd.env("HOME", q); cmd.output();', [])
        self.check_flow('cmd.env("HOME", p); cmd.status(); cmd.env_clear();', [])
        findings, _ = audit.audit_source("case.rs", 'fn run() { Command::new("libra")\n.arg("x")\n.status(); }')
        self.assertEqual(self.lines(findings), [3])

    def test_resets_between_executions(self):
        for reset in ('env_clear()', 'env_remove("HOME")'):
            with self.subTest(reset=reset):
                findings = self.check_flow(
                    f'cmd.env("HOME", p); cmd.status();\ncmd.{reset};\ncmd.status();\ncmd.env("HOME", q);',
                    [5])
                self.assertIn(reset, findings[0])
        self.check_flow('cmd.env("HOME", p).env_remove("OTHER").output();', [])

    def test_branch_meets_and_executions_inside_arms(self):
        self.check_flow('if flag { cmd.env("HOME", p); }\ncmd.status();', [4])
        self.check_flow('if flag { cmd.env("HOME", a); } else { cmd.env("HOME", b); } cmd.status();', [])
        self.check_flow('if a { cmd.env("HOME", p); } else if b { cmd.env("HOME", q); }\ncmd.status();', [4])
        self.check_flow('if a { cmd.env("HOME", p); } else if b { cmd.env("HOME", q); } '
                        'else { cmd.env("HOME", r); } cmd.status();', [])
        self.check_flow('if a { cmd.env("HOME", p); cmd.output(); } else {\ncmd.status(); }', [4])
        self.check_flow('cmd.env("HOME", p); if a { cmd.env_clear(); }\ncmd.status();', [4])
        self.check_flow('cmd.env("HOME", p); if a { cmd.env_clear().env("HOME", q); } cmd.status();', [])
        self.check_flow('if a { return; } cmd.env("HOME", p); cmd.output();', [])

    def test_match_and_optional_blocks(self):
        self.check_flow('match x { A => { cmd.env("HOME", a); } _ => { cmd.env("HOME", b); } } cmd.status();', [])
        self.check_flow('match x { A => cmd.env("HOME", a), _ => cmd.env_clear(), }\ncmd.status();', [4])
        for header in ("while flag", "for x in xs", "loop", "let f = ||", "let f = |x|", "let f = || -> ()"):
            with self.subTest(header=header):
                self.check_flow(header + ' { cmd.env("HOME", p); };\ncmd.output();', [4])
                self.check_flow(header + ' { cmd.status(); cmd.env("HOME", p); };', [3])
        self.check_flow('cmd.env("HOME", p); while flag {\ncmd.status(); cmd.env_clear(); }', [4])
        self.check_flow('{ cmd.env("HOME", p); } cmd.output();', [])

    def test_expression_closures_do_not_prepare_outer_launch(self):
        source = """fn launch(home: &Path) {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    let configure = || cmd.env("HOME", home).get_program().to_owned();
    cmd.spawn();
}"""
        findings, _ = audit.audit_source("case.rs", source)
        self.assertEqual(self.lines(findings), [4])
        for expr in (
            'move || cmd.env("HOME", home)',
            '|x| cmd.env("HOME", x)',
            'async move |(x, _): (&Path, usize)| cmd.env("HOME", x)',
            'call(|_| cmd.env("HOME", home))',
            'match x { _ => || cmd.env("HOME", home), }',
            '[|| cmd.env("HOME", choose(a, b))]',
        ):
            with self.subTest(expr=expr):
                self.check_flow(f'let configure = {expr};\ncmd.spawn();', [4])
        self.check_flow('let f = || cmd.spawn();', [3])
        self.check_flow('match x { _ => move |x, y| cmd.spawn(), }', [3])
        self.check_flow('return |x, y| cmd.spawn();', [3])
        self.check_flow('let f = || cmd.env("HOME", home).spawn();\ncmd.output();', [4])
        self.check_flow('call(|| foo(a, b), cmd.env("HOME", home)); cmd.spawn();', [])

    def test_binary_or_is_not_a_closure(self):
        for condition in ('flags & (A | B) != 0', 'a | b', 'a || b'):
            with self.subTest(condition=condition):
                self.check_flow(f'if {condition} {{ cmd.env("HOME", home); }}\ncmd.spawn();', [4])
                self.check_flow(f'if {condition} {{ cmd.env("HOME", home); }} '
                                'else { cmd.env("HOME", other); } cmd.spawn();', [])
        self.check_flow('let flags = a | b | { cmd.env("HOME", home); c }; cmd.spawn();', [])

    def test_helper_execution_and_exit_paths(self):
        bad = 'fn run_bad(cmd: &mut Command) {\nlet _ = cmd.status(); cmd.env("HOME", "/isolated"); }'
        self.check_flow('run_bad(&mut cmd);', [6], helper=bad)
        self.check_flow('cmd.env("HOME", p); run_bad(&mut cmd);', [], helper=bad)
        early = 'fn prep(cmd: &mut Command) { if flag { return; } cmd.env("HOME", p); }'
        self.check_flow('prep(&mut cmd);\ncmd.status();', [4], helper=early)
        self.check_flow('if flag { cmd.env("HOME", p); } cmd', [2])
        self.check_flow('unknown(&mut cmd);\ncmd.env("HOME", p);', [3])
        self.check_flow('unknown(cmd.env("HOME", p));', [])
        for source in (bad, early):
            model = audit.FileModel(source, audit.lex(source))
            self.assertFalse(model.helper_isolates(model.fns[0], "cmd", set()))

    def test_nested_function_items_only_run_at_call_sites(self):
        local = 'fn prep(cmd: &mut Command) { cmd.env("HOME", p); return; }'
        self.check_flow(local + '\ncmd.status();', [4])
        self.check_flow(local + '\nprep(&mut cmd); cmd.status();', [])

    def test_parent_setup_must_be_proven_neutral(self):
        self.fixture('fn run() { let mut c = Command::new("libra");\n'
                     'super::setup(&mut c);\nc.env("HOME", p).output(); }', "run.rs", "commands")
        for body, expected in [('c.env("PATH", path);', []), ('c.status();', [5]), ('other(c);', [5])]:
            with self.subTest(body=body):
                self.fixture(f'fn setup(c: &mut Command) {{ {body} }}', "mod.rs", "commands")
                self.assertEqual(self.lines(self.findings("commands/run.rs")), expected)

    def test_helper_parameter_specificity_and_fluent_arguments(self):
        helper = 'fn run_pair(a: &mut Command, b: &mut Command) { a.env("HOME", p);\nb.exec(); }'
        model = audit.FileModel(helper, audit.lex(helper))
        self.assertTrue(model.helper_isolates(model.fns[0], "a", set()))
        self.assertFalse(model.helper_isolates(model.fns[0], "b", set()))
        self.check_flow('run_pair(&mut other, cmd.arg("test"));', [6], helper=helper)
        source = 'fn launch(mut c: Command) {\nc.arg("x").env_clear();\nc.spawn();\nc.env("HOME", p); }'
        findings, _ = audit.audit_source("case.rs", source)
        self.assertEqual(self.lines(findings), [3])
        source = 'fn run() { let mut c = gc14::repo_command(cwd, args);\nc.env_remove("HOME").output(); }'
        findings, _ = audit.audit_source("case.rs", source)
        self.assertEqual(self.lines(findings), [2])

    def test_non_libra_clear_must_reach_execution(self):
        self.check_flow('cmd.status(); cmd.env_clear().env("HOME", p); cmd.output();', [], "git")
        self.check_flow('if x { cmd.env_clear(); } else { cmd.status(); }\ncmd.output();', [4], "git")
        self.check_flow('if x { cmd.env_clear().env("HOME", p); } cmd.output();', [], "git")

    # ------------------------------------------------------------------ #
    # Negative controls
    # ------------------------------------------------------------------ #

    def test_inherited_env_direct_launch_without_env_clear_fails(self):
        """A direct Libra launch that merely inherits the ambient environment fails."""
        path = self.fixture(
            "fn inherited() {\n"
            f"    let output = Command::new({LIBRA}).args([\"status\"]).output();\n"
            "    let _ = output;\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [5], findings)
        self.assertRegex(findings[0], r"^[\w./-]+fixture\.rs:5: direct Libra launch Command::new\(env!\(\"CARGO_BIN_EXE_libra\"\)\) without a private HOME \(inherits the ambient environment\)$")
        self.assertEqual(path.stat().st_size, len(PREAMBLE) + len("fn inherited() {\n    let output = Command::new(env!(\"CARGO_BIN_EXE_libra\")).args([\"status\"]).output();\n    let _ = output;\n}\n"))

    def test_option_env_and_string_libra_programs_are_libra_launches(self):
        self.fixture(
            "fn a() {\n"
            "    let x = Command::new(option_env!(\"CARGO_BIN_EXE_libra\")).output();\n"
            "    let y = Command::new(\"libra\").output();\n"
            "    let z = Command::new(libra_bin()).output();\n"
            "    let libra = env!(\"CARGO_BIN_EXE_libra\");\n"
            "    let w = Command::new(libra).output();\n"
            "    let bin = std::fs::canonicalize(env!(\"CARGO_BIN_EXE_libra\")).unwrap();\n"
            "    let v = Command::new(&bin).output();\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [5, 6, 7, 9, 11], findings)
        _, stats = audit.audit_launchers(self.root)
        self.assertEqual(stats["libra_launches_checked"], 5)
        self.assertEqual(stats["entries"], 5)

    def test_sibling_commands_are_judged_separately(self):
        """HOME on ``cmd1`` never satisfies ``cmd2`` (inherited env or env_clear without HOME)."""
        body = (
            "fn siblings(home: &Path) {\n"
            "    let mut cmd1 = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd1.env(\"HOME\", home);\n"
            "    let _ = cmd1.output();\n"
            f"    let mut cmd2 = Command::new({LIBRA});\n"
            "    cmd2.args([\"status\"]);\n"
            "    let _ = cmd2.output();\n"
            "    let mut cmd3 = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd3.env_clear().env(\"PATH\", \"/usr/bin:/bin\");\n"
            "    let _ = cmd3.status();\n"
            "    let mut cmd4 = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd4.env(\"HOME\", home);\n"
            "    let _ = cmd4.output();\n"
            "}\n"
        )
        self.fixture(body)
        findings = self.findings()
        self.assertEqual(self.lines(findings), [10, 13], findings)
        self.assertRegex(findings[0], r": direct Libra launch .* without a private HOME")
        self.assertRegex(findings[1], r": env_clear\(\) without a private HOME \(command `cmd3` bound from line 11\)", findings[1])
        _, stats = audit.audit_launchers(self.root)
        self.assertEqual(stats, {"entries": 4, "libra_launches_checked": 4, "env_clear_sites_checked": 1, "helper_delegations": 0})

    def test_env_clear_without_home_on_first_command_only(self):
        """``cmd1`` clears the environment without HOME while ``cmd2`` sets it: only ``cmd1`` fails."""
        body = (
            "fn pair(home: &Path) {\n"
            "    let mut cmd1 = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd1.env_clear();\n"
            "    cmd1.env(\"PATH\", \"/usr/bin\");\n"
            "    let _ = cmd1.output();\n"
            "    let mut cmd2 = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd2.env_clear();\n"
            "    cmd2.env(\"HOME\", home);\n"
            "    let _ = cmd2.output();\n"
            "}\n"
        )
        self.fixture(body)
        findings = self.findings()
        self.assertEqual(self.lines(findings), [8], findings)
        self.assertRegex(findings[0], r"env_clear\(\) without a private HOME \(command `cmd1` bound from line 5\)")

    def test_env_clear_after_home_discards_the_evidence(self):
        self.fixture(
            "fn order(home: &Path) {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.env(\"HOME\", home);\n"
            "    cmd.env_clear();\n"
            "    let _ = cmd.output();\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [8], findings)
        self.assertIn("env_clear() without a private HOME", findings[0])

    def test_system_temp_home_roots_fail(self):
        for root in ("/tmp", "/private/tmp", "/var/tmp", "/var/folders", "/dev/shm"):
            with self.subTest(root=root):
                fresh = self.root / root.strip("/").replace("/", "_")
                fresh.mkdir()
                path = fresh / "tmp.rs"
                path.write_text(
                    PREAMBLE
                    + "fn t() {\n"
                    f"    let _ = Command::new({LIBRA}).env(\"HOME\", \"{root}\").output();\n"
                    f"    let _ = Command::new({LIBRA}).env(\"HOME\", \"{root}/home\").output();\n"
                    f"    let mut c = Command::new({LIBRA});\n"
                    f"    c.env(\"HOME\", std::path::Path::new(\"{root}\").join(\"home\"));\n"
                    "    let _ = c.output();\n"
                    "}\n",
                    encoding="utf-8",
                )
                findings, _ = audit.audit_launchers(self.root)
                own = [f for f in findings if f"tmp.rs" in f]
                self.assertEqual([int(f.split(":", 2)[1]) for f in own], [5, 6, 9], own)
                self.assertTrue(all("system temp root" in f for f in own), own)
                path.unlink()

    def test_ambient_home_copy_is_not_private(self):
        self.fixture(
            "fn t() {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.env_clear();\n"
            "    cmd.env(\"HOME\", std::env::var(\"HOME\").unwrap());\n"
            "    let _ = cmd.output();\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [8], findings)
        self.assertIn("HOME is copied from the ambient environment", findings[0])

    def test_reassigned_shadowing_variable_resets_per_binding(self):
        """``let mut cmd`` a second time starts a fresh command; neither binding inherits the other's evidence."""
        good_then_bad = (
            "fn shadow(home: &Path) {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.env(\"HOME\", home);\n"
            "    let _ = cmd.output();\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.env_clear().env(\"PATH\", \"/usr/bin\");\n"
            "    let _ = cmd.output();\n"
            "}\n"
        )
        self.fixture(good_then_bad, "a.rs")
        self.fixture(good_then_bad.replace("cmd.env(\"HOME\", home);", "cmd.env(\"PATH\", \"/x\");").replace("cmd.env_clear().env(\"PATH\", \"/usr/bin\");", "cmd.env(\"HOME\", home);"), "b.rs")
        findings, stats = audit.audit_launchers(self.root)
        a = [f for f in findings if "/a.rs:" in f]
        b = [f for f in findings if "/b.rs:" in f]
        self.assertEqual([int(f.split(":", 2)[1]) for f in a], [10], a)
        self.assertRegex(a[0], r"env_clear\(\) without a private HOME \(command `cmd` bound from line 8\)")
        self.assertEqual([int(f.split(":", 2)[1]) for f in b], [7], b)
        self.assertEqual(stats["libra_launches_checked"], 4)

    def test_inner_block_shadowing_does_not_leak_to_the_outer_command(self):
        self.fixture(
            "fn nested(home: &Path) {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    let _ = cmd.output();\n"
            "    if home.exists() {\n"
            "        let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "        cmd.env(\"HOME\", home);\n"
            "        let _ = cmd.output();\n"
            "    }\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [6], findings)

    def test_git_env_clear_without_home_fails_but_plain_git_is_unchecked(self):
        self.fixture(
            "fn t(home: &Path) {\n"
            "    let _ = Command::new(\"git\").current_dir(home).output();\n"
            "    let mut g = Command::new(\"git\");\n"
            "    g.env_clear();\n"
            "    g.env(\"PATH\", \"/usr/bin\");\n"
            "    let _ = g.status();\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [9], findings)
        self.assertIn("env_clear() without a private HOME (command `g`", findings[0])

    def test_non_isolating_local_helper_does_not_satisfy_the_command(self):
        self.fixture(
            "fn set_path(cmd: &mut Command) { cmd.env_clear(); cmd.env(\"PATH\", \"/usr/bin\"); }\n"
            "fn t() {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    set_path(&mut cmd);\n"
            "    let _ = cmd.output();\n"
            "}\n"
        )
        findings = self.findings()
        self.assertEqual(self.lines(findings), [4, 8], findings)
        self.assertIn("env_clear() without a private HOME (parameter `cmd` of fn `set_path`)", findings[0])
        self.assertIn("env_clear() without a private HOME (command `cmd`", findings[1])

    def test_comments_and_literals_are_not_code(self):
        self.fixture(
            "// Command::new(env!(\"CARGO_BIN_EXE_libra\")) and cmd.env_clear() in a comment\n"
            "/* nested /* Command::new */ env_clear() */\n"
            "fn noise() {\n"
            "    let s = r#\"Command::new(env!(\"CARGO_BIN_EXE_libra\")); cmd.env_clear();\"#;\n"
            "    let t = \"Command::new(\\\"libra\\\").env_clear()\";\n"
            "    let u = \"HOME\"; // .env(\"HOME\", \"/tmp\")\n"
            "    let c = '{';\n"
            "    let _ = (s, t, u, c);\n"
            "}\n"
        )
        findings, stats = audit.audit_launchers(self.root)
        # Nothing was inspected: that is a fail-closed finding, not a pass.
        self.assertEqual([f for f in findings if "fixture.rs" in f], [])
        self.assertEqual(stats["entries"], 0)
        self.assertEqual(len(findings), 1)
        self.assertIn("no Libra launch or env_clear() site was inspected", findings[0])

    # ------------------------------------------------------------------ #
    # Positive controls
    # ------------------------------------------------------------------ #

    def assert_clean(self, body: str, expected: dict) -> None:
        self.fixture(body)
        findings, stats = audit.audit_launchers(self.root)
        self.assertEqual(findings, [], findings)
        for key, value in expected.items():
            self.assertEqual(stats[key], value, (key, stats))

    def test_fluent_env_home_passes(self):
        self.assert_clean(
            "fn t(home: &Path) {\n"
            f"    let status = Command::new({LIBRA}).env_clear().env(\"PATH\", \"/usr/bin\").env(\"HOME\", home).status();\n"
            "    let _ = status;\n"
            "}\n",
            {"entries": 1, "libra_launches_checked": 1, "env_clear_sites_checked": 1, "helper_delegations": 0},
        )

    def test_variable_env_home_passes(self):
        self.assert_clean(
            "fn t(home: &Path) {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.args([\"status\"]).current_dir(home);\n"
            "    cmd.env(\"HOME\", home);\n"
            "    let _ = cmd.output()?;\n"
            "}\n",
            {"entries": 1, "libra_launches_checked": 1, "env_clear_sites_checked": 0, "helper_delegations": 0},
        )

    def test_literal_envs_can_set_home_or_leave_it_unchanged(self):
        self.assert_clean(
            "fn t(home: &Path) {\n"
            "    let _ = Command::new(env!(\"CARGO_BIN_EXE_libra\")).env_clear().envs([(\"HOME\", home)]).output();\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.env_clear().env(\"HOME\", home);\n"
            "    cmd.envs([(\"RUST_LOG\", \"debug\")]);\n"
            "    let _ = cmd.output();\n"
            "}\n",
            {"entries": 2, "libra_launches_checked": 2, "env_clear_sites_checked": 2, "helper_delegations": 0},
        )

    def test_dynamic_envs_requires_new_isolation(self):
        for pairs in ('std::env::vars_os()', 'std::env::vars()', 'extra_env', 'map',
                      'pairs.iter().copied()', '[(key, val), ("HOME", home)]',
                      '[("HOME", home), pair]', '[("HOME", home)].into_iter().chain(extra)'):
            with self.subTest(pairs=pairs):
                body = f'cmd.env("HOME", home); cmd.envs({pairs});\n'
                findings = self.check_flow(body + 'cmd.spawn();', [4])
                self.assertIn('dynamic .envs(...)', findings[0])
                self.check_flow(body + 'cmd.env("HOME", home).output();', [])
        self.check_flow('cmd.env_clear().env("HOME", home).envs(pairs.iter().copied()).output();',
                        [3], program="node")
        self.check_flow('cmd.env_clear().envs(std::env::vars_os()).output();', [3])

    def test_literal_envs_tracks_only_keys_in_order(self):
        for prefix in ('', '&', 'vec!'):
            with self.subTest(prefix=prefix):
                self.check_flow(f'cmd.envs({prefix}[("HOME", home), ("LOG", "/tmp"),]).output();', [])
                self.check_flow(f'cmd.envs({prefix}[("HOME", home), ("HOME", "/tmp")]).output();', [3])
        self.check_flow('cmd.envs([("LOG", "HOME")]).output();', [3])
        self.check_flow('cmd.envs([(r"HOME", r"/tmp/bad")]).output();', [3])
        self.check_flow('cmd.env("HOME", home).envs([("RUST_LOG", "debug"), ("FOO", bar)]).output();', [])

    def test_omitted_home_requires_safe_userprofile(self):
        bundle = ('cmd.env("LIBRA_TEST_HOME", home).env("LIBRA_TEST", "1")'
                  '.env("XDG_CONFIG_HOME", xdg).env("LIBRA_CONFIG_GLOBAL_DB", global)'
                  '.env("LIBRA_CONFIG_SYSTEM_DB", system);')
        cleared = 'cmd.env_clear(); ' + bundle
        for setter in ('env("USERPROFILE", std::env::var_os("USERPROFILE").unwrap())',
                       'env("USERPROFILE", "/tmp/bad")', 'envs([("USERPROFILE", "/tmp/bad")])',
                       'env("USERPROFILE", 42)'):
            with self.subTest(setter=setter):
                findings = self.check_flow(f'{cleared} cmd.{setter};\ncmd.spawn();', [4])
                self.assertIn('USERPROFILE', findings[0])
        for setter in ('env("USERPROFILE", home)', 'env("USERPROFILE", "")',
                       'env("USERPROFILE", home).env_remove("USERPROFILE")',
                       'env("USERPROFILE", "/tmp").env_remove("USERPROFILE")',
                       'env_remove("HOME")', 'env("HOME", "")'):
            with self.subTest(setter=setter):
                self.check_flow(f'{cleared} cmd.{setter}; cmd.spawn();', [])
        removed = 'cmd.env_remove("HOME"); ' + bundle
        self.assertIn('USERPROFILE', self.check_flow(removed + ' cmd.spawn();', [3])[0])
        self.check_flow(removed + ' cmd.env_remove("USERPROFILE").spawn();', [])
        self.check_flow(removed + ' cmd.env("USERPROFILE", home).spawn();', [])
        self.check_flow(cleared + ' cmd.envs(map).spawn();', [3])
        self.check_flow(cleared + ' cmd.envs(map).env_remove("HOME").env_remove("USERPROFILE").spawn();', [3])
        self.check_flow('cmd.envs(map); ' + cleared + ' cmd.spawn();', [])

    def test_approved_helper_delegation_passes(self):
        self.assert_clean(
            "struct Env;\n"
            "impl Env { fn apply_isolated_env(&self, cmd: &mut Command) { cmd.env_clear(); cmd.env(\"HOME\", \"/home/x\"); } }\n"
            "fn t(env: &Env) {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    env.apply_isolated_env(&mut cmd);\n"
            "    let _ = cmd.output();\n"
            "    let mut d = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    with_isolated_home(&mut d);\n"
            "    run_libra_command_with_env(&mut d, &[]);\n"
            "    let _ = d.output();\n"
            "}\n",
            # Counts both Libra launches plus the audited `env_clear()` inside `apply_isolated_env`.
            {"entries": 3, "libra_launches_checked": 2, "env_clear_sites_checked": 1, "helper_delegations": 2},
        )

    def test_gc14_launcher_sites_pass(self):
        self.assert_clean(
            "fn t(cwd: &Path) {\n"
            "    let out = gc14::repo_command(cwd, &[\"status\"]).output();\n"
            "    let probe = gc14::run_probe(&[\"--version\"]);\n"
            "    let mut cmd = Command::new(gc14::libra_bin());\n"
            "    gc14::repo_identity(cwd).unwrap().apply_isolated_env(&mut cmd);\n"
            "    let _ = (out, probe, cmd);\n"
            "}\n",
            {"entries": 3, "libra_launches_checked": 3, "env_clear_sites_checked": 0, "helper_delegations": 3},
        )

    def test_local_helper_delegating_mut_command_passes(self):
        self.assert_clean(
            "fn isolate(cmd: &mut Command, home: &Path) {\n"
            "    cmd.env_clear();\n"
            "    cmd.env(\"HOME\", home);\n"
            "}\n"
            "fn inner(cmd: &mut std::process::Command, home: &Path) -> std::process::Output { isolate(cmd, home); cmd.output().unwrap() }\n"
            "fn t(home: &Path) {\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    let _ = inner(&mut cmd, home);\n"
            "}\n",
            # Counts both the delegated launch site and the helper's `env_clear()`.
            {"entries": 2, "libra_launches_checked": 1, "env_clear_sites_checked": 1, "helper_delegations": 1},
        )

    def test_fluent_command_handed_to_isolating_helper_passes(self):
        self.assert_clean(
            "fn run_isolated(cmd: &mut Command) -> std::process::Output { cmd.env_clear(); cmd.env(\"HOME\", \"/private-home\"); cmd.output().unwrap() }\n"
            "fn t() {\n"
            f"    let _ = run_isolated(&mut Command::new({LIBRA}));\n"
            "}\n",
            # Counts both the delegated fluent launch site and the helper's `env_clear()`.
            {"entries": 2, "libra_launches_checked": 1, "env_clear_sites_checked": 1, "helper_delegations": 1},
        )

    def test_helper_returning_isolated_command_passes(self):
        self.assert_clean(
            "fn libra_command(cwd: &Path) -> Command {\n"
            "    let home = cwd.join(\".libra-test-home\");\n"
            "    let mut cmd = Command::new(env!(\"CARGO_BIN_EXE_libra\"));\n"
            "    cmd.current_dir(cwd).env(\"HOME\", &home).env(\"LIBRA_TEST\", \"1\");\n"
            "    cmd\n"
            "}\n",
            {"entries": 1, "libra_launches_checked": 1, "env_clear_sites_checked": 0, "helper_delegations": 0},
        )

    def test_non_libra_commands_are_only_checked_for_env_clear(self):
        self.fixture(
            "fn t(home: &Path) {\n"
            "    let _ = Command::new(\"git\").current_dir(home).output();\n"
            "    let _ = Command::new(std::env::current_exe().unwrap()).output();\n"
            "    let mut n = Command::new(\"python3\");\n"
            "    n.arg(\"-c\");\n"
            "    let _ = n.output();\n"
            "}\n"
        )
        findings, stats = audit.audit_launchers(self.root)
        self.assertEqual(stats, {"entries": 3, "libra_launches_checked": 0, "env_clear_sites_checked": 0, "helper_delegations": 0})
        # Those launches carry no isolation claim, so a scan that only saw them is not a pass.
        self.assertEqual(len(findings), 1)
        self.assertIn("an empty scan is not a pass", findings[0])

    def test_scan_skips_build_dirs_and_symlinks(self):
        (self.root / "target").mkdir()
        (self.root / ".libra").mkdir()
        (self.root / "node_modules").mkdir()
        (self.root / "target" / "bad.rs").write_text(f"let x = Command::new({LIBRA});\n", encoding="utf-8")
        (self.root / ".libra" / "bad.rs").write_text(f"let x = Command::new({LIBRA});\n", encoding="utf-8")
        (self.root / "node_modules" / "bad.rs").write_text(f"let x = Command::new({LIBRA});\n", encoding="utf-8")
        self.fixture(
            "fn t(home: &Path) {\n"
            f"    let _ = Command::new({LIBRA}).env(\"HOME\", home).output();\n"
            "}\n",
            "good.rs",
            "sub/dir",
        )
        outside = self.root.parent / f"{self.root.name}-outside.rs"
        outside.write_text(f"let x = Command::new({LIBRA});\n", encoding="utf-8")
        self.addCleanup(outside.unlink, missing_ok=True)
        try:
            os.symlink(outside, self.root / "linked.rs")
        except (OSError, NotImplementedError):
            pass
        findings, stats = audit.audit_launchers(self.root)
        self.assertEqual(findings, [], findings)
        self.assertEqual(stats["entries"], 1)

    # ------------------------------------------------------------------ #
    # API and CLI contract
    # ------------------------------------------------------------------ #

    def test_empty_scan_fails_closed_and_missing_root_raises(self):
        (self.root / "empty").mkdir()
        findings, stats = audit.audit_launchers(self.root / "empty")
        self.assertEqual(stats, {"entries": 0, "libra_launches_checked": 0, "env_clear_sites_checked": 0, "helper_delegations": 0})
        self.assertEqual(len(findings), 1)
        self.assertTrue(findings[0].startswith("empty:0: "), findings[0])
        with self.assertRaises(RuntimeError):
            audit.audit_launchers(self.root / "missing")

    def test_cli_exit_codes_and_output_shape(self):
        bad_root = self.root / "bad-root"
        bad_root.mkdir()
        bad = bad_root / "bad.rs"
        bad.write_text(PREAMBLE + f"fn t() {{ let _ = Command::new({LIBRA}).output(); }}\n", encoding="utf-8")
        clean_dir = self.root / "clean"
        clean_dir.mkdir()
        (clean_dir / "ok.rs").write_text(PREAMBLE + f"fn t(home: &Path) {{ let _ = Command::new({LIBRA}).env(\"HOME\", home).output(); }}\n", encoding="utf-8")

        failed = run(str(bad_root))
        self.assertEqual(failed.returncode, 3, failed.stdout + failed.stderr)
        self.assertRegex(failed.stdout.splitlines()[0], rf"^bad-root/bad\.rs:4: direct Libra launch Command::new\(env!\(\"CARGO_BIN_EXE_libra\"\)\) without a private HOME")
        self.assertEqual(failed.stdout.splitlines()[-1][:4], "FAIL")

        passed = run(str(clean_dir))
        self.assertEqual(passed.returncode, 0, passed.stdout + passed.stderr)
        self.assertRegex(passed.stdout, r"^PASS launcher-audit scan=.*entries=1 libra_launches=1 env_clear_sites=0 helper_delegations=0 findings=0$")

        structured = run(str(bad_root), "--json")
        self.assertEqual(structured.returncode, 3)
        report = json.loads(structured.stdout)
        self.assertIs(report["ok"], False)
        self.assertEqual(report["scan_root"], str(bad_root))
        self.assertEqual(len(report["findings"]), 1)
        self.assertEqual(report["stats"]["libra_launches_checked"], 1)

        usage = run("--no-such-flag")
        self.assertEqual(usage.returncode, 2)
        self.assertEqual(run(str(self.root / "missing")).returncode, 4)
        self.assertEqual(bad.exists(), True)

    def test_script_is_executable_and_module_is_read_only(self):
        self.assertTrue(os.access(SCRIPT, os.X_OK))
        self.assertFalse(SCRIPT.stat().st_mode & 0o022)

    # ------------------------------------------------------------------ #
    # The real ``tests/`` tree
    # ------------------------------------------------------------------ #

    def test_parameter_command_env_clear_is_audited(self):
        """A helper accepting `&mut Command` and calling `env_clear()` must also isolate `HOME`."""
        self.fixture(
            (
                'fn launch_bad(cmd: &mut std::process::Command) {\n'
                '    cmd.env_clear();\n'
                '    cmd.env("PATH", "/usr/bin");\n'
                '}\n'
                'fn launch_ok(cmd: &mut std::process::Command, home: &Path) {\n'
                '    cmd.env_clear();\n'
                '    cmd.env("HOME", home);\n'
                '}\n'
            ),
            "param.rs",
        )
        findings, stats = audit.audit_launchers(self.root)
        self.assertEqual(stats["env_clear_sites_checked"], 2)
        self.assertEqual(len(findings), 1, findings)
        self.assertEqual(self.lines(findings), [5], findings)
        self.assertIn("env_clear() without a private HOME (parameter `cmd` of fn `launch_bad`)", findings[0])

    def test_real_tests_tree_audit_has_zero_findings(self):
        """After Wave 1 Round 2 remediation, every inspected launcher and env_clear site in `tests/` passes."""
        findings, stats = audit.audit_launchers(ROOT / "tests")
        self.assertGreaterEqual(stats["libra_launches_checked"], 450)
        self.assertGreaterEqual(stats["env_clear_sites_checked"], 159)
        self.assertEqual(set(stats), STATS_KEYS)
        self.assertEqual(findings, [], f"unexpected launcher findings in tests/: {findings}")

    def test_libra_test_home_no_home_bundle_fail_closed(self):
        """Omitting HOME after env_clear() is safe only with LIBRA_TEST=1, private LIBRA_TEST_HOME, and all 3 config DB/XDG vars."""
        ok_src = (
            'fn run(home: &Path, omit_home: bool) {\n'
            '    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));\n'
            '    cmd.env_clear()\n'
            '       .env("LIBRA_TEST_HOME", home)\n'
            '       .env("LIBRA_TEST", "1")\n'
            '       .env("XDG_CONFIG_HOME", home.join(".config"))\n'
            '       .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))\n'
            '       .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"));\n'
            '    if !omit_home { cmd.env("HOME", home); }\n'
            '    cmd.spawn();\n'
            '}\n'
        )
        findings, _ = audit.audit_source("bundle.rs", ok_src)
        self.assertEqual(findings, [], findings)

        bad_cases = [
            ("missing_libra_test", ok_src.replace('.env("LIBRA_TEST", "1")', '.env("LIBRA_TEST", "0")')),
            ("missing_global_db", ok_src.replace('.env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))', '.env("PATH", "/usr/bin")')),
            ("missing_env_clear", ok_src.replace('.env_clear()', '')),
            ("system_temp_test_home", ok_src.replace('.env("LIBRA_TEST_HOME", home)', '.env("LIBRA_TEST_HOME", "/tmp/bad")')),
        ]
        for label, src in bad_cases:
            findings, _ = audit.audit_source(f"{label}.rs", src)
            self.assertEqual(len(findings), 1, (label, findings))


if __name__ == "__main__":
    unittest.main()
