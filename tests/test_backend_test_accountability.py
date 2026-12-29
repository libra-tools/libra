"""Pytest coverage for tests/check_backend_test_accountability.py and
tests/check_storage_coverage.py (SQR-02 Wave 1 accountability + frozen test baseline).

Runs against both the real checkout and isolated synthetic/mirrored repositories
in pytest tmp_path so injections never touch the working tree.
"""

import csv
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / "tests" / "check_backend_test_accountability.py"
COVERAGE_SCRIPT_PATH = REPO_ROOT / "tests" / "check_storage_coverage.py"
LEDGER_REL = Path("tests/backend-test-ledger.tsv")
BASELINE_REL = Path("tests/storage_coverage_baseline.json")


def _load_checker_module():
    spec = importlib.util.spec_from_file_location("backend_test_checker", SCRIPT_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _load_coverage_module():
    spec = importlib.util.spec_from_file_location("storage_coverage_checker", COVERAGE_SCRIPT_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


checker = _load_checker_module()
coverage = _load_coverage_module()


def run_coverage(repo_root: Path, *extra_args):
    cmd = [sys.executable, "-B", str(COVERAGE_SCRIPT_PATH), "--repo-root", str(repo_root)]
    cmd.extend(extra_args)
    return subprocess.run(cmd, capture_output=True, text=True, timeout=300)


def run_cli(repo_root: Path, *extra_args, ledger: Path = None):
    cmd = [
        sys.executable,
        str(SCRIPT_PATH),
        "--repo-root",
        str(repo_root),
    ]
    if ledger is not None:
        cmd.extend(["--ledger", str(ledger)])
    cmd.extend(extra_args)
    return subprocess.run(cmd, capture_output=True, text=True, timeout=180)


def parse_summary_kv(stdout: str) -> dict:
    out = {}
    for line in stdout.splitlines():
        if ": " in line and not line.startswith("{"):
            k, v = line.split(": ", 1)
            out[k.strip()] = v.strip()
    return out


def read_ledger_rows(path: Path) -> list:
    with path.open(newline="", encoding="utf-8") as f:
        return list(csv.DictReader(f, delimiter="\t"))


def write_ledger_rows(path: Path, rows: list) -> None:
    cols = checker.LEDGER_COLUMNS
    lines = ["\t".join(cols)]
    for r in rows:
        lines.append("\t".join(str(r[c]) for c in cols))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def make_synthetic_repo(base: Path) -> Path:
    root = base / "synthetic"
    (root / "tests" / "command").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "synthetic"\nversion = "0.1.0"\n\n'
        '[[test]]\nname = "alpha_test"\npath = "tests/alpha_test.rs"\n\n'
        '[[test]]\nname = "beta_test"\npath = "tests/beta_test.rs"\n\n'
        '[[test]]\nname = "gated_net"\npath = "tests/gated_net.rs"\nrequired-features = ["test-network"]\n',
        encoding="utf-8",
    )
    (root / "tests" / "INDEX.md").write_text(
        "# INDEX\n\n| target | wave | purpose | src |\n|---|---|---|---|\n"
        "| `alpha_test` | 1 | alpha | `src/` |\n"
        "| `beta_test` | 1 | beta | `src/` |\n"
        "| `gated_net` | 3 | net | `src/` |\n",
        encoding="utf-8",
    )
    (root / "tests" / "alpha_test.rs").write_text(
        '#[test]\nfn alpha_one() {}\n\n#[cfg(feature = "storage-sqlite")]\n#[test]\nfn alpha_sqlite_only() {}\n',
        encoding="utf-8",
    )
    (root / "tests" / "beta_test.rs").write_text(
        '#![cfg(feature = "storage-sqlite")]\n#[test]\nfn beta_sqlite_file() {}\n',
        encoding="utf-8",
    )
    (root / "tests" / "gated_net.rs").write_text(
        '#[test]\nfn net_smoke() {}\n',
        encoding="utf-8",
    )
    rows, _stats, _infos = checker.build_expected_ledger_rows(root)
    checker.write_ledger(rows, root / LEDGER_REL)
    return root


def make_rich_synthetic_repo(base: Path) -> Path:
    """Synthetic repo + crate-level Redb-only root, inline/out-of-line module gates,
    `#[ignore]`, `#[cfg_attr(unix, test)]` and a tokio test (exact counts pinned below)."""
    root = make_synthetic_repo(base)
    cargo = (root / "Cargo.toml").read_text(encoding="utf-8")
    cargo += (
        '\n[[test]]\nname = "gamma_test"\npath = "tests/gamma_test.rs"\n\n'
        '[[test]]\nname = "delta_test"\npath = "tests/delta_test.rs"\n'
    )
    (root / "Cargo.toml").write_text(cargo, encoding="utf-8")
    with (root / "tests" / "INDEX.md").open("a", encoding="utf-8") as f:
        f.write("| `gamma_test` | 1 | gamma | `src/` |\n| `delta_test` | 1 | delta | `src/` |\n")
    (root / "tests" / "gamma_test.rs").write_text(
        '#![cfg(feature = "storage-redb")]\n#[test]\nfn gamma_redb_only() {}\n\n'
        '#[test]\n#[ignore]\nfn gamma_ignored_redb() {}\n',
        encoding="utf-8",
    )
    (root / "tests" / "delta_test.rs").write_text(
        "mod gated {\n"
        '    #[cfg(feature = "storage-sqlite")]\n    #[test]\n    fn inline_mod_sqlite() {}\n'
        "    #[test]\n    fn inline_mod_plain() {}\n}\n"
        '#[cfg(feature = "storage-redb")]\nmod gated_redb {\n    #[test]\n    fn inline_mod_redb() {}\n}\n\n'
        '#[cfg(feature = "storage-redb")]\nmod helper;\n\n'
        '#[test]\n#[ignore = "needs live daemon"]\nfn delta_ignored() {}\n\n'
        '#[cfg_attr(unix, test)]\nfn delta_cfg_attr_test() {}\n\n'
        '#[tokio::test(flavor = "multi_thread", worker_threads = 1)]\nasync fn delta_tokio() {}\n',
        encoding="utf-8",
    )
    (root / "tests" / "helper.rs").write_text(
        '#[test]\nfn helper_inherited_redb() {}\n', encoding="utf-8"
    )
    rows, _stats, _infos = checker.build_expected_ledger_rows(root)
    checker.write_ledger(rows, root / LEDGER_REL)
    return root


def copy_real_tree(dst: Path) -> Path:
    """Mirror Cargo.toml and tests/ (.rs sources + INDEX.md + ledger) into a temp dir."""
    root = dst / "mirror"
    root.mkdir()
    shutil.copy2(REPO_ROOT / "Cargo.toml", root / "Cargo.toml")

    def keep_only_sources(directory, names):
        ignored = []
        for name in names:
            full = Path(directory) / name
            if full.is_dir():
                continue
            if name.endswith(".rs") or name in ("INDEX.md", "backend-test-ledger.tsv", BASELINE_REL.name):
                continue
            ignored.append(name)
        return ignored

    shutil.copytree(
        REPO_ROOT / "tests",
        root / "tests",
        ignore=keep_only_sources,
    )
    return root


# ---------------------------------------------------------------------------
# Real repository acceptance & count reconciliation
# ---------------------------------------------------------------------------


def test_real_repo_passes_strict():
    proc = run_cli(REPO_ROOT, "--strict")
    assert proc.returncode == 0, f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"


def test_real_repo_strict_summary_and_sqr01_counts():
    """Exact integer pins live in the synthetic tests; on the real tree we pin the
    SQR-01 census (file/module/item/runtime-cfg gates, which do not change with new
    ungated files) and the arithmetic identities between targets, INDEX rows and the
    ledger. Newly added targets must be registered in Cargo.toml + INDEX.md + ledger
    together (Batch C regenerates the ledger with --write-ledger)."""
    proc = run_cli(REPO_ROOT, "--strict", "--summary")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert kv["status"] == "PASS"
    cargo_targets = checker.parse_cargo_test_targets((REPO_ROOT / "Cargo.toml").read_text())
    n_targets = len(cargo_targets)
    assert n_targets >= 45
    assert int(kv["cargo_test_targets"]) == n_targets
    assert int(kv["index_targets"]) == int(kv["ledger_target_rows"]) == n_targets
    assert int(kv["ledger_rows_total"]) == int(kv["ledger_target_rows"]) + int(kv["ledger_file_rows"])
    assert int(kv["ledger_file_rows"]) == int(kv["storage_sqlite_files_total"]) > 0
    # SQR-01 + Wave 1 reconciliation:
    # 19 file-level files + 4 module-level gates (in 2 files) + 76 additional
    # item-level files = 99 gated files in SQR-01 bookkeeping, plus >= 3 runtime-cfg files
    # (fixture_cache, init_test, sqr29_channel_truth_table_test, then later waves).
    assert int(kv["file_level_files"]) == 19
    assert int(kv["module_level_gates"]) == 4
    assert int(kv["module_level_files"]) == 2
    assert int(kv["sqr01_additional_item_files"]) == 76
    assert int(kv["item_level_files"]) == 78  # 76 additional + the 2 module-gate files
    assert int(kv["cfg_gated_files"]) == 97   # 19 file-level + 78 non-file-level files (disjoint)
    # 3 at SQR-01 closeout (fixture_cache, init_test, sqr29_channel_truth_table_test); later
    # wave files (e.g. sqr29_channel_test.rs) may add runtime-cfg-only files, never remove.
    assert int(kv["runtime_cfg_only_files"]) >= 3
    # Exact arithmetic identities:
    assert 19 + int(kv["sqr01_additional_item_files"]) + int(kv["module_level_files"]) == 97
    assert 19 + 4 + 76 == 99  # SQR-01's 19 / 4 / 76 census figures
    assert int(kv["cfg_gated_files"]) + int(kv["runtime_cfg_only_files"]) == int(kv["storage_sqlite_files_total"])
    assert int(kv["item_level_files"]) == int(kv["module_level_files"]) + int(kv["sqr01_additional_item_files"])
    # Both partition lanes are estimated; the crate-level Redb-only targets compile to
    # 0 tests under pure storage-sqlite but run in the storage-redb,storage-queue lane.
    assert int(kv["targets_compiling_to_zero_tests_sqlite_estimate"]) >= 2
    assert int(kv["targets_compiling_to_zero_tests_redb_estimate"]) == int(kv["targets_compiling_to_zero_tests_estimate"])


def test_real_repo_ledger_rows_well_formed_and_scopes_match_summary():
    rows = read_ledger_rows(REPO_ROOT / LEDGER_REL)
    assert rows, "ledger must not be empty"
    target_rows = [r for r in rows if r["gate_scope"] == "target"]
    file_rows = [r for r in rows if r["gate_scope"] != "target"]
    assert len(rows) == len(target_rows) + len(file_rows)
    # Deterministic sort order
    assert rows == sorted(rows, key=lambda r: (r["path"], r["gate_scope"], r["target"]))
    # Target rows cover every Cargo [[test]] target and every tests/INDEX.md entry
    cargo_targets = checker.parse_cargo_test_targets((REPO_ROOT / "Cargo.toml").read_text())
    index_targets = checker.parse_index_targets((REPO_ROOT / "tests" / "INDEX.md").read_text())
    assert {r["target"] for r in target_rows} == {t["name"] for t in cargo_targets}
    assert {r["target"] for r in target_rows} == set(index_targets)
    # Scope distribution must equal the strict --summary census (19 file-level + 2
    # module-gate rows (4 gates) + item-only rows + runtime cfg! files).
    kv = parse_summary_kv(run_cli(REPO_ROOT, "--summary").stdout)
    scope_counts = {}
    for r in file_rows:
        scope_counts[r["gate_scope"]] = scope_counts.get(r["gate_scope"], 0) + 1
    assert scope_counts == {
        "file": int(kv["file_level_files"]),
        "module": int(kv["module_level_files"]),
        "item": int(kv["sqr01_additional_item_files"]),
        "runtime-cfg": int(kv["runtime_cfg_only_files"]),
    }
    # Crate-level Redb-only targets are never labelled as covered by the SQLite lane.
    by_target = {r["target"]: r for r in target_rows}
    for name in ("sqr67_repo_v2_barrier_test", "sqr443_reflog_barrier_test"):
        row = by_target[name]
        assert (REPO_ROOT / row["path"]).read_text(encoding="utf-8").lstrip().startswith(
            '#![cfg(feature = "storage-redb")]'
        )
        assert row["category"] == "redb-only"
        assert row["redb_disposition"] == "runs-only-in-redb-partition"
        assert row["rationale"] == checker.REDB_ONLY_TARGET_RATIONALE
        assert row["gate_expr"] == '#![cfg(feature = "storage-redb")]'
    # Every gated file maps to at least one real Cargo target and carries [gates:N]
    valid_names = {t["name"] for t in cargo_targets}
    for r in file_rows:
        assert r["target"] != "-"
        assert set(r["target"].split(",")) <= valid_names
        assert r["rationale"].startswith("[gates:"), r
        assert (REPO_ROOT / r["path"]).is_file()


# ---------------------------------------------------------------------------
# Synthetic repo baseline and gate injection negative tests
# ---------------------------------------------------------------------------


def test_synthetic_repo_baseline_passes(tmp_path):
    root = make_synthetic_repo(tmp_path)
    proc = run_cli(root, "--strict", "--summary")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert int(kv["cargo_test_targets"]) == 3
    assert int(kv["file_level_files"]) == 1
    # beta_test has only 1 test and it is file-level gated -> 0 tests on Redb
    proc_json = run_cli(root, "--strict", "--json")
    assert proc_json.returncode == 0
    import json

    report = json.loads(proc_json.stdout)
    beta = next(
        t for t in report["summary"]["silent_skip_summary_redb"]["per_target"]
        if t["target"] == "beta_test"
    )
    assert beta["test_fns_estimated_skipped"] == beta["test_fns_estimated_total"] == 1


def test_inject_item_gate_into_ungated_file_fails(tmp_path):
    root = make_synthetic_repo(tmp_path)
    target_file = root / "tests" / "gated_net.rs"
    with target_file.open("a", encoding="utf-8") as f:
        f.write('\n#[cfg(feature = "storage-sqlite")]\n#[test]\nfn smuggled_sqlite_gate() {}\n')
    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "undocumented storage-sqlite gate" in proc.stderr
    assert "tests/gated_net.rs" in proc.stderr


def test_inject_file_level_gate_in_new_test_file_fails(tmp_path):
    root = make_synthetic_repo(tmp_path)
    new_file = root / "tests" / "command" / "sneaky_new_test.rs"
    new_file.write_text(
        '#![cfg(feature = "storage-sqlite")]\n#[test]\nfn sneaky() {}\n',
        encoding="utf-8",
    )
    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "undocumented storage-sqlite gate" in proc.stderr
    assert "tests/command/sneaky_new_test.rs" in proc.stderr


def test_inject_gate_into_mirrored_real_repo_fails(tmp_path):
    mirror = copy_real_tree(tmp_path)
    # Sanity: mirror of real repo passes strict before mutation (the mirror regenerates
    # its own ledger so the test is independent of Batch C's --write-ledger timing).
    pre = run_cli(mirror, "--write-ledger", "--strict")
    assert pre.returncode == 0, pre.stderr

    # Inject an item-level gate into an ungated command test file
    ungated = mirror / "tests" / "command" / "add_test.rs"
    orig_text = ungated.read_text(encoding="utf-8")
    assert 'feature = "storage-sqlite"' not in orig_text
    ungated.write_text(
        orig_text + '\n#[cfg(feature = "storage-sqlite")]\n#[test]\nfn injected_gate() {}\n',
        encoding="utf-8",
    )
    proc = run_cli(mirror, "--strict")
    assert proc.returncode != 0
    assert "tests/command/add_test.rs" in proc.stderr
    assert "undocumented storage-sqlite gate" in proc.stderr


def test_inject_second_same_predicate_gate_changes_gate_count(tmp_path):
    root = make_synthetic_repo(tmp_path)
    # alpha_test.rs already has a #[cfg(feature = "storage-sqlite")] gate; add another
    # with the exact same predicate so only the gate count changes.
    fpath = root / "tests" / "alpha_test.rs"
    with fpath.open("a", encoding="utf-8") as f:
        f.write('\n#[cfg(feature = "storage-sqlite")]\nfn another_helper() {}\n')
    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "gate count mismatch" in proc.stderr


# ---------------------------------------------------------------------------
# Dangling / stale ledger entry tests
# ---------------------------------------------------------------------------


def test_dangling_ledger_row_missing_file_fails(tmp_path):
    root = make_synthetic_repo(tmp_path)
    ledger_path = root / LEDGER_REL
    rows = read_ledger_rows(ledger_path)
    fake = dict(rows[0])
    fake.update({
        "path": "tests/removed_long_ago_test.rs",
        "target": "alpha_test",
        "gate_scope": "item",
        "gate_expr": 'feature = "storage-sqlite"',
        "category": "needs-redb-port",
        "rationale": "[gates:1] phantom entry",
    })
    rows.append(fake)
    write_ledger_rows(ledger_path, rows)

    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "dangling ledger entry" in proc.stderr
    assert "tests/removed_long_ago_test.rs" in proc.stderr


def test_dangling_ledger_row_after_gate_removed_fails(tmp_path):
    root = make_synthetic_repo(tmp_path)
    # Remove the only gate from beta_test.rs (replace file-level cfg with plain #[allow]).
    beta = root / "tests" / "beta_test.rs"
    beta.write_text('#[allow(dead_code)]\n#[test]\nfn beta_sqlite_file() {}\n', encoding="utf-8")
    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "dangling ledger entry" in proc.stderr
    assert "tests/beta_test.rs" in proc.stderr


def test_dangling_row_pointing_to_ungated_existing_file_fails(tmp_path):
    root = make_synthetic_repo(tmp_path)
    ledger_path = root / LEDGER_REL
    rows = read_ledger_rows(ledger_path)
    for r in rows:
        if r["gate_scope"] == "item" and r["path"] == "tests/alpha_test.rs":
            r["path"] = "tests/gated_net.rs"  # existing file, but has no gate initially
    write_ledger_rows(ledger_path, rows)
    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "dangling ledger entry" in proc.stderr


def test_missing_target_row_and_stale_target_path_fail(tmp_path):
    root = make_synthetic_repo(tmp_path)
    ledger_path = root / LEDGER_REL
    rows = read_ledger_rows(ledger_path)
    rows = [r for r in rows if not (r["gate_scope"] == "target" and r["target"] == "alpha_test")]
    write_ledger_rows(ledger_path, rows)
    proc = run_cli(root, "--strict")
    assert proc.returncode != 0
    assert "unaccounted Cargo [[test]] target 'alpha_test'" in proc.stderr


def test_custom_ledger_flag_is_respected(tmp_path):
    root = make_synthetic_repo(tmp_path)
    custom_ledger = tmp_path / "custom" / "ledger.tsv"
    custom_ledger.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(root / LEDGER_REL, custom_ledger)
    proc = run_cli(root, "--strict", "--ledger", str(custom_ledger))
    assert proc.returncode == 0, proc.stderr

    # Corrupt custom ledger (drop an item gate row) while default ledger stays valid
    custom_rows = [r for r in read_ledger_rows(custom_ledger) if r["gate_scope"] != "item"]
    write_ledger_rows(custom_ledger, custom_rows)
    proc2 = run_cli(root, "--strict", "--ledger", str(custom_ledger))
    assert proc2.returncode != 0
    proc3 = run_cli(root, "--strict")
    assert proc3.returncode == 0


# ---------------------------------------------------------------------------
# Crate-level Redb-only target classification (codex-3 P1-15)
# ---------------------------------------------------------------------------


def _target_rows_by_name(root: Path) -> dict:
    rows, _stats, _infos = checker.build_expected_ledger_rows(root)
    return {r["target"]: r for r in rows if r["gate_scope"] == "target"}


def test_crate_level_redb_root_target_is_never_labelled_sqlite_covered(tmp_path):
    root = make_rich_synthetic_repo(tmp_path)
    rows = _target_rows_by_name(root)
    gamma = rows["gamma_test"]
    assert gamma["category"] == "redb-only"
    assert gamma["redb_disposition"] == "runs-only-in-redb-partition"
    assert gamma["gate_expr"] == '#![cfg(feature = "storage-redb")]'
    assert gamma["rationale"] == checker.REDB_ONLY_TARGET_RATIONALE
    assert "compiles 0 tests under pure storage-sqlite" in gamma["rationale"]
    # Plain / crate-level SQLite roots keep their previous classifications.
    assert rows["alpha_test"]["category"] == "redb-covered"
    # Crate-level SQLite root: runs 0 tests under pure storage-redb, never "both lanes".
    assert rows["beta_test"]["category"] == "needs-redb-port"
    assert rows["beta_test"]["redb_disposition"] == "sqlite-only-no-redb-tests"
    assert rows["gated_net"]["category"] == "feature-gated-ci"
    assert "redb-only" in checker.VALID_CATEGORIES
    assert "runs-only-in-redb-partition" in checker.VALID_DISPOSITIONS

    # The written ledger round-trips through a strict audit and the summary records
    # the target in the SQLite-lane zero-test estimate only.
    proc = run_cli(root, "--strict", "--summary")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert int(kv["cargo_test_targets"]) == 5
    assert int(kv["file_level_files"]) == 1
    assert int(kv["module_level_files"]) == 0  # the Redb `mod gated_redb {` gate is not a storage-sqlite gate
    assert int(kv["module_level_gates"]) == 0
    assert int(kv["item_level_files"]) == 2  # alpha_sqlite_only + inline_mod_sqlite
    assert int(kv["runtime_cfg_only_files"]) == 0
    assert int(kv["targets_compiling_to_zero_tests_sqlite_estimate"]) == 1  # gamma (crate-level storage-redb root)
    assert int(kv["targets_compiling_to_zero_tests_redb_estimate"]) == 1  # beta (crate-level storage-sqlite root)
    assert int(kv["targets_compiling_to_zero_tests_estimate"]) == 1  # legacy key (Redb lane) == the redb estimate
    report = json.loads(run_cli(root, "--json").stdout)
    per_target = {t["target"]: t for t in report["summary"]["silent_skip_summary_redb"]["per_target"]}
    assert per_target["gamma_test"]["test_fns_estimated_total"] == 2
    assert per_target["gamma_test"]["test_fns_estimated_runnable_sqlite"] == 0
    assert per_target["gamma_test"]["test_fns_estimated_runnable_redb"] == 2
    # Compiled (ignore-agnostic) estimates: delta = sqlite{inline_mod_sqlite, inline_mod_plain,
    # delta_ignored, delta_cfg_attr_test, delta_tokio}, redb adds inline_mod_redb + helper.
    assert per_target["delta_test"]["test_fns_estimated_total"] == 7
    assert per_target["delta_test"]["test_fns_estimated_runnable_sqlite"] == 5
    assert per_target["delta_test"]["test_fns_estimated_runnable_redb"] == 6
    assert per_target["beta_test"]["test_fns_estimated_runnable_sqlite"] == 1
    assert per_target["beta_test"]["test_fns_estimated_runnable_redb"] == 0
    sqlite_zero = set(report["summary"]["silent_skip_summary_redb"]["targets_compiling_to_zero_tests_sqlite_estimate"])
    redb_zero = set(report["summary"]["silent_skip_summary_redb"]["targets_compiling_to_zero_tests_redb_estimate"])
    assert sqlite_zero == {"gamma_test"}
    assert redb_zero == {"beta_test"}


# ---------------------------------------------------------------------------
# tests/check_storage_coverage.py -- frozen per-test baseline (SQR-02, P1-15)
# ---------------------------------------------------------------------------


def _write_synthetic_baseline(root: Path, tmp_path: Path) -> Path:
    baseline = tmp_path / "baseline.json"
    proc = run_coverage(root, "--baseline", str(baseline), "--write-baseline")
    assert proc.returncode == 0, proc.stderr
    return baseline


def _read_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def test_storage_coverage_synthetic_baseline_exact_counts_and_strict_roundtrip(tmp_path):
    root = make_rich_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    doc = _read_json(baseline)
    assert doc["schema"] == coverage.SCHEMA
    assert doc["lanes"] == {"sqlite": ["storage-sqlite"], "redb": ["storage-redb", "storage-queue"],
                            "dual": ["storage-sqlite", "storage-redb", "storage-queue"]}
    assert doc["waivers"] == []
    assert doc["counts"]["targets"] == 5
    assert doc["counts"]["tests"] == 13
    assert doc["counts"]["ignored"] == 2
    assert doc["counts"]["gating"] == {"ungated": 6, "sqlite-only": 3, "redb-only": 4, "dual-only": 0, "unreachable": 0}
    assert doc["counts"]["runnable"] == {"sqlite": 8, "redb": 8, "dual": 11}
    # Sorted, stable key order, trailing newline (deterministic rewrite is byte-identical).
    keys = [(t["target"], t["file"], t["name"]) for t in doc["tests"]]
    assert keys == sorted(keys)
    assert list(doc["tests"][0]) == list(coverage.TEST_KEY_ORDER)
    assert list(next(iter(doc["targets"].values()))) == list(coverage.TARGET_KEY_ORDER)
    assert baseline.read_text(encoding="utf-8").endswith("]\n}\n")
    by_name = {(t["target"], t["name"]): t for t in doc["tests"]}
    assert by_name[("alpha_test", "alpha_one")]["gating"] == "ungated"
    assert by_name[("alpha_test", "alpha_sqlite_only")]["gating"] == "sqlite-only"
    assert by_name[("beta_test", "beta_sqlite_file")]["gating"] == "sqlite-only"
    assert by_name[("gated_net", "net_smoke")]["gating"] == "ungated"
    assert by_name[("gamma_test", "gamma_redb_only")]["gating"] == "redb-only"
    assert by_name[("gamma_test", "gamma_ignored_redb")]["ignored"] is True
    assert by_name[("gamma_test", "gamma_ignored_redb")]["gating"] == "redb-only"
    assert by_name[("delta_test", "inline_mod_sqlite")]["gating"] == "sqlite-only"
    assert by_name[("delta_test", "inline_mod_plain")]["gating"] == "ungated"
    assert by_name[("delta_test", "inline_mod_redb")]["gating"] == "redb-only"
    assert by_name[("delta_test", "delta_ignored")]["ignored"] is True
    assert by_name[("delta_test", "delta_cfg_attr_test")]["gating"] == "ungated"
    assert by_name[("delta_test", "delta_tokio")]["gating"] == "ungated"
    assert by_name[("delta_test", "helper_inherited_redb")]["gating"] == "redb-only"
    gamma = doc["targets"]["gamma_test"]
    assert gamma["crate_level_backend_gate"] == 'feature = "storage-redb"'
    assert (gamma["tests_total"], gamma["runnable_sqlite"], gamma["runnable_redb"], gamma["runnable_any"]) == (2, 0, 1, 1)
    assert doc["targets"]["beta_test"]["runnable_any"] == 1
    # Strict verify of the freshly written baseline passes (no waivers, nothing unbaselined).
    proc = run_coverage(root, "--baseline", str(baseline), "--strict", "--summary")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert kv["status"] == "PASS"
    assert kv["tests_baseline"] == "13" and kv["tests_missing"] == "0" and kv["unbaselined_new_tests"] == "0"
    # Rewriting is byte-identical (deterministic, sorted JSON).
    second = tmp_path / "baseline2.json"
    assert run_coverage(root, "--baseline", str(second), "--write-baseline").returncode == 0
    assert second.read_bytes() == baseline.read_bytes()


def test_storage_coverage_default_baseline_path_is_under_tests(tmp_path):
    root = make_synthetic_repo(tmp_path)
    assert run_coverage(root, "--write-baseline").returncode == 0
    assert (root / BASELINE_REL).is_file()
    assert run_coverage(root, "--strict").returncode == 0
    # Missing baseline fails closed.
    (root / BASELINE_REL).unlink()
    proc = run_coverage(root)
    assert proc.returncode != 0
    assert "baseline missing" in proc.stderr


@pytest.mark.parametrize("target_file", ["alpha_test.rs", "gated_net.rs"])
def test_storage_coverage_deleting_ordinary_ungated_test_fails(tmp_path, target_file):
    root = make_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    path = root / "tests" / target_file
    text = path.read_text(encoding="utf-8")
    fn = "alpha_one" if target_file == "alpha_test.rs" else "net_smoke"
    assert f"fn {fn}() {{}}" in text
    # Rename the function: the frozen baseline identity disappears from live discovery
    # even though target rows and gate counts are unchanged.
    path.write_text(text.replace(f"fn {fn}()", "fn renamed_away()"), encoding="utf-8")
    acct_proc = run_cli(root, "--strict")
    assert acct_proc.returncode == 0, "accountability ledger alone must NOT notice a deleted ungated test"
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0
    assert f"deleted/missing baseline test" in proc.stderr and f"::{fn}" in proc.stderr
    assert run_coverage(root, "--baseline", str(baseline), "--strict").returncode != 0


def test_storage_coverage_target_compiling_to_zero_tests_fails(tmp_path):
    root = make_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    # gated_net compiles to 0 tests: its only test is removed entirely.
    (root / "tests" / "gated_net.rs").write_text("fn helper() {}\n", encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0
    assert "gated_net: baseline-active target" in proc.stderr
    assert "0 runnable tests" in proc.stderr
    # The same collapse via a crate-level gate on an ordinary target (root compiles to
    # nothing under the default lane) is reported as scope drift, never as coverage.
    root2 = make_synthetic_repo(tmp_path / "second")
    baseline2 = _write_synthetic_baseline(root2, tmp_path / "second")
    (root2 / "tests" / "gated_net.rs").write_text(
        '#![cfg(feature = "storage-redb")]\n#[test]\nfn net_smoke() {}\n', encoding="utf-8"
    )
    proc2 = run_coverage(root2, "--baseline", str(baseline2))
    assert proc2.returncode != 0
    assert "scope drift: gated_net/tests/gated_net.rs::net_smoke" in proc2.stderr
    assert "gating=redb-only" in proc2.stderr


def test_storage_coverage_file_level_redb_root_is_not_mislabelled_as_sqlite(tmp_path):
    root = make_rich_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    doc = _read_json(baseline)
    gamma = doc["targets"]["gamma_test"]
    # Zero runnable (and zero compiled) tests under storage-sqlite; covered on Redb only.
    assert gamma["runnable_sqlite"] == 0
    assert gamma["runnable_any"] == 1
    assert {t["gating"] for t in doc["tests"] if t["target"] == "gamma_test"} == {"redb-only"}
    # The accountability ledger agrees (contract self-consistency) and so does the adapter check.
    assert _target_rows_by_name(root)["gamma_test"]["category"] == "redb-only"
    proc = run_coverage(root, "--adapter-baseline", "--summary")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert kv["adapter_errors"] == "0"
    report = json.loads(run_coverage(root, "--adapter-baseline", "--json").stdout)
    assert report["ok"] is True
    assert "gamma_test" in report["discovery"]["targets_zero_runnable_sqlite"]
    assert "gamma_test" not in report["discovery"]["targets_zero_runnable_redb"]
    # The same root under storage-sqlite must not be counted as Redb coverage either.
    (root / "tests" / "gamma_test.rs").write_text(
        '#![cfg(feature = "storage-sqlite")]\n#[test]\nfn gamma_sqlite_only() {}\n', encoding="utf-8"
    )
    proc2 = run_coverage(root, "--adapter-baseline")
    assert proc2.returncode == 0, proc2.stderr
    report2 = json.loads(run_coverage(root, "--adapter-baseline", "--json").stdout)
    assert "gamma_test" not in report2["discovery"]["targets_zero_runnable_sqlite"]
    assert "gamma_test" in report2["discovery"]["targets_zero_runnable_redb"]


def test_storage_coverage_adapter_check_detects_contract_break(tmp_path, monkeypatch):
    root = make_synthetic_repo(tmp_path)
    assert run_coverage(root, "--adapter-baseline").returncode == 0
    # A diverging lane definition on either side of the contract must be reported.
    live = coverage.Discovery(root).build()
    monkeypatch.setitem(coverage.LANES, "redb", ("storage-redb",))
    assert any("lane feature sets diverge" in e for e in coverage.adapter_check(live))
    monkeypatch.undo()
    monkeypatch.setattr(coverage.acct, "DEFAULT_REDB_FEATURES", ("storage-redb",))
    assert any("lane feature sets diverge" in e for e in coverage.adapter_check(live))
    monkeypatch.undo()
    # Missing vocabulary on the accountability side is a contract break too.
    monkeypatch.setattr(coverage.acct, "VALID_CATEGORIES", checker.VALID_CATEGORIES - {"redb-only"})
    assert any("lacks 'redb-only'" in e for e in coverage.adapter_check(live))


def test_storage_coverage_malformed_or_duplicate_baseline_fails_closed(tmp_path):
    root = make_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    good = baseline.read_text(encoding="utf-8")

    # Malformed JSON
    baseline.write_text(good[:-3], encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0 and "malformed JSON" in proc.stderr

    # Duplicate test row
    doc = json.loads(good)
    doc["tests"].append(dict(doc["tests"][0]))
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0 and "duplicate baseline test row" in proc.stderr

    # Duplicate JSON key
    baseline.write_text(good[:-2] + ',  "schema": "x"}', encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0 and "duplicate JSON key" in proc.stderr

    # Unknown gating value / wrong schema / unsorted rows
    doc = json.loads(good)
    doc["tests"][0]["gating"] = "both-lanes"
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0 and "unknown gating" in proc.stderr
    doc = json.loads(good)
    doc["schema"] = "other"
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    assert "schema mismatch" in run_coverage(root, "--baseline", str(baseline)).stderr
    doc = json.loads(good)
    doc["tests"].reverse()
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    assert "sort order" in run_coverage(root, "--baseline", str(baseline)).stderr


def test_storage_coverage_waivers_and_strict(tmp_path):
    root = make_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    alpha = root / "tests" / "alpha_test.rs"
    alpha.write_text(alpha.read_text(encoding="utf-8").replace("fn alpha_one()", "fn gone()"), encoding="utf-8")
    assert "deleted/missing baseline test alpha_test/tests/alpha_test.rs::alpha_one" in run_coverage(root, "--baseline", str(baseline)).stderr
    doc = json.loads(baseline.read_text(encoding="utf-8"))
    doc["waivers"] = [{"target": "alpha_test", "file": "tests/alpha_test.rs", "name": "alpha_one",
                       "reason": "temporarily moved while P1-xx lands"}]
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline), "--summary")
    assert proc.returncode == 0, proc.stderr
    assert parse_summary_kv(proc.stdout)["tests_waived"] == "1"
    strict = run_coverage(root, "--baseline", str(baseline), "--strict")
    assert strict.returncode != 0 and "1 waiver(s) present" in strict.stderr
    # A waiver without a reason is malformed.
    doc["waivers"][0].pop("reason")
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    assert "non-empty 'reason'" in run_coverage(root, "--baseline", str(baseline)).stderr


def test_storage_coverage_strict_rejects_stale_baseline_and_new_test(tmp_path):
    root = make_synthetic_repo(tmp_path)
    baseline = _write_synthetic_baseline(root, tmp_path)
    with (root / "tests" / "alpha_test.rs").open("a", encoding="utf-8") as f:
        f.write("\n#[test]\nfn alpha_new() {}\n")
    proc = run_coverage(root, "--baseline", str(baseline), "--summary")
    assert proc.returncode == 0, "new tests are reported, not rejected, outside --strict"
    assert parse_summary_kv(proc.stdout)["unbaselined_new_tests"] == "1"
    strict = run_coverage(root, "--baseline", str(baseline), "--strict")
    assert strict.returncode != 0 and "not in the frozen baseline" in strict.stderr
    assert run_coverage(root, "--baseline", str(baseline), "--write-baseline", "--strict").returncode == 0


def test_storage_coverage_real_mirror_write_strict_and_deletion(tmp_path):
    mirror = copy_real_tree(tmp_path)
    # The mirror regenerates its own ledger so the test does not depend on when the
    # coordinator last ran --write-ledger on the real tree (Batch C).
    assert run_cli(mirror, "--write-ledger", "--strict").returncode == 0, "mirror must pass the accountability audit before mutation"
    assert run_coverage(mirror, "--adapter-baseline").returncode == 0
    baseline = tmp_path / "mirror-baseline.json"
    assert run_coverage(mirror, "--baseline", str(baseline), "--write-baseline").returncode == 0
    doc = _read_json(baseline)
    assert doc["counts"]["targets"] >= 45
    assert doc["counts"]["tests"] > 10000
    assert doc["targets"]["sqr67_repo_v2_barrier_test"]["runnable_sqlite"] == 0
    assert doc["targets"]["sqr67_repo_v2_barrier_test"]["runnable_redb"] > 0
    assert run_coverage(mirror, "--baseline", str(baseline), "--strict").returncode == 0
    # Delete one ordinary test from the mirror: the frozen baseline must fail closed.
    victim = mirror / "tests" / "sqr67_repo_v2_barrier_test.rs"
    text = victim.read_text(encoding="utf-8")
    import re as _re
    m = _re.search(r"#\[test\]\s*\n\s*fn\s+([A-Za-z_][A-Za-z0-9_]*)", text)
    assert m, "mirror file must contain a #[test] fn"
    victim.write_text(text.replace(f"fn {m.group(1)}", "fn deleted_from_baseline", 1), encoding="utf-8")
    proc = run_coverage(mirror, "--baseline", str(baseline))
    assert proc.returncode != 0
    assert f"deleted/missing baseline test sqr67_repo_v2_barrier_test/tests/sqr67_repo_v2_barrier_test.rs::{m.group(1)}" in proc.stderr
    # The accountability ledger alone does not notice (unchanged target rows / gate counts).
    assert run_cli(mirror, "--strict").returncode == 0


def test_storage_coverage_real_repo_adapter_baseline():
    proc = run_coverage(REPO_ROOT, "--adapter-baseline")
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.startswith("status: PASS")


# ---------------------------------------------------------------------------
# Wave 1 ER-05 Round 2 -- P1-13 cfg_attr semantics / P1-12 macro names + manifests
# ---------------------------------------------------------------------------


def make_attr_repo(base: Path, body: str, extra_target: str = "") -> Path:
    """Minimal one-target repo whose test file is `body` (+ optional extra target)."""
    root = base / "attrs"
    (root / "tests").mkdir(parents=True)
    cargo = '[package]\nname = "attrs"\nversion = "0.1.0"\n\n[[test]]\nname = "alpha_test"\npath = "tests/alpha_test.rs"\n'
    if extra_target:
        cargo += extra_target
    (root / "Cargo.toml").write_text(cargo, encoding="utf-8")
    (root / "tests" / "alpha_test.rs").write_text(body, encoding="utf-8")
    return root


def _discover(root: Path) -> dict:
    live = coverage.Discovery(root).build()
    assert live.macro_errors == [], live.macro_errors
    return {lt.name: lt for lt in live.tests}


def _write_manifest(root: Path, tmp_path: Path, name: str = "baseline.json") -> Path:
    baseline = tmp_path / name
    proc = run_coverage(root, "--baseline", str(baseline), "--write-baseline")
    assert proc.returncode == 0, proc.stderr
    return baseline


def test_storage_coverage_cfg_attr_non_gating_attributes_never_gate_existence(tmp_path):
    # allow / expect / doc / serial / should_panic applied under a storage condition must
    # not turn the test into a storage-gated one.
    body = (
        '#[cfg_attr(feature = "storage-sqlite", allow(dead_code))]\n#[test]\nfn foo_allow() {}\n'
        '#[cfg_attr(feature = "storage-redb", expect(dead_code))]\n#[tokio::test]\nasync fn foo_expect() {}\n'
        '#[cfg_attr(feature = "storage-sqlite", doc = "x", should_panic, allow(unused))]\n#[test]\nfn foo_multi() {}\n'
        '#[cfg_attr(all(unix, feature = "storage-queue"), serial)]\n'
        '#[cfg_attr(feature = "storage-sqlite", cfg(feature = "storage-sqlite"))]\n'
        '#[test]\nfn foo_tautology() {}\n'
    )
    root = make_attr_repo(tmp_path, body)
    tests = _discover(root)
    for name in ("foo_allow", "foo_expect", "foo_multi", "foo_tautology"):
        assert tests[name].gating == "ungated", (name, tests[name].preds)
        assert tests[name].runnable_in_lane("sqlite") and tests[name].runnable_in_lane("redb")
    assert tests["foo_multi"].preds == []
    # Direct helper-level contract.
    assert coverage.run_cfg_preds(['#[cfg_attr(feature = "storage-sqlite", allow(dead_code))]']) == []
    assert coverage.run_test_attr(['#[cfg_attr(feature = "storage-sqlite", allow(dead_code))]', '#[test]']) == ([], True)
    assert coverage.run_ignored(['#[cfg_attr(feature = "storage-sqlite", allow(dead_code))]', '#[ignore]'])[0] is True


def test_storage_coverage_cfg_attr_conditional_test_is_sqlite_only(tmp_path):
    root = make_attr_repo(
        tmp_path,
        '#[cfg_attr(feature = "storage-sqlite", test)]\nfn foo() {}\n\n'
        '#[cfg_attr(feature = "storage-sqlite", tokio::test)]\nasync fn foo_tokio() {}\n\n'
        '#[cfg_attr(feature = "storage-sqlite", test)]\n#[test]\nfn foo_both() {}\n',
    )
    tests = _discover(root)
    assert tests["foo"].gating == "sqlite-only"
    assert tests["foo"].lanes == (True, False, True)
    assert tests["foo"].runnable_in_lane("sqlite") and not tests["foo"].runnable_in_lane("redb")
    assert tests["foo_tokio"].gating == "sqlite-only"
    # an unconditional #[test] wins over the conditional one: the test is ungated
    assert tests["foo_both"].gating == "ungated"
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    by_name = {t["name"]: t for t in doc["tests"]}
    assert by_name["foo"]["gating"] == "sqlite-only"
    assert doc["counts"]["gating"]["sqlite-only"] == 2
    assert doc["counts"]["gating"]["ungated"] == 1


def test_storage_coverage_cfg_attr_conditional_ignore_is_per_lane(tmp_path):
    root = make_attr_repo(
        tmp_path,
        '#[cfg_attr(not(feature = "storage-redb"), ignore)]\n#[test]\nfn foo() {}\n\n'
        '#[cfg_attr(feature = "storage-sqlite", ignore = "flaky on sqlite")]\n#[test]\nfn bar() {}\n\n'
        '#[test]\n#[ignore]\nfn plain_ignored() {}\n',
    )
    tests = _discover(root)
    foo = tests["foo"]
    assert foo.gating == "ungated" and foo.preds == []
    assert foo.ignored_in_lane("sqlite") and not foo.ignored_in_lane("redb")
    assert not foo.runnable_in_lane("sqlite") and foo.runnable_in_lane("redb")
    assert foo.ignored is False  # baseline flag = widest lane (dual, which has Redb); per-lane view above
    bar = tests["bar"]
    assert bar.ignored_in_lane("sqlite") and bar.ignored_in_lane("dual") and not bar.ignored_in_lane("redb")
    assert tests["plain_ignored"].ignored_in_lane("redb")
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    alpha = doc["targets"]["alpha_test"]
    # sqlite: foo + bar + plain_ignored ignored; redb: plain_ignored ignored; dual: bar + plain_ignored ignored
    assert (alpha["runnable_sqlite"], alpha["runnable_redb"], alpha["runnable_dual"]) == (0, 2, 1)
    assert doc["counts"]["ignored"] == 2  # dual-lane view: bar + plain_ignored


def test_storage_coverage_cfg_attr_nested_cfg_predicate(tmp_path):
    root = make_attr_repo(
        tmp_path,
        '#[cfg_attr(feature = "storage-sqlite", cfg(feature = "storage-redb"))]\n#[test]\nfn foo() {}\n\n'
        '#[cfg_attr(unix, cfg_attr(feature = "storage-sqlite", ignore), test)]\nfn nested() {}\n\n'
        '#[cfg_attr(feature = "storage-sqlite", cfg(not(feature = "storage-redb")))]\n#[test]\nfn bar() {}\n',
    )
    tests = _discover(root)
    foo = tests["foo"]
    assert foo.preds == ['any(not(feature = "storage-sqlite"), feature = "storage-redb")']
    # absent in the pure SQLite lane, present with Redb (pure or dual)
    assert foo.lanes == (False, True, True) and foo.gating == "redb-only"
    nested = tests["nested"]
    assert nested.gating == "ungated"  # unix is pruned: the test exists in every lane
    assert nested.ignored_in_lane("sqlite") and nested.ignored_in_lane("dual") and not nested.ignored_in_lane("redb")
    # cfg_attr(sqlite, cfg(not(redb))): the cfg() only applies while sqlite is on, so the
    # test exists in both pure lanes and is compiled away only in the dual build.
    assert tests["bar"].lanes == (True, True, False) and tests["bar"].gating == "ungated"


def make_macro_repo(base: Path) -> Path:
    """Synthetic repo: a test-defining macro_rules! with two invocations plus a gated
    invocation site and a helper macro delegation chain."""
    root = base / "macros"
    (root / "tests").mkdir(parents=True)
    (root / "tests" / "command").mkdir()
    (root / "Cargo.toml").write_text(
        '[package]\nname = "macros"\nversion = "0.1.0"\n\n'
        '[[test]]\nname = "alpha_test"\npath = "tests/alpha_test.rs"\n', encoding="utf-8")
    (root / "tests" / "alpha_test.rs").write_text(
        "mod gates;\n\n"
        "#[test]\nfn plain_one() {}\n\n"
        "macro_rules! m {\n"
        "    ($name:ident, $arg:expr) => {\n"
        "        #[test]\n"
        "        fn $name() {\n"
        '            let _ = concat!($arg, "!");\n'
        "        }\n"
        "    };\n"
        "    ($name:ident; cases = [$($case:expr),*]) => {\n"
        '        #[cfg(feature = "storage-redb")]\n'
        "        #[test]\n"
        "        fn $name() {\n"
        "            let n = 0 $(+ $case)*;\n"
        "            assert!(n >= 0);\n"
        "        }\n"
        "    };\n"
        "}\n\n"
        "m!(case_one, 1);\n"
        'm!(case_two, "two");\n'
        "m!(case_rep; cases = [1, 2, 3]);\n\n"
        '#[cfg(feature = "storage-sqlite")]\n'
        "mod gated {\n"
        "    use super::m_inner;\n"
        "    #[test]\n"
        "    fn helper() {}\n"
        "}\n"
        '#[cfg(feature = "storage-sqlite")]\n'
        "mod out_of_line;\n",
        encoding="utf-8",
    )
    (root / "tests" / "gates.rs").write_text(
        "macro_rules! m_impl {\n"
        "    (@test $name:ident, $v:expr $(, $extra:expr)?) => {\n"
        '        #[cfg_attr(feature = "storage-sqlite", ignore)]\n'
        "        #[test]\n"
        "        fn $name() { let _ = $v; $(let _ = $extra;)? }\n"
        "    };\n"
        "}\n"
        "macro_rules! m_inner {\n"
        "    ($name:ident, $v:expr $(, $extra:expr)?) => {\n"
        "        m_impl!(@test $name, $v $(, $extra)?);\n"
        "    };\n"
        "}\n\n"
        '#[cfg(feature = "storage-redb")]\n'
        "m_inner!(inner_case, 7);\n\n"
        "m_inner!(inner_plain, 8, 9);\n",
        encoding="utf-8",
    )
    (root / "tests" / "out_of_line.rs").write_text(
        "#[test]\nfn inherited_sqlite() {}\n", encoding="utf-8")
    return root


def test_storage_coverage_macro_invocations_expand_to_concrete_names(tmp_path):
    root = make_macro_repo(tmp_path)
    live = coverage.Discovery(root).build()
    assert live.macro_errors == []
    names = {lt.name: lt for lt in live.tests}
    assert not any("$" in n for n in names), sorted(names)
    assert {"case_one", "case_two", "case_rep", "inner_case", "inner_plain", "plain_one", "helper", "inherited_sqlite"} == set(names)
    # macro-body cfg predicate preserved (template `#[cfg(feature = "storage-redb")]`)
    assert names["case_rep"].gating == "redb-only"
    assert names["case_one"].gating == "ungated"
    # cfg_attr(cond, ignore) inside the macro body + cfg'd invocation site (inherited gate)
    assert names["inner_case"].lanes == (False, True, True)
    assert names["inner_case"].ignore_conds == ['feature = "storage-sqlite"']
    assert names["inner_case"].ignored_in_lane("dual") and not names["inner_case"].ignored_in_lane("redb")
    assert names["inner_plain"].gating == "ungated" and names["inner_plain"].ignored is True
    assert live.expanded_by_target["alpha_test"] == 5 and live.templates_by_target["alpha_test"] == 3
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    rows = {(t["file"], t["name"]): t for t in doc["tests"]}
    assert ("tests/alpha_test.rs", "case_one") in rows and ("tests/alpha_test.rs", "case_two") in rows
    assert ("tests/gates.rs", "inner_plain") in rows
    assert "$" not in baseline.read_text(encoding="utf-8")
    assert doc["counts"]["tests"] == 8
    proc = run_coverage(root, "--baseline", str(baseline), "--strict", "--summary")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert kv["tests_from_macro_expansion"] == "5" and kv["macro_template_tests"] == "3"
    assert kv["unresolved_macro_names"] == "0" and kv["macro_errors"] == "0"
    # adapter contract: the accountability scanner counts the 3 templates, the coverage
    # scanner counts the 5 concrete expansions instead -- reconciled, both agree.
    proc = run_coverage(root, "--adapter-baseline", "--summary")
    assert proc.returncode == 0, proc.stderr
    assert parse_summary_kv(proc.stdout)["adapter_errors"] == "0"


def test_storage_coverage_deleting_one_macro_invocation_fails_strict_baseline(tmp_path):
    root = make_macro_repo(tmp_path)
    baseline = _write_manifest(root, tmp_path)
    # Delete `m!(case_one, 1);` while keeping the macro definition and every other
    # invocation: the template count is unchanged, the concrete name disappears.
    src = root / "tests" / "alpha_test.rs"
    text = src.read_text(encoding="utf-8")
    assert "m!(case_one, 1);" in text
    src.write_text(text.replace("m!(case_one, 1);", ""), encoding="utf-8")
    live = coverage.Discovery(root).build()
    assert live.templates_by_target["alpha_test"] == 3
    assert "case_one" not in {lt.name for lt in live.tests} and "case_two" in {lt.name for lt in live.tests}
    strict = run_coverage(root, "--baseline", str(baseline), "--strict")
    assert strict.returncode != 0
    assert "deleted/missing baseline test alpha_test/tests/alpha_test.rs::case_one" in strict.stderr
    assert run_coverage(root, "--baseline", str(baseline)).returncode != 0
    assert run_coverage(root, "--baseline", str(baseline), "--write-baseline", "--strict").returncode == 0


def test_storage_coverage_macro_expansion_failures_fail_closed(tmp_path):
    root = make_macro_repo(tmp_path)
    baseline = _write_manifest(root, tmp_path)
    src = root / "tests" / "alpha_test.rs"
    text = src.read_text(encoding="utf-8")

    # 1. unmatched invocation of a test-defining macro
    src.write_text(text + "\nm!(case_one; bogus = 1);\n", encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0 and "macro expansion failed" in proc.stderr and "no rule matches" in proc.stderr
    assert run_coverage(root, "--write-baseline", "--summary").returncode != 0
    assert not (root / BASELINE_REL).exists(), "--write-baseline must refuse while macro errors are unresolved"

    # 2. invocation of a test-defining macro in a file where it is not defined (scope error)
    src.write_text(text, encoding="utf-8")
    other = root / "tests" / "other.rs"
    other.write_text("m_inner!(orphan, 1);\n", encoding="utf-8")
    cargo = (root / "Cargo.toml").read_text(encoding="utf-8") + '\n[[test]]\nname = "other_test"\npath = "tests/other.rs"\n'
    (root / "Cargo.toml").write_text(cargo, encoding="utf-8")
    proc = run_coverage(root, "--adapter-baseline")
    assert proc.returncode != 0
    assert "macro_rules! m_inner (defines tests) invoked" in proc.stderr and "has no definition in this file" in proc.stderr
    (root / "Cargo.toml").write_text(cargo.replace('\n[[test]]\nname = "other_test"\npath = "tests/other.rs"\n', ""), encoding="utf-8")
    other.unlink()

    # 3. an unresolved `$` placeholder in an expansion (transcriber left un-substituted)
    # is reported by build() itself (the CLI surfaces live.macro_errors as ERROR lines).
    original = coverage.transcribe
    coverage.transcribe = lambda nodes, bindings: list(nodes)
    try:
        live = coverage.Discovery(root).build()
        assert any("unresolved metavariable" in e and "macro expansion failed" in e for e in live.macro_errors), live.macro_errors
    finally:
        coverage.transcribe = original
    assert coverage.Discovery(root).build().macro_errors == []


def test_storage_coverage_baseline_rejects_template_placeholders(tmp_path):
    root = make_macro_repo(tmp_path)
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    doc["tests"].append({"target": "alpha_test", "file": "tests/alpha_test.rs", "name": "$test@m#1",
                         "test_path": "$test@m#1", "compiled_lanes": {"sqlite": True, "redb": True, "dual": True},
                         "ignored_lanes": {"sqlite": False, "redb": False, "dual": False}, "ignored": False, "gating": "ungated"})
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline))
    assert proc.returncode != 0
    assert "unresolved macro template placeholder" in proc.stderr
    assert run_coverage(root, "--baseline", str(baseline), "--strict").returncode != 0


def _nextest_manifest(root: Path, lane: str, tmp_path: Path, drop=None, extra=None, fmt="nextest") -> Path:
    live = coverage.Discovery(root).build()
    idx = coverage.LANE_ORDER.index(lane)
    lines = []
    for t in live.targets:
        for lt in sorted(live.tests, key=lambda x: x.test_path):
            if lt.target == t["name"] and lt.lanes[idx] and lt.test_path != drop:
                if fmt == "nextest":
                    lines.append(f"{t['name']}: {lt.test_path}")
                else:
                    lines.append(f"{lt.test_path}: test")
    if extra:
        lines.extend(extra)
    if fmt == "nextest":
        lines.append("2 tests, 0 benchmarks")
    path = tmp_path / f"nextest-{lane}-{fmt}.txt"
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


@pytest.mark.parametrize("fmt", ["nextest", "libtest"])
def test_storage_coverage_nextest_manifest_reconciliation(tmp_path, fmt):
    root = make_macro_repo(tmp_path)
    sqlite = _nextest_manifest(root, "sqlite", tmp_path, fmt=fmt)
    redb = _nextest_manifest(root, "redb", tmp_path, fmt=fmt)
    dual = _nextest_manifest(root, "dual", tmp_path, fmt=fmt)
    baseline = _write_manifest(root, tmp_path)
    proc = run_coverage(root, "--baseline", str(baseline), "--strict", "--summary",
                        "--nextest-manifest", f"sqlite={sqlite}", "--nextest-manifest", f"redb={redb}",
                        "--nextest-manifest", f"dual={dual}")
    assert proc.returncode == 0, proc.stderr
    kv = parse_summary_kv(proc.stdout)
    assert kv["status"] == "PASS"
    # alpha_test compiles: sqlite{plain_one, case_one, case_two, helper, inherited_sqlite, inner_plain
    # (ignored there but still compiled)} = 6, redb{plain_one, case_one, case_two, case_rep, inner_case,
    # inner_plain} = 6, dual = 8. Ignored tests are listed by runners too: compiled, not runnable.
    assert json.loads(kv["nextest_manifest_entries"]) == {"dual": 8, "redb": 6, "sqlite": 6}
    # Negative: a compiled test missing from the lane manifest
    missing = _nextest_manifest(root, "sqlite", tmp_path, drop="case_two", fmt=fmt)
    proc = run_coverage(root, "--nextest-manifest", f"sqlite={missing}")
    assert proc.returncode != 0
    assert "is missing 1 compiled test(s) in the manifest" in proc.stderr and "case_two" in proc.stderr
    # Negative: an executable test unknown to static discovery
    extra_line = "alpha_test: tests::smuggled" if fmt == "nextest" else "tests::smuggled: test"
    smuggled = _nextest_manifest(root, "redb", tmp_path, extra=[extra_line], fmt=fmt)
    proc = run_coverage(root, "--nextest-manifest", f"redb={smuggled}")
    assert proc.returncode != 0
    assert "smuggled" in proc.stderr
    # Negative: unknown binary / lane mismatch (nextest format only)
    if fmt == "nextest":
        bogus = _nextest_manifest(root, "redb", tmp_path, extra=["not_a_target: tests::x"], fmt=fmt)
        assert "unknown test binary 'not_a_target'" in run_coverage(root, "--nextest-manifest", f"redb={bogus}").stderr
        empty = tmp_path / "empty.txt"
        empty.write_text("alpha_test: tests::plain_one\n", encoding="utf-8")
        out = run_coverage(root, "--nextest-manifest", f"redb={empty}").stderr
        assert "target alpha_test is missing" in out
    # A manifest with a `$` placeholder line and duplicate entries fail closed
    ph = tmp_path / "ph.txt"
    ph.write_text("alpha_test: tests::$test@m#1\nalpha_test: tests::plain_one\nalpha_test: tests::plain_one\n", encoding="utf-8")
    out = run_coverage(root, "--nextest-manifest", f"sqlite={ph}").stderr
    assert "macro template placeholder" in out and "duplicate manifest entry" in out
    # Bad lane / missing file / duplicate lane -> usage error (exit 2)
    assert run_coverage(root, "--nextest-manifest", f"nosuch={ph}").returncode == 2
    assert run_coverage(root, "--nextest-manifest", f"sqlite={ph}", "--nextest-manifest", f"sqlite={ph}").returncode == 2
    assert run_coverage(root, "--nextest-manifest", f"sqlite={tmp_path / 'nope.txt'}").returncode == 2
    # Unparseable line
    junk = tmp_path / "junk.txt"
    junk.write_text("hello world\n", encoding="utf-8")
    assert "neither nextest terse/oneline nor libtest" in run_coverage(root, "--nextest-manifest", f"sqlite={junk}").stderr


def test_storage_coverage_nextest_manifest_skips_feature_gated_targets(tmp_path):
    root = make_synthetic_repo(tmp_path)  # gated_net requires test-network: never built in a lane
    assert run_coverage(root, "--write-baseline").returncode == 0
    manifest = tmp_path / "m.txt"
    # root-level tests: the full test_path IS the leaf name (`tests::` prefixes are not module paths)
    manifest.write_text("alpha_test: alpha_one\nalpha_test: alpha_sqlite_only\nbeta_test: beta_sqlite_file\n", encoding="utf-8")
    assert run_coverage(root, "--nextest-manifest", f"sqlite={manifest}").returncode == 0
    gated = tmp_path / "gated.txt"
    gated.write_text("gated_net: net_smoke\n", encoding="utf-8")
    proc = run_coverage(root, "--nextest-manifest", f"sqlite={gated}")
    assert proc.returncode != 0 and "requires non-storage features the lane runner never enables" in proc.stderr
    redb_manifest = tmp_path / "redb.txt"
    redb_manifest.write_text("alpha_test: alpha_one\n", encoding="utf-8")  # beta_test compiles to 0 under Redb
    assert run_coverage(root, "--nextest-manifest", f"redb={redb_manifest}").returncode == 0


def test_leading_double_colon_and_parse_quote_exclusion_aligned(tmp_path):
    body = (
        '#[::std::prelude::rust_2024::test]\nfn leading_colon_plain() {}\n\n'
        '#[cfg_attr(feature = "storage-sqlite", ::tokio::test)]\n'
        'async fn leading_colon_gated() {}\n\n'
        '#[test]\nfn wrapper_test() {\n'
        '    let _good: syn::ItemFn = syn::parse_quote! {\n'
        '        #[cfg(target_os = "macos")]\n'
        '        #[tokio::test]\n'
        '        async fn phantom_quoted() {}\n'
        '    };\n'
        '    let _q = quote::quote! {\n'
        '        #[test]\n'
        '        fn phantom_quote_macro() {}\n'
        '    };\n'
        '}\n'
    )
    root = make_attr_repo(tmp_path, body)
    (root / "tests" / "INDEX.md").write_text(
        "# INDEX\n\n| target | wave | purpose | src |\n|---|---|---|---|\n"
        "| `alpha_test` | 1 | alpha | `src/` |\n",
        encoding="utf-8",
    )
    tests = _discover(root)
    assert set(tests) == {"leading_colon_plain", "leading_colon_gated", "wrapper_test"}
    assert tests["leading_colon_plain"].gating == "ungated"
    assert tests["leading_colon_gated"].gating == "sqlite-only"
    assert tests["wrapper_test"].gating == "ungated"
    proc = run_coverage(root, "--adapter-baseline")
    assert proc.returncode == 0, proc.stderr
    assert "tests_discovered: 3" in proc.stdout


def test_storage_coverage_nextest_oneline_and_pkg_prefix_reconciliation(tmp_path):
    root = make_macro_repo(tmp_path)
    baseline = _write_manifest(root, tmp_path)
    live = coverage.Discovery(root).build()
    idx = coverage.LANE_ORDER.index("sqlite")
    pkg = "macros"
    oneline_lines = [
        f"{pkg} lib_mod::unit_test",
        f"{pkg}::bin/helper tests::bin_unit_test",
    ]
    for lt in sorted(live.tests, key=lambda x: x.name):
        if lt.target == "alpha_test" and lt.lanes[idx]:
            oneline_lines.append(f"{pkg}::alpha_test {lt.test_path}")
    manifest = tmp_path / "oneline.txt"
    manifest.write_text("\n".join(oneline_lines) + "\n", encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline), "--strict", "--nextest-manifest", f"sqlite={manifest}")
    assert proc.returncode == 0, proc.stderr

    foreign = tmp_path / "foreign.txt"
    foreign.write_text("\n".join(oneline_lines + ["otherpkg::alpha_test tests::foreign_only"]) + "\n", encoding="utf-8")
    assert "unknown test binary 'otherpkg::alpha_test'" in run_coverage(root, "--nextest-manifest", f"sqlite={foreign}").stderr

    bogus = tmp_path / "bogus.txt"
    bogus.write_text("\n".join(oneline_lines + [f"{pkg}::bogus tests::x"]) + "\n", encoding="utf-8")
    assert "unknown test binary 'bogus'" in run_coverage(root, "--nextest-manifest", f"sqlite={bogus}").stderr

    lib_ph = tmp_path / "lib-ph.txt"
    lib_ph.write_text("\n".join(oneline_lines + [f"{pkg} lib_mod::$ph"]) + "\n", encoding="utf-8")
    assert "macro template placeholder" in run_coverage(root, "--nextest-manifest", f"sqlite={lib_ph}").stderr


def test_storage_coverage_manifest_os_and_extra_features_filtering(tmp_path):
    body = (
        '#[test]\nfn plain() {}\n\n'
        '#[cfg(unix)]\n#[test]\nfn unix_only() {}\n\n'
        '#[cfg(windows)]\n#[test]\nfn win_only() {}\n\n'
        '#[cfg(target_os = "macos")]\n#[test]\nfn macos_only() {}\n\n'
        '#[cfg(all(unix, feature = "worktree-fuse"))]\n#[test]\nfn fuse_only() {}\n'
    )
    root = make_attr_repo(tmp_path, body)
    assert run_coverage(root, "--write-baseline").returncode == 0
    pkg = "attrs"

    mac_manifest = tmp_path / "mac.txt"
    mac_manifest.write_text(f"{pkg}::alpha_test plain\n{pkg}::alpha_test unix_only\n{pkg}::alpha_test macos_only\n", encoding="utf-8")
    assert run_coverage(root, "--manifest-os", "macos", "--nextest-manifest", f"sqlite={mac_manifest}").returncode == 0
    bad_mac = tmp_path / "bad-mac.txt"
    bad_mac.write_text(mac_manifest.read_text(encoding="utf-8") + f"{pkg}::alpha_test win_only\n", encoding="utf-8")
    assert "does not expect" in run_coverage(root, "--manifest-os", "macos", "--nextest-manifest", f"sqlite={bad_mac}").stderr

    win_manifest = tmp_path / "win.txt"
    win_manifest.write_text(f"{pkg}::alpha_test plain\n{pkg}::alpha_test win_only\n", encoding="utf-8")
    assert run_coverage(root, "--manifest-os", "windows", "--nextest-manifest", f"sqlite={win_manifest}").returncode == 0

    linux_fuse = tmp_path / "linux-fuse.txt"
    linux_fuse.write_text(f"{pkg}::alpha_test plain\n{pkg}::alpha_test unix_only\n{pkg}::alpha_test fuse_only\n", encoding="utf-8")
    assert run_coverage(
        root, "--manifest-os", "linux", "--manifest-feature", "worktree-fuse", "--nextest-manifest", f"sqlite={linux_fuse}"
    ).returncode == 0
    assert "does not expect" in run_coverage(root, "--manifest-os", "linux", "--nextest-manifest", f"sqlite={linux_fuse}").stderr


# ---------------------------------------------------------------------------
# Wave 1 Round 3 -- P1-07 full test_path identity, P1-08 required-features closure,
# P1-09 schema v2 lane vectors, P1-10 atomic --write-baseline, P2-01 AST predicate check
# ---------------------------------------------------------------------------


def make_module_path_repo(base: Path) -> Path:
    """Root test + out-of-line `mod` (default path), `#[path]`-renamed `mod` with a
    different identifier, nested inline `mod` blocks with an out-of-line child, and a
    macro expansion that opens an inline `mod` -- every rustc module-path rule at once."""
    root = base / "modpaths"
    (root / "tests" / "sub").mkdir(parents=True)
    (root / "tests" / "outer").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "modpaths"\nversion = "0.1.0"\n\n[[test]]\nname = "alpha_test"\npath = "tests/alpha_test.rs"\n',
        encoding="utf-8",
    )
    (root / "tests" / "alpha_test.rs").write_text(
        "#[test]\nfn root_test() {}\n\n"
        "mod plain;\n\n"
        '#[path = "sub/renamed.rs"]\nmod ident;\n\n'
        "mod outer {\n"
        "    #[test]\n    fn inline_test() {}\n\n"
        "    mod inner {\n        #[test]\n        fn deep_test() {}\n    }\n\n"
        "    mod child;\n\n"
        "    macro_rules! mk {\n"
        "        () => {\n"
        "            mod via_macro {\n"
        "                #[test]\n"
        "                fn macro_mod_test() {}\n"
        "            }\n"
        "            #[test]\n"
        "            fn macro_plain() {}\n"
        "        };\n"
        "    }\n"
        "    mk!();\n"
        "}\n",
        encoding="utf-8",
    )
    (root / "tests" / "plain.rs").write_text("#[test]\nfn plain_test() {}\n", encoding="utf-8")
    (root / "tests" / "sub" / "renamed.rs").write_text("#[test]\nfn renamed_test() {}\n\nmod nested;\n", encoding="utf-8")
    # `mod nested;` inside the #[path]-loaded `sub/renamed.rs` resolves next to it (like mod.rs)
    (root / "tests" / "sub" / "nested.rs").write_text("#[test]\nfn nested_test() {}\n", encoding="utf-8")
    (root / "tests" / "outer" / "child.rs").write_text("#[test]\nfn child_test() {}\n", encoding="utf-8")
    return root


def test_storage_coverage_test_path_is_full_module_path(tmp_path):
    root = make_module_path_repo(tmp_path)
    live = coverage.Discovery(root).build()
    assert live.macro_errors == [] and live.unresolved == []
    paths = {lt.test_path: lt for lt in live.tests if lt.target == "alpha_test"}
    assert set(paths) == {
        "root_test", "plain::plain_test", "ident::renamed_test", "ident::nested::nested_test",
        "outer::inline_test", "outer::inner::deep_test", "outer::child::child_test",
        "outer::via_macro::macro_mod_test", "outer::macro_plain",
    }
    # `#[path = "sub/renamed.rs"] mod ident;`: the identifier (not the file name) names
    # the module; its own `mod nested;` child lives in `ident::nested`.
    assert paths["ident::renamed_test"].file == "tests/sub/renamed.rs"
    assert paths["ident::nested::nested_test"].file == "tests/sub/nested.rs"
    assert paths["outer::child::child_test"].file == "tests/outer/child.rs"
    assert all(lt.name == lt.test_path.rsplit("::", 1)[-1] for lt in live.tests)
    assert all(lt.key() == (lt.target, lt.file, lt.test_path) for lt in live.tests)
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    by_path = {t["test_path"]: t for t in doc["tests"]}
    assert by_path["outer::via_macro::macro_mod_test"]["file"] == "tests/alpha_test.rs"
    assert by_path["ident::nested::nested_test"]["file"] == "tests/sub/nested.rs"
    assert doc["tests"] == sorted(doc["tests"], key=lambda t: (t["target"], t["file"], t["name"], t["test_path"]))
    assert run_coverage(root, "--baseline", str(baseline), "--strict").returncode == 0
    # A nextest manifest built from the full module paths reconciles in every lane.
    for fmt in ("nextest", "libtest"):
        manifests = []
        for lane in coverage.LANE_ORDER:
            manifests.append(f"{lane}={_nextest_manifest(root, lane, tmp_path, fmt=fmt)}")
        proc = run_coverage(root, "--baseline", str(baseline), "--nextest-manifest", manifests[0], "--nextest-manifest", manifests[1],
                            "--nextest-manifest", manifests[2])
        assert proc.returncode == 0, proc.stderr


def make_leaf_collision_repo(base: Path, beta_enabled: bool = False) -> Path:
    """Two modules of one target (and a second target) all define `fn same_name()`.
    Unless `beta_enabled`, the second target requires the local `net` feature that no
    storage lane enables, so `a::same_name` has a single enabled owner per lane."""
    root = base / "collide"
    (root / "tests" / "beta").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "collide"\nversion = "0.1.0"\n\n[features]\nnet = []\n\n'
        '[[test]]\nname = "alpha_test"\npath = "tests/alpha.rs"\n\n'
        '[[test]]\nname = "beta_test"\npath = "tests/beta.rs"\n'
        + ("" if beta_enabled else 'required-features = ["net"]\n'),
        encoding="utf-8",
    )
    (root / "tests" / "alpha.rs").write_text("mod a;\nmod b;\n#[test]\nfn same_name() {}\n", encoding="utf-8")
    (root / "tests" / "a.rs").write_text("#[test]\nfn same_name() {}\n", encoding="utf-8")
    (root / "tests" / "b.rs").write_text("#[test]\nfn same_name() {}\n", encoding="utf-8")
    (root / "tests" / "beta.rs").write_text("mod a;\n", encoding="utf-8")
    (root / "tests" / "beta" / "a.rs").write_text("#[test]\nfn same_name() {}\n", encoding="utf-8")
    return root


@pytest.mark.parametrize("fmt", ["nextest", "libtest"])
def test_storage_coverage_reconcile_matches_full_test_path_not_leaf_name(tmp_path, fmt):
    root = make_leaf_collision_repo(tmp_path)
    assert run_coverage(root, "--write-baseline").returncode == 0  # default baseline under tests/
    live = coverage.Discovery(root).build()
    alpha_paths = sorted(lt.test_path for lt in live.tests if lt.target == "alpha_test")
    assert alpha_paths == ["a::same_name", "b::same_name", "same_name"]
    assert len({lt.name for lt in live.tests if lt.target == "alpha_test"}) == 1  # leaf names collide

    def manifest_text(paths):
        if fmt == "nextest":
            return "".join(f"alpha_test: {p}\n" for p in paths)
        return "".join(f"{p}: test\n" for p in paths)

    # Complete manifest passes; omitting EITHER colliding module path fails reconciliation
    # (the leaf name alone would have hidden the loss) -- qualified nextest and bare
    # libtest manifests alike.
    full = tmp_path / f"full-{fmt}.txt"
    full.write_text(manifest_text(alpha_paths), encoding="utf-8")
    assert run_coverage(root, "--nextest-manifest", f"sqlite={full}").returncode == 0
    for victim in ("a::same_name", "b::same_name"):
        dropped = tmp_path / f"dropped-{fmt}.txt"
        dropped.write_text(manifest_text([p for p in alpha_paths if p != victim]), encoding="utf-8")
        proc = run_coverage(root, "--nextest-manifest", f"sqlite={dropped}")
        assert proc.returncode != 0, victim
        assert f"is missing 1 compiled test(s) in the manifest: ['{victim}']" in proc.stderr
    # A manifest naming only the leaf functions never satisfies the module-qualified
    # paths (the root `same_name` alone leaves both module copies missing).
    leafy = tmp_path / f"leafy-{fmt}.txt"
    if fmt == "nextest":
        leafy.write_text("alpha_test: same_name\n", encoding="utf-8")
    else:
        leafy.write_text("same_name: test\n", encoding="utf-8")
    proc = run_coverage(root, "--nextest-manifest", f"sqlite={leafy}")
    assert proc.returncode != 0
    assert "is missing 2 compiled test(s) in the manifest: ['a::same_name', 'b::same_name']" in proc.stderr
    # A module-qualified path unknown to discovery is rejected by both formats.
    unknown = tmp_path / f"unknown-{fmt}.txt"
    unknown.write_text(manifest_text(alpha_paths) + ("alpha_test: c::same_name\n" if fmt == "nextest" else "c::same_name: test\n"),
                       encoding="utf-8")
    proc = run_coverage(root, "--nextest-manifest", f"sqlite={unknown}")
    assert proc.returncode != 0
    assert ("lists 1 compiled test(s) that static discovery does not expect: ['c::same_name']" if fmt == "nextest"
            else "compiled test c::same_name is not discovered or enabled in any target") in proc.stderr
    if fmt == "nextest":
        # nextest oneline format prints the identical module path for the same binary.
        oneline = tmp_path / "oneline.txt"
        oneline.write_text("".join(f"collide::alpha_test {p}\n" for p in alpha_paths), encoding="utf-8")
        assert run_coverage(root, "--nextest-manifest", f"dual={oneline}").returncode == 0
        # The disabled beta target must stay absent from a lane manifest.
        beta_listed = tmp_path / "beta.txt"
        beta_listed.write_text("collide::beta_test a::same_name\n", encoding="utf-8")
        assert "requires features missing from the lane ['net']" in run_coverage(root, "--nextest-manifest", f"sqlite={beta_listed}").stderr
        # A test path owned by several targets enabled in the lane is an ambiguous
        # cross-target collision for a bare manifest (fail closed); qualified manifests
        # disambiguate through the binary name.
        both = make_leaf_collision_repo(tmp_path / "both", beta_enabled=True)
        assert run_coverage(both, "--write-baseline").returncode == 0
        live_both = coverage.Discovery(both).build()
        assert sorted(lt.test_path for lt in live_both.tests if lt.target == "beta_test") == ["a::same_name"]
        bare = tmp_path / "both-bare.txt"
        bare.write_text("a::same_name: test\nsame_name: test\nb::same_name: test\n", encoding="utf-8")
        out = run_coverage(both, "--nextest-manifest", f"sqlite={bare}").stderr
        assert "ambiguous cross-target collision" in out and "(alpha_test, beta_test)" in out
        assert "is missing" not in out  # the ambiguity is the only defect: both owners are credited
        qualified = tmp_path / "both-qualified.txt"
        qualified.write_text("collide::alpha_test a::same_name\ncollide::alpha_test b::same_name\ncollide::alpha_test same_name\n"
                             "collide::beta_test a::same_name\n", encoding="utf-8")
        assert run_coverage(both, "--nextest-manifest", f"sqlite={qualified}").returncode == 0


def make_required_features_repo(base: Path) -> Path:
    root = base / "reqfeat"
    (root / "tests").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "reqfeat"\nversion = "0.1.0"\n\n'
        '[features]\nsecret-service = []\nkeyring-all = ["keyring", "secret-service"]  # implied closure\n'
        'keyring = ["dep:keyring-crate", "libra-core/keyring"]\n\n'
        '[[test]]\nname = "alpha_test"\npath = "tests/alpha.rs"\n\n'
        '[[test]]\nname = "keyring_test"\npath = "tests/keyring.rs"\nrequired-features = ["keyring"]\n',
        encoding="utf-8",
    )
    (root / "tests" / "alpha.rs").write_text("#[test]\nfn root_test() {}\n", encoding="utf-8")
    (root / "tests" / "keyring.rs").write_text("#[test]\nfn keyring_path() {}\n", encoding="utf-8")
    return root


@pytest.mark.parametrize("fmt", ["nextest", "libtest"])
def test_storage_coverage_required_features_use_manifest_feature_closure(tmp_path, fmt):
    root = make_required_features_repo(tmp_path)
    assert run_coverage(root, "--write-baseline").returncode == 0
    assert coverage._expand_cargo_features(root, {"keyring-all"}) == {"keyring-all", "keyring", "secret-service"}
    # `dep:` / `crate/feat` entries are ignored cleanly, local features expand.
    assert coverage._expand_cargo_features(root, {"storage-sqlite", "keyring"}) == {"storage-sqlite", "keyring"}
    target = {t["name"]: t for t in coverage.Discovery(root).build().targets}["keyring_test"]
    assert coverage._target_enabled_in_lane(target, "sqlite") is None  # legacy call: keyring is not a storage feature
    assert coverage._target_enabled_in_lane(target, "sqlite", {"storage-sqlite", "keyring"}, {"keyring"}) is True
    assert coverage._target_enabled_in_lane(target, "sqlite", {"storage-sqlite"}, {"keyring"}) is False
    assert coverage._target_enabled_in_lane(target, "sqlite", {"storage-sqlite"}, {"storage-sqlite"}) is None

    def lines(paths, binary=None):
        if fmt == "nextest":
            return "".join(f"{binary}: {p}\n" for p in paths)
        return "".join(f"{p}: test\n" for p in paths)

    alpha_only = tmp_path / "alpha-only.txt"
    alpha_only.write_text(lines(["root_test"], "alpha_test"), encoding="utf-8")
    with_keyring = tmp_path / "with-keyring.txt"
    with_keyring.write_text(lines(["root_test"], "alpha_test") + lines(["keyring_path"], "keyring_test"), encoding="utf-8")
    # Without the feature the target is never built: its tests must be absent.
    assert run_coverage(root, "--nextest-manifest", f"sqlite={alpha_only}").returncode == 0
    proc = run_coverage(root, "--nextest-manifest", f"sqlite={with_keyring}")
    assert proc.returncode != 0
    assert ("requires features missing from the lane ['keyring']" if fmt == "nextest"
            else "belongs only to target(s) disabled in this lane (keyring_test requires ['keyring'])") in proc.stderr
    # With --manifest-feature keyring its tests are required: omitting them fails,
    # including them passes -- for qualified nextest and bare libtest manifests alike.
    proc = run_coverage(root, "--manifest-feature", "keyring", "--nextest-manifest", f"sqlite={alpha_only}")
    assert proc.returncode != 0, proc.stdout
    assert ("target keyring_test compiles 1 test(s) but the manifest lists none" if fmt == "nextest"
            else "target keyring_test is missing 1 compiled test(s) in the manifest: ['keyring_path']") in proc.stderr
    assert run_coverage(root, "--manifest-feature", "keyring", "--nextest-manifest", f"sqlite={with_keyring}").returncode == 0
    # Cargo implied feature expansion: enabling `keyring-all` enables `keyring`.
    assert run_coverage(root, "--manifest-feature", "keyring-all", "--nextest-manifest", f"sqlite={with_keyring}").returncode == 0
    proc = run_coverage(root, "--manifest-feature", "keyring-all", "--nextest-manifest", f"sqlite={alpha_only}")
    assert proc.returncode != 0 and ("keyring_test compiles 1 test(s)" if fmt == "nextest" else "keyring_test is missing 1 compiled test(s)") in proc.stderr
    # An unrelated extra feature does not enable the target.
    proc = run_coverage(root, "--manifest-feature", "secret-service", "--nextest-manifest", f"sqlite={with_keyring}")
    assert proc.returncode != 0 and (
        "requires features missing from the lane ['keyring']"
        if fmt == "nextest"
        else "belongs only to target(s) disabled in this lane (keyring_test requires ['keyring'])"
    ) in proc.stderr


def _row(doc: dict, name: str) -> dict:
    return next(t for t in doc["tests"] if t["name"] == name)


def test_storage_coverage_baseline_v2_rows_are_consistent_and_validated(tmp_path):
    root = make_attr_repo(tmp_path, '#[test]\nfn plain() {}\n')
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    assert doc["schema"] == coverage.SCHEMA == "libra.storage-coverage-baseline.v2"
    assert list(doc["tests"][0]) == list(coverage.TEST_KEY_ORDER)
    row = doc["tests"][0]
    assert row["test_path"] == row["name"] == "plain"
    assert row["compiled_lanes"] == {"sqlite": True, "redb": True, "dual": True}
    assert row["ignored_lanes"] == {"sqlite": False, "redb": False, "dual": False}
    good = json.dumps(doc)

    def corrupt(mutate, message):
        d = json.loads(good)
        mutate(d)
        baseline.write_text(json.dumps(d), encoding="utf-8")
        proc = run_coverage(root, "--baseline", str(baseline))
        assert proc.returncode != 0
        assert message in proc.stderr, proc.stderr

    corrupt(lambda d: d["tests"][0].update(test_path="mod::other"), "'test_path' 'mod::other' does not end in its leaf 'name' 'plain'")
    corrupt(lambda d: d["tests"][0].update(name="other"), "does not end in its leaf 'name' 'other'")
    corrupt(lambda d: d["tests"][0].update(test_path="mod::plain"), "deleted/missing baseline test alpha_test/tests/alpha_test.rs::mod::plain")
    corrupt(lambda d: d["tests"][0].update(test_path="::plain"), "must be a non-empty `mod::fn` module path")
    corrupt(lambda d: d["tests"][0].update(compiled_lanes={"sqlite": True, "redb": False, "dual": True}),
            "gating 'ungated' is inconsistent with compiled_lanes")
    corrupt(lambda d: d["tests"][0].update(ignored_lanes={"sqlite": False, "redb": False, "dual": True}),
            "'ignored' False is inconsistent with ignored_lanes")
    corrupt(lambda d: d["tests"][0].update(compiled_lanes={"sqlite": True, "redb": True}), "must be an object mapping")
    corrupt(lambda d: d["tests"][0].pop("ignored_lanes"), "missing key(s)")
    baseline.write_text(good, encoding="utf-8")
    assert run_coverage(root, "--baseline", str(baseline), "--strict").returncode == 0
    # An inline module test is recorded with its module path and the leaf name.
    root2 = make_attr_repo(tmp_path / "mod", "mod m {\n    #[test]\n    fn nested() {}\n}\n")
    doc2 = _read_json(_write_manifest(root2, tmp_path / "mod"))
    assert (doc2["tests"][0]["test_path"], doc2["tests"][0]["name"]) == ("m::nested", "nested")


@pytest.mark.parametrize("strict", [False, True])
def test_storage_coverage_lane_specific_ignore_change_fails(tmp_path, strict):
    root = make_attr_repo(tmp_path, '#[test]\nfn foo() {}\n#[test]\n#[cfg_attr(feature = "storage-sqlite", ignore = "flaky")]\nfn bar() {}\n')
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    assert _row(doc, "foo")["ignored_lanes"] == {"sqlite": False, "redb": False, "dual": False}
    assert _row(doc, "bar")["ignored_lanes"] == {"sqlite": True, "redb": False, "dual": True}
    assert _row(doc, "bar")["ignored"] is True and _row(doc, "bar")["gating"] == "ungated"
    assert run_coverage(root, "--baseline", str(baseline), *(["--strict"] if strict else [])).returncode == 0
    src = root / "tests" / "alpha_test.rs"
    # `#[cfg_attr(not(feature = "storage-redb"), ignore)]`: compiled in every lane, so
    # `gating` is unchanged and the dual/widest-lane `ignored` flag stays False; only the
    # per-lane ignore vector moves (sqlite).
    src.write_text('#[cfg_attr(not(feature = "storage-redb"), ignore)]\n#[test]\nfn foo() {}\n'
                   '#[test]\n#[cfg_attr(feature = "storage-sqlite", ignore = "flaky")]\nfn bar() {}\n', encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline), *(["--strict"] if strict else []))
    assert proc.returncode != 0
    assert "scope drift: alpha_test/tests/alpha_test.rs::foo" in proc.stderr
    assert "live ignored=False gating=ungated compiled_lanes={'sqlite': True, 'redb': True, 'dual': True} ignored_lanes={'sqlite': True, 'redb': False, 'dual': False}" in proc.stderr
    assert "compiled_lanes={'sqlite': True, 'redb': True, 'dual': True} ignored_lanes={'sqlite': True" in proc.stderr  # compilation unchanged
    assert run_coverage(root, "--baseline", str(baseline), "--write-baseline").returncode == 0
    doc = _read_json(baseline)
    assert _row(doc, "foo")["ignored_lanes"] == {"sqlite": True, "redb": False, "dual": False}
    assert _row(doc, "foo")["ignored"] is False  # widest-lane (dual) view


@pytest.mark.parametrize("strict", [False, True])
def test_storage_coverage_dual_only_availability_drop_fails_while_target_stays_active(tmp_path, strict):
    root = make_attr_repo(
        tmp_path,
        '#[cfg(any(not(feature = "storage-sqlite"), not(feature = "storage-redb")))]\n#[test]\nfn not_dual() {}\n'
        '#[test]\nfn always() {}\n',
    )
    baseline = _write_manifest(root, tmp_path)
    doc = _read_json(baseline)
    assert _row(doc, "always")["compiled_lanes"] == {"sqlite": True, "redb": True, "dual": True}
    assert _row(doc, "not_dual")["compiled_lanes"] == {"sqlite": True, "redb": True, "dual": False}
    assert doc["targets"]["alpha_test"]["runnable_dual"] == 1
    assert run_coverage(root, "--baseline", str(baseline), *(["--strict"] if strict else [])).returncode == 0
    src = root / "tests" / "alpha_test.rs"
    # (True, True, True) -> (True, True, False): `gating` stays "ungated" and `ignored`
    # stays False; only compiled_lanes reveals the dual-build drop.
    src.write_text('#[test]\n#[cfg(any(not(feature = "storage-sqlite"), not(feature = "storage-redb")))]\nfn always() {}\n'
                   '#[cfg(any(not(feature = "storage-sqlite"), not(feature = "storage-redb")))]\n#[test]\nfn not_dual() {}\n',
                   encoding="utf-8")
    proc = run_coverage(root, "--baseline", str(baseline), *(["--strict"] if strict else []))
    assert proc.returncode != 0
    assert "scope drift: alpha_test/tests/alpha_test.rs::always" in proc.stderr
    assert "live ignored=False gating=ungated compiled_lanes={'sqlite': True, 'redb': True, 'dual': False}" in proc.stderr
    assert "targets_zero_runnable: []" in run_coverage(root, "--baseline", str(baseline), "--summary").stdout  # target stays active
    # Per-lane availability of a baseline-active target is enforced too: the dual build
    # drops from 1 runnable test (`always`) to 0 while sqlite / redb stay populated.
    assert "alpha_test: baseline lane 'dual' had 1 runnable test(s) but live discovery finds 0" in proc.stderr
    assert "baseline lane 'sqlite'" not in proc.stderr and "baseline lane 'redb'" not in proc.stderr
    assert "targets_zero_runnable: []" in run_coverage(root, "--baseline", str(baseline), "--summary").stdout
    # A target-wide waiver covers both the row drift and the lane drop (strict still rejects it).
    doc["waivers"] = [{"target": "alpha_test", "reason": "dual build temporarily unavailable"}]
    baseline.write_text(json.dumps(doc), encoding="utf-8")
    assert run_coverage(root, "--baseline", str(baseline)).returncode == 0
    assert run_coverage(root, "--baseline", str(baseline), "--strict").returncode != 0


def test_storage_coverage_write_baseline_is_atomic_and_verified_only(tmp_path):
    root = make_attr_repo(tmp_path, "#[test]\nfn plain() {}\nmod child;\n")
    (root / "tests" / "child.rs").write_text("#[test]\nfn child_test() {}\n", encoding="utf-8")
    baseline = tmp_path / "baseline.json"
    assert run_coverage(root, "--baseline", str(baseline), "--write-baseline").returncode == 0
    frozen = baseline.read_bytes()
    assert frozen.endswith(b"}\n") and run_coverage(root, "--baseline", str(baseline), "--strict").returncode == 0

    def unchanged_after(args, message):
        proc = run_coverage(root, "--baseline", str(baseline), *args)
        assert proc.returncode != 0, proc.stdout
        assert message in proc.stderr, proc.stderr
        assert baseline.read_bytes() == frozen
        assert sorted(p.name for p in tmp_path.iterdir() if p.name.startswith("baseline.json.")) == [], "no temp file may remain"

    # (a) a bad --nextest-manifest
    bad = tmp_path / "bad-manifest.txt"
    bad.write_text("attrs::alpha_test plain\nattrs::alpha_test not_a_test\n", encoding="utf-8")
    unchanged_after(["--write-baseline", "--nextest-manifest", f"sqlite={bad}"], "refusing to --write-baseline")
    # (b) a failing --adapter-baseline (in-process: the adapter contract is broken on purpose)
    original = coverage.adapter_check_detail
    coverage.adapter_check_detail = lambda live: (["adapter contract broken"], {"predicates_checked": 0})
    try:
        code = coverage.main(["--repo-root", str(root), "--baseline", str(baseline), "--write-baseline", "--adapter-baseline"])
    finally:
        coverage.adapter_check_detail = original
    assert code != 0 and baseline.read_bytes() == frozen
    # (c) an unresolved `mod missing;`
    src = root / "tests" / "alpha_test.rs"
    src.write_text("#[test]\nfn plain() {}\nmod child;\nmod missing;\n", encoding="utf-8")
    unchanged_after(["--write-baseline"], "refusing to --write-baseline")
    assert "unresolved module declaration: tests/alpha_test.rs: `mod missing;`" in run_coverage(root, "--baseline", str(baseline), "--write-baseline").stderr
    # Macro expansion errors are the fourth blocker.
    src.write_text("#[test]\nfn plain() {}\nmod child;\nmacro_rules! m { () => { #[test] fn ok() {} } }\nm!(bogus);\n", encoding="utf-8")
    unchanged_after(["--write-baseline"], "macro expansion failed")
    # Once the blocker is gone the write happens and is byte-identical to a fresh build.
    src.write_text("#[test]\nfn plain() {}\nmod child;\n", encoding="utf-8")
    assert run_coverage(root, "--baseline", str(baseline), "--write-baseline", "--strict", "--summary").returncode == 0
    assert baseline.read_bytes() == frozen
    # The atomic writer leaves no temporary file behind and the file mode is readable.
    assert [p.name for p in tmp_path.iterdir() if p.name.startswith("baseline.json.")] == []
    assert (baseline.stat().st_mode & 0o777) == 0o644


def test_storage_coverage_pure_storage_pred_uses_parsed_ast(tmp_path):
    assert coverage._pure_storage_pred('feature = "storage-sqlite"') is True
    assert coverage._pure_storage_pred('feature = "storage-queue"') is True
    assert coverage._pure_storage_pred('not(feature = "storage-sqlite")') is True
    assert coverage._pure_storage_pred('all(feature = "storage-redb", not(feature = "storage-sqlite"))') is True
    assert coverage._pure_storage_pred('any(all(feature = "storage-sqlite", not(feature = "storage-redb")), feature = "storage-queue")') is True
    assert coverage._pure_storage_pred('all(unix, feature = "storage-sqlite")') is False
    assert coverage._pure_storage_pred('any(unix, feature = "storage-sqlite")') is False
    assert coverage._pure_storage_pred('not(unix)') is False
    assert coverage._pure_storage_pred('feature = "keyring"') is False
    assert coverage._pure_storage_pred('target_os = "macos"') is False
    assert coverage._pure_storage_pred('test') is False
    assert coverage._pure_storage_pred('') is False
    assert coverage._pure_storage_pred('feature = "storage-sqlite" unix') is False  # trailing garbage
    assert coverage._pure_storage_pred('all(feature = "storage-sqlite",') is False  # unbalanced
    assert coverage._pure_storage_pred('not(feature = "storage-sqlite") extra') is False
    # The adapter check reports how many tests it actually compared.
    root = make_attr_repo(
        tmp_path,
        '#[cfg(feature = "storage-sqlite")\n#[test]\nfn sqlite_only() {}\n'
        '#[cfg(all(unix, feature = "storage-redb"))]\n#[test]\nfn mixed() {}\n'
        '#[test]\nfn plain() {}\n',
    )
    errors, stats = coverage.adapter_check_detail(coverage.Discovery(root).build())
    assert errors == []
    assert stats["tests_with_pure_storage_gates"] == 1  # mixed() has a platform leaf
    assert stats["predicates_checked"] == 1  # sqlite_only only: plain() has no gate predicate to compare


def test_out_of_line_module_inherits_file_cfg_gate_in_both_checkers(tmp_path):
    """Out-of-line `mod child;` inside a `#![cfg(feature = "storage-sqlite")]` root inherits
    `sqlite-only` in both coverage discovery and accountability (mirrors `db_migration_test`)."""
    root = tmp_path / "inherited"
    (root / "tests" / "sub").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "inherited"\nversion = "0.1.0"\n\n'
        '[[test]]\nname = "sqlite_suite"\npath = "tests/sqlite_suite.rs"\n',
        encoding="utf-8",
    )
    (root / "tests" / "INDEX.md").write_text(
        "# INDEX\n\n| target | wave | purpose | src |\n|---|---|---|---|\n"
        "| `sqlite_suite` | 1 | sqlite suite | `src/` |\n",
        encoding="utf-8",
    )
    (root / "tests" / "sqlite_suite.rs").write_text(
        '#![cfg(feature = "storage-sqlite")]\n'
        '#[path = "sub/nested.rs"]\nmod nested;\n',
        encoding="utf-8",
    )
    (root / "tests" / "sub" / "nested.rs").write_text(
        '#[test]\nfn child_case() {}\n',
        encoding="utf-8",
    )
    rows, _stats, _infos = checker.build_expected_ledger_rows(root)
    checker.write_ledger(rows, root / LEDGER_REL)
    assert run_coverage(root, "--write-baseline", "--adapter-baseline", "--strict").returncode == 0
    doc = _read_json(root / BASELINE_REL)
    assert doc["tests"][0]["test_path"] == "nested::child_case"
    assert doc["tests"][0]["gating"] == "sqlite-only"
    assert doc["tests"][0]["compiled_lanes"] == {"sqlite": True, "redb": False, "dual": True}
