#!/usr/bin/env python3
"""Pytest suite for synthetic legacy SQLite fixtures (``tests/generate_legacy_sqlite_fixtures.py``)
and the SQR-29 invalid-feature gate, plus the SQR-75 ownership-marker / safe ``--clean``
regressions (fail-closed on unowned databases and symlinked output paths)."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
from contextlib import closing

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
GENERATOR_SCRIPT = REPO_ROOT / "tests" / "generate_legacy_sqlite_fixtures.py"
SQR29_SCRIPT = REPO_ROOT / "tests" / "check_sqr29_invalid.py"
OWNERSHIP_MARKER_NAME = ".sqr75-synthetic-fixtures.json"

ALL_ROLES = ("R", "A", "G", "S", "W")
MCP_TABLES = [
    "agent_mcp_session",
    "agent_mcp_operation",
    "agent_mcp_checkpoint",
    "agent_mcp_link",
    "agent_mcp_intent",
    "agent_mcp_usage",
    "agent_mcp_lease",
]
PREVIOUSLY_OMITTED_11 = [
    "namespace_reference",
    "symbolic_reference",
    "pseudo_reference",
    "generic_reference",
    *MCP_TABLES,
]
EXPECTED_RELATIVE_PATHS = {
    "R": "repo/.libra/libra.db",
    "A": "repo/.libra/private/capture.db",
    "G": "global/config.db",
    "S": "system/config.db",
    "W": "repo/.libra/config-worktree/config.db",
}


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


@pytest.fixture(scope="module")
def gen_module():
    return _load_module("generate_legacy_sqlite_fixtures", GENERATOR_SCRIPT)


def _clean_env(home: Path | str = "/nonexistent") -> dict[str, str]:
    env = dict(os.environ)
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["XDG_CONFIG_HOME"] = str(Path(str(home)) / ".config")
    env["LIBRA_CONFIG_GLOBAL_DB"] = str(Path(str(home)) / "should-not-be-read.db")
    env["LIBRA_CONFIG_SYSTEM_DB"] = str(Path(str(home)) / "system-should-not-be-read.db")
    return env


def _sidecars_of(db_path: Path) -> list[Path]:
    return [Path(str(db_path) + suffix) for suffix in ("-wal", "-shm", "-journal")]


def _unchanged_except(before: dict, after: dict, changed_prefixes: set) -> None:
    """Assert every snapshot entry outside ``changed_prefixes`` (key, or key + '-wal' etc.) is identical."""
    def relevant(key: str) -> bool:
        return not any(key == p or key.startswith(p + "-") or key == p + " ->symlink" for p in changed_prefixes)
    assert {k: v for k, v in after.items() if relevant(k)} == {k: v for k, v in before.items() if relevant(k)}
    return True


def _sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _snapshot_files(root: Path) -> dict[str, tuple[str, int]]:
    """Map every regular file under root (posix relative path) to (sha256, size), following no symlinks."""
    snap: dict[str, tuple[str, int]] = {}
    for p in sorted(root.rglob("*")):
        if p.is_symlink():
            snap[p.relative_to(root).as_posix() + " ->symlink"] = (os.readlink(p), 0)
        elif p.is_file():
            snap[p.relative_to(root).as_posix()] = (_sha256(p), p.stat().st_size)
    return snap


def _run_generator(
    out_dir: Path,
    *extra: str,
    seed: int = 1234,
    home: Path | str = "/nonexistent",
    manifest: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run the CLI without asserting success (for fail-closed regressions); optional --json-manifest."""
    cmd = [
        sys.executable,
        str(GENERATOR_SCRIPT),
        "--output-dir", str(out_dir), "--seed", str(seed), *extra,
    ]
    if manifest is not None:
        cmd += ["--json-manifest", str(manifest)]
    return subprocess.run(
        cmd,
        cwd=str(REPO_ROOT),
        env=_clean_env(home),
        capture_output=True,
        text=True,
        timeout=180,
    )


def _assert_clean_refusal(proc: subprocess.CompletedProcess[str], *needles: str) -> None:
    """Exit code 1, single-line actionable stderr without a traceback, containing ``needles``."""
    assert proc.returncode == 1, f"expected exit 1, got {proc.returncode}\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
    assert proc.stdout == "", proc.stdout
    assert "Traceback" not in proc.stderr and proc.stderr.count("\n") == 1, proc.stderr
    assert proc.stderr.startswith("error: ") and proc.stderr.endswith("\n"), proc.stderr
    for needle in needles:
        assert needle in proc.stderr, f"missing {needle!r} in:\n{proc.stderr}"


def _run_cli(
    out_dir: Path,
    seed: int = 1234,
    home: Path | str = "/nonexistent",
    extra: list[str] | None = None,
) -> tuple[subprocess.CompletedProcess[str], dict]:
    manifest_path = out_dir.parent / f"{out_dir.name}-manifest.json"
    cmd = [
        sys.executable,
        str(GENERATOR_SCRIPT),
        "--output-dir",
        str(out_dir),
        "--seed",
        str(seed),
        "--json-manifest",
        str(manifest_path),
        * (extra or []),
    ]
    proc = subprocess.run(
        cmd,
        cwd=str(REPO_ROOT),
        env=_clean_env(home),
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, f"generator failed:\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    return proc, manifest


def test_generates_all_five_roles_integrity_fk_and_paths(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=777, home=tmp_path / "nonexistent-home")

    assert manifest["synthetic"] is True
    assert manifest["contains_real_user_data"] is False
    assert sorted(manifest["roles_generated"]) == sorted(ALL_ROLES)
    assert set(manifest["databases"].keys()) == set(ALL_ROLES)

    for role, rel in EXPECTED_RELATIVE_PATHS.items():
        db_file = out_dir / rel
        assert db_file.is_file(), f"missing {role} DB at {rel}"
        info = manifest["databases"][role]
        assert Path(info["path"]) == db_file
        assert info["relative_path"] == rel.replace("/", os.sep) or Path(info["relative_path"]).as_posix() == rel
        assert info["integrity_check"] == "ok"
        assert info["foreign_key_check_count"] == 0

        with closing(sqlite3.connect(db_file)) as conn:
            assert conn.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
            assert conn.execute("PRAGMA foreign_key_check").fetchall() == []

    # Manifest file itself is written and valid JSON; stdout also carries a summary.
    proc_out = out_dir / "stdout-check"
    proc = subprocess.run(
        [
            sys.executable, str(GENERATOR_SCRIPT),
            "--output-dir", str(proc_out),
            "--seed", "777",
        ],
        env=_clean_env(tmp_path / "no-home"),
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stderr
    summary = json.loads(proc.stdout)
    assert summary["combined_logical_sha256"] == manifest["combined_logical_sha256"]


def test_r_includes_11_omitted_tables_symbolic_mcp_fields_and_sequences(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=2026)
    r_info = manifest["databases"]["R"]
    db_file = out_dir / EXPECTED_RELATIVE_PATHS["R"]

    for table in PREVIOUSLY_OMITTED_11:
        assert table in r_info["tables"], f"previously omitted table {table} missing"
        assert r_info["row_counts"][table] > 0, f"expected non-empty {table}"

    assert len(r_info["mcp_store_tables_present"]) == 7
    assert "symbolic_ref" in r_info["tables"]  # table exists in R from migration 2026111702
    # Default keeps symbolic_ref empty (non-empty only via toggle).
    assert r_info["row_counts"]["symbolic_ref"] == 0

    with closing(sqlite3.connect(db_file)) as conn:
        # Verify exact MCP column contracts named in the brief:
        # schema_version, last_event_seq, last_acked_seq, link_id, created_at.
        sess_cols = {r[1] for r in conn.execute("PRAGMA table_info(agent_mcp_session)")}
        assert {"schema_version", "last_event_seq", "last_acked_seq", "created_at"} <= sess_cols
        link_cols = {r[1] for r in conn.execute("PRAGMA table_info(agent_mcp_link)")}
        assert {"link_id", "created_at"} <= link_cols
        sess_row = conn.execute(
            "SELECT schema_version, last_event_seq, last_acked_seq, created_at FROM agent_mcp_session LIMIT 1"
        ).fetchone()
        assert sess_row is not None and all(v is not None for v in sess_row)

        # symbolic_reference, namespace_reference, pseudo_reference, generic_reference rows valid.
        for t in ("symbolic_reference", "namespace_reference", "pseudo_reference", "generic_reference"):
            assert conn.execute(f"SELECT COUNT(*) FROM {t}").fetchone()[0] > 0

        # canonical_reference SQL view exists and resolves.
        assert "canonical_reference" in r_info["views"]
        assert conn.execute("SELECT COUNT(*) FROM canonical_reference").fetchone()[0] > 0

        # Non-empty sqlite_sequence with multiple AUTOINCREMENT tables and agent_mcp_link sequence.
        seq_rows = dict(conn.execute("SELECT name, seq FROM sqlite_sequence").fetchall())
        assert len(seq_rows) >= 10
        assert seq_rows["agent_mcp_link"] >= conn.execute("SELECT MAX(link_id) FROM agent_mcp_link").fetchone()[0]
        assert r_info["sqlite_sequence"]["agent_mcp_link"] == seq_rows["agent_mcp_link"]

        # schema_versions ledger: all 80 repository migrations applied and matching names.
        sv = dict(conn.execute("SELECT version, name FROM schema_versions").fetchall())
        assert len(sv) == 80
        assert max(sv) == 2026120601
        assert sv[2026120201] == "agent_mcp_store"
        assert sv[2026120101] == "symbolic_reference"
        assert sv[2026120102] == "namespace_reference"
        assert sv[2026120601] == "pseudo_reference"
        assert "configuration_schema_versions" not in r_info["tables"]


def test_legacy_symbolic_ref_toggle_populates_rows(tmp_path):
    out_default = tmp_path / "default"
    out_legacy = tmp_path / "legacy"
    _run_cli(out_default, seed=99)
    _, m_legacy = _run_cli(out_legacy, seed=99, extra=["--include-legacy-symbolic-ref"])

    with closing(sqlite3.connect(out_default / EXPECTED_RELATIVE_PATHS["R"])) as c1:
        default_count = c1.execute("SELECT COUNT(*) FROM symbolic_ref").fetchone()[0]
    with closing(sqlite3.connect(out_legacy / EXPECTED_RELATIVE_PATHS["R"])) as c2:
        legacy_rows = c2.execute("SELECT name, target FROM symbolic_ref ORDER BY name").fetchall()
    assert default_count == 0
    assert len(legacy_rows) >= 1
    assert m_legacy["include_legacy_symbolic_ref"] is True
    assert m_legacy["databases"]["R"]["row_counts"]["symbolic_ref"] == len(legacy_rows)
    assert all(r[0].startswith("refs/heads/") and r[1].startswith("refs/") for r in legacy_rows)


def test_memory_and_fts5_search_works(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=555)
    db_file = out_dir / EXPECTED_RELATIVE_PATHS["R"]
    r_tables = manifest["databases"]["R"]["tables"]
    for mem_table in (
        "memory_episode",
        "memory_episode_evidence",
        "memory_episode_path",
        "memory_episode_search_doc",
        "memory_projection_state",
    ):
        assert mem_table in r_tables

    with closing(sqlite3.connect(db_file)) as conn:
        conn.execute("PRAGMA foreign_keys=ON")
        fts_row = conn.execute(
            "SELECT name, sql FROM sqlite_master WHERE name='memory_episode_fts'"
        ).fetchone()
        assert fts_row is not None and "USING fts5" in fts_row[1]

        # FTS5 MATCH query joins external content doc table -> episode table.
        rows = conn.execute(
            "SELECT e.episode_id, bm25(memory_episode_fts, 8.0, 4.0, 2.0) AS score "
            "FROM memory_episode_fts "
            "JOIN memory_episode_search_doc d ON d.rowid = memory_episode_fts.rowid "
            "JOIN memory_episode e ON e.episode_id = d.episode_id "
            "WHERE memory_episode_fts MATCH ? "
            "ORDER BY score ASC, e.ended_at DESC, e.episode_id ASC",
            ("compass",),
        ).fetchall()
        assert len(rows) >= 1
        assert rows[0][0].startswith("ep-synth-")

        # Each of three episodes searchable by a distinctive term.
        for term in ("compass", "nebula", "aurora"):
            cnt = conn.execute(
                "SELECT COUNT(*) FROM memory_episode_fts WHERE memory_episode_fts MATCH ?",
                (term,),
            ).fetchone()[0]
            assert cnt == 1, f"expected 1 FTS5 hit for {term}, got {cnt}"

        # FTS5 internal integrity-check command must succeed on the generated index.
        conn.execute("INSERT INTO `memory_episode_fts`(`memory_episode_fts`) VALUES('integrity-check')")
        assert conn.execute("PRAGMA integrity_check").fetchone()[0] == "ok"


def test_capture_db_schema_and_rows(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=321)
    a_info = manifest["databases"]["A"]
    db_file = out_dir / EXPECTED_RELATIVE_PATHS["A"]
    assert a_info["table_count"] == 25
    assert a_info["max_schema_version"] == 2026111601
    assert a_info["schema_versions"] == [
        [2026111601, "capture_database", manifest["applied_at_fixed"]]
    ]
    for table in (
        "agent_session",
        "agent_session_commit",
        "agent_checkpoint",
        "agent_audit_log",
        "agent_bridge_session",
        "agent_bridge_event",
        "agent_bridge_operation",
        "agent_bridge_checkpoint",
        "agent_bridge_link",
    ):
        assert a_info["row_counts"][table] > 0

    with closing(sqlite3.connect(db_file)) as conn:
        seq = dict(conn.execute("SELECT name, seq FROM sqlite_sequence").fetchall())
        assert "agent_bridge_event" in seq and seq["agent_bridge_event"] >= 5
        assert "agent_bridge_link" in seq
        kinds = {r[0] for r in conn.execute("SELECT DISTINCT agent_kind FROM agent_session")}
        assert {"claude_code", "codex", "pi"} <= kinds


def test_config_dbs_ledgers_and_i64_max_barrier(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=888)
    i64_max = (1 << 63) - 1
    for role in ("G", "S", "W"):
        info = manifest["databases"][role]
        assert sorted(info["tables"].keys()) == sorted(
            ["config", "config_kv", "configuration_schema_versions", "schema_versions"]
        )
        assert info["row_counts"]["config"] >= 4
        assert info["row_counts"]["config_kv"] >= 2
        assert info["configuration_schema_versions"] == [
            [2026090601, "configuration_base", manifest["applied_at_fixed"]]
        ]
        assert info["schema_versions"] == [
            [i64_max, "configuration_legacy_reader_barrier", manifest["applied_at_fixed"]]
        ]
        assert info["configuration_barrier_version"] == i64_max

        db_file = out_dir / EXPECTED_RELATIVE_PATHS[role]
        with closing(sqlite3.connect(db_file)) as conn:
            assert conn.execute("SELECT MAX(version) FROM configuration_schema_versions").fetchone()[0] == 2026090601
            # SQLite stores i64::MAX exactly as signed INTEGER (9223372036854775807).
            raw = conn.execute("SELECT version FROM schema_versions").fetchone()[0]
            assert raw == 9223372036854775807
        # G/S/W paths are physically distinct and isolated.
    paths = {(out_dir / EXPECTED_RELATIVE_PATHS[r]).resolve() for r in ("G", "S", "W")}
    assert len(paths) == 3


def test_determinism_same_seed_and_different_seed(tmp_path):
    out_a = tmp_path / "run_a"
    out_b = tmp_path / "run_b" / "nested"
    out_c = tmp_path / "run_c"

    _, m_a = _run_cli(out_a, seed=424242, home=tmp_path / "home_a_missing")
    _, m_b = _run_cli(out_b, seed=424242, home=tmp_path / "home_b_missing")
    _, m_c = _run_cli(out_c, seed=424243, home=tmp_path / "home_c_missing")

    assert m_a["combined_logical_sha256"] == m_b["combined_logical_sha256"]
    assert m_a["combined_logical_sha256"] != m_c["combined_logical_sha256"]

    for role in ALL_ROLES:
        da = m_a["databases"][role]
        db = m_b["databases"][role]
        dc = m_c["databases"][role]
        # Logical manifests, row counts, sqlite_sequence, PRAGMAs, and schema receipts match 100%.
        assert da["row_counts"] == db["row_counts"]
        assert da["sqlite_sequence"] == db["sqlite_sequence"]
        assert da["user_version"] == db["user_version"]
        assert da["schema_version"] == db["schema_version"]
        assert da["schema_sha256"] == db["schema_sha256"]
        assert da["logical_sha256"] == db["logical_sha256"]
        assert da["file_sha256"] == db["file_sha256"]
        assert da["schema_versions"] == db["schema_versions"]
        assert da["configuration_schema_versions"] == db["configuration_schema_versions"]
        # Different seed changes at least one role's data digest (R contains seeded OIDs).
        if role == "R":
            assert da["logical_sha256"] != dc["logical_sha256"]


def test_zero_access_to_real_home_and_no_writes_outside_output_dir(tmp_path, monkeypatch):
    # Simulate HOME=/nonexistent via env and verify generator writes ONLY inside output_dir.
    fake_home = tmp_path / "nonexistent-home"
    out_dir = tmp_path / "only-output"
    before_home = list(fake_home.glob("*")) if fake_home.exists() else []
    env = _clean_env("/nonexistent")
    # Point HOME / USERPROFILE to non-existent directories; generator must not create them.
    assert not Path("/nonexistent").exists() or True  # /nonexistent is not writable/created by us
    proc = subprocess.run(
        [
            sys.executable, str(GENERATOR_SCRIPT),
            "--output-dir", str(out_dir),
            "--seed", "7",
        ],
        env=env,
        cwd=str(REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stderr
    assert not Path("/nonexistent").exists(), "generator must not create /nonexistent home directory"
    after_home = list(fake_home.glob("*")) if fake_home.exists() else []
    assert before_home == after_home == []

    # Confirm all generated files live under output_dir (no stray sidecars elsewhere in tmp_path).
    files_under_tmp = [p for p in tmp_path.rglob("*") if p.is_file()]
    assert files_under_tmp, "expected fixture files"
    for p in files_under_tmp:
        assert out_dir in p.parents, f"unexpected file written outside output_dir: {p}"

    # Also verify direct library API when HOME env is monkeypatched in-process.
    monkeypatch.setenv("HOME", str(tmp_path / "never-created-home"))
    api_out = tmp_path / "api-out"
    manifest = _load_module("gen_mod_direct", GENERATOR_SCRIPT).generate_fixtures(
        api_out, seed=123, roles=["R"]
    )
    assert not Path(str(tmp_path / "never-created-home")).exists()
    assert manifest["roles_generated"] == ["R"]
    assert (api_out / EXPECTED_RELATIVE_PATHS["R"]).is_file()


def test_refuses_overwrite_without_clean(tmp_path):
    out_dir = tmp_path / "out"
    _run_cli(out_dir, seed=10)
    proc = subprocess.run(
        [sys.executable, str(GENERATOR_SCRIPT), "--output-dir", str(out_dir), "--seed", "10"],
        env=_clean_env("/nonexistent"),
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert proc.returncode != 0
    assert "overwrite" in proc.stderr or "FileExistsError" in proc.stderr or "failed" in proc.stderr


# ---------------------------------------------------------------------------
# SQR-75 fixture safety: ownership marker, fail-closed --clean, symlink guards.
# ---------------------------------------------------------------------------


def test_ownership_marker_records_generator_seed_paths_digests_and_sizes(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=4321)
    marker_path = out_dir / OWNERSHIP_MARKER_NAME
    assert marker_path == Path(manifest["ownership_marker"])
    assert marker_path.is_file() and not marker_path.is_symlink()
    # Atomic write (tempfile + os.replace) leaves no partial temp files behind.
    assert [p.name for p in out_dir.iterdir() if p.name.startswith("." + OWNERSHIP_MARKER_NAME)] == []

    marker = json.loads(marker_path.read_text(encoding="utf-8"))
    assert marker["generator"] == "generate_legacy_sqlite_fixtures.py"
    assert marker["seed"] == 4321
    assert sorted(marker["roles"]) == sorted(ALL_ROLES)
    for role, rel in EXPECTED_RELATIVE_PATHS.items():
        entry = marker["roles"][role]
        db_file = out_dir / rel
        assert entry["path"] == rel
        assert entry["seed"] == 4321
        assert entry["sha256"] == _sha256(db_file) == manifest["databases"][role]["file_sha256"]
        assert entry["size"] == db_file.stat().st_size == manifest["databases"][role]["file_size_bytes"]


def test_clean_refuses_unowned_existing_databases_and_leaves_everything_untouched(tmp_path):
    out_dir = tmp_path / "unowned"
    r_db = out_dir / EXPECTED_RELATIVE_PATHS["R"]
    r_db.parent.mkdir(parents=True)
    sentinel = b"\x00SENTINEL\xff\xfe not a libra database\x00\x01\x02"
    r_db.write_bytes(sentinel)
    # A real SQLite database in the Global role path plus a stray sidecar in the System role path.
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    g_db.parent.mkdir(parents=True)
    with closing(sqlite3.connect(g_db)) as conn:
        conn.execute("CREATE TABLE precious (v TEXT)")
        conn.execute("INSERT INTO precious VALUES ('user data')")
        conn.commit()
    s_sidecar = Path(str(out_dir / EXPECTED_RELATIVE_PATHS["S"]) + "-wal")
    s_sidecar.parent.mkdir(parents=True)
    s_sidecar.write_bytes(b"WAL-SENTINEL")
    (out_dir / "README.txt").write_text("unrelated user file", encoding="utf-8")
    before = _snapshot_files(out_dir)

    proc = _run_generator(out_dir, "--clean", seed=99)

    assert proc.returncode != 0, proc.stdout
    assert "refusing --clean" in proc.stderr and "not owned" in proc.stderr and "nothing was deleted" in proc.stderr
    # Fail closed: byte-for-byte identical tree, no marker, no new files, no sidecar removal.
    assert _snapshot_files(out_dir) == before
    assert not (out_dir / OWNERSHIP_MARKER_NAME).exists()
    assert r_db.read_bytes() == sentinel


def test_clean_with_invalid_ownership_marker_fails_closed(tmp_path):
    for idx, marker_payload in enumerate((
        "{not json",
        json.dumps({"generator": "some-other-tool", "roles": {}}),
        json.dumps({"generator": "generate_legacy_sqlite_fixtures.py", "roles": []}),
        json.dumps({"generator": "generate_legacy_sqlite_fixtures.py", "roles": {"R": {"path": "elsewhere.db"}}}),
    )):
        out_dir = tmp_path / f"invalid-marker-{idx}"
        r_db = out_dir / EXPECTED_RELATIVE_PATHS["R"]
        r_db.parent.mkdir(parents=True)
        r_db.write_bytes(b"\x00UNOWNED\x00")
        (out_dir / OWNERSHIP_MARKER_NAME).write_text(marker_payload, encoding="utf-8")
        before = _snapshot_files(out_dir)
        proc = _run_generator(out_dir, "--clean", "--roles", "R")
        assert proc.returncode != 0, marker_payload
        assert "ownership marker" in proc.stderr
        assert _snapshot_files(out_dir) == before


def test_clean_ignores_unrecognized_files_and_unrequested_roles(tmp_path):
    out_dir = tmp_path / "partial"
    # Unrecognized file inside the R directory and an unowned W database: neither is requested.
    (out_dir / "repo" / ".libra").mkdir(parents=True)
    (out_dir / "repo" / ".libra" / "operator-notes.db").write_bytes(b"KEEP")
    w_db = out_dir / EXPECTED_RELATIVE_PATHS["W"]
    w_db.parent.mkdir(parents=True)
    w_db.write_bytes(b"KEEP-W")

    proc = _run_generator(out_dir, "--clean", "--roles", "G", seed=3)
    assert proc.returncode == 0, proc.stderr
    assert (out_dir / EXPECTED_RELATIVE_PATHS["G"]).is_file()
    assert (out_dir / "repo" / ".libra" / "operator-notes.db").read_bytes() == b"KEEP"
    assert w_db.read_bytes() == b"KEEP-W"
    marker = json.loads((out_dir / OWNERSHIP_MARKER_NAME).read_text(encoding="utf-8"))
    assert list(marker["roles"]) == ["G"]
    # Requesting W afterwards still fails closed because W was never generated here.
    proc = _run_generator(out_dir, "--clean", "--roles", "W", seed=3)
    assert proc.returncode != 0 and "not owned" in proc.stderr
    assert w_db.read_bytes() == b"KEEP-W"


def test_clean_roles_r_regenerates_r_and_leaves_g_byte_for_byte_intact(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, first = _run_cli(out_dir, seed=11)
    marker_path = out_dir / OWNERSHIP_MARKER_NAME
    first_marker = json.loads(marker_path.read_text(encoding="utf-8"))
    untouched = {role: out_dir / rel for role, rel in EXPECTED_RELATIVE_PATHS.items() if role != "R"}
    before = {role: (_sha256(p), p.stat().st_mtime_ns) for role, p in untouched.items()}
    r_db = out_dir / EXPECTED_RELATIVE_PATHS["R"]
    assert _sha256(r_db) == first_marker["roles"]["R"]["sha256"]
    assert not any(os.path.lexists(p) for p in _sidecars_of(r_db))  # clean checkpointed DBs only

    proc, second = _run_cli(out_dir, seed=12, extra=["--clean", "--roles", "R"])

    assert second["roles_generated"] == ["R"]
    assert _sha256(r_db) == second["databases"]["R"]["file_sha256"] != first["databases"]["R"]["file_sha256"]
    for role, p in untouched.items():
        assert (_sha256(p), p.stat().st_mtime_ns) == before[role], f"untouched role {role} was modified"
    second_marker = json.loads(marker_path.read_text(encoding="utf-8"))
    assert sorted(second_marker["roles"]) == sorted(ALL_ROLES)
    for role in untouched:
        assert second_marker["roles"][role] == first_marker["roles"][role]
    assert second_marker["roles"]["R"] == {
        "path": EXPECTED_RELATIVE_PATHS["R"],
        "sha256": _sha256(r_db),
        "size": r_db.stat().st_size, "seed": 12,
    }
    assert second_marker["seed"] == 12


def test_clean_rejects_symlinked_libra_dir_and_leaves_external_db_untouched(tmp_path):
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=3)
    external = tmp_path / "external-home"
    external.mkdir()
    external_db = external / "libra.db"
    external_bytes = b"\x00EXTERNAL REAL REPO DATABASE\x00"
    external_db.write_bytes(external_bytes)
    libra_dir = out_dir / "repo" / ".libra"
    # Replace the owned directory with a symlink escaping output_dir (the marker still claims R).
    shutil.rmtree(libra_dir)
    libra_dir.symlink_to(external, target_is_directory=True)
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    g_before = _sha256(g_db)
    proc = _run_generator(out_dir, "--clean", seed=3)

    assert proc.returncode != 0, proc.stdout
    assert "symlink" in proc.stderr and "refusing" in proc.stderr
    assert libra_dir.is_symlink()
    assert external_db.read_bytes() == external_bytes
    assert sorted(p.name for p in external.iterdir()) == ["libra.db"]
    # Fail closed before cleaning: the owned G database is untouched too.
    assert _sha256(g_db) == g_before


def test_symlinked_output_dir_and_symlinked_target_files_are_rejected(tmp_path):
    external = tmp_path / "external"
    external.mkdir()
    external_db = external / "config.db"
    external_db.write_bytes(b"\x00EXTERNAL CONFIG\x00")
    # Case 1: --output-dir itself is a symlink.
    link = tmp_path / "linked-out"
    link.symlink_to(external, target_is_directory=True)
    proc = _run_generator(link, "--clean")
    assert proc.returncode != 0 and "symlinked --output-dir" in proc.stderr
    assert sorted(p.name for p in external.iterdir()) == ["config.db"]
    # Case 2: a target file inside output_dir is a symlink to the external database (no --clean).
    out_dir = tmp_path / "file-link"
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    g_db.parent.mkdir(parents=True)
    g_db.symlink_to(external_db)
    proc = _run_generator(out_dir, "--roles", "G")
    assert proc.returncode != 0 and "symlink" in proc.stderr
    assert g_db.is_symlink() and external_db.read_bytes() == b"\x00EXTERNAL CONFIG\x00"
    assert not (out_dir / OWNERSHIP_MARKER_NAME).exists()


# ---------------------------------------------------------------------------
# SQR-75 P0-01: --clean must prove ownership of every requested role (path, digest, size)
# before deleting anything, and orphan sidecars never count as owned.
# ---------------------------------------------------------------------------


def _write_external_sqlite_db(path: Path, value: str = "user data") -> bytes:
    """Create a real, non-synthetic SQLite database at ``path`` and return its bytes."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(path)) as conn:
        conn.execute("CREATE TABLE precious (v TEXT)")
        conn.execute("INSERT INTO precious VALUES (?)", (value,))
        conn.commit()
    return path.read_bytes()


def _precious_rows(path: Path) -> list[tuple[str]]:
    with closing(sqlite3.connect(path)) as conn:
        return conn.execute("SELECT v FROM precious").fetchall()


def _read_marker(out_dir: Path) -> dict:
    return json.loads((out_dir / OWNERSHIP_MARKER_NAME).read_text(encoding="utf-8"))


def _write_marker(out_dir: Path, marker: dict) -> None:
    (out_dir / OWNERSHIP_MARKER_NAME).write_text(json.dumps(marker, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def _generate_r(out_dir: Path, seed: int = 21) -> Path:
    _run_cli(out_dir, seed=seed, extra=["--roles", "R"])
    return out_dir / EXPECTED_RELATIVE_PATHS["R"]


@pytest.mark.parametrize(
    "case",
    [
        "replaced-db",
        "same-size-tamper",
        "marker-size-stale",
        "marker-digest-stale",
        "marker-digest-malformed",
        "marker-size-negative",
        "marker-size-bool",
    ],
)
def test_clean_rejects_replaced_db_with_stale_marker_digest_or_size(tmp_path, case):
    out_dir = tmp_path / f"fixtures-{case}"
    r_db = _generate_r(out_dir)
    marker_path = out_dir / OWNERSHIP_MARKER_NAME
    assert _read_marker(out_dir)["roles"]["R"]["sha256"] == _sha256(r_db)

    if case == "replaced-db":
        # A real user database now sits where the owned synthetic R used to be; marker is stale.
        _write_external_sqlite_db(r_db)
    elif case == "same-size-tamper":
        data = bytearray(r_db.read_bytes())
        data[-1] ^= 0xFF
        r_db.write_bytes(bytes(data))
    elif case == "marker-size-stale":
        marker = _read_marker(out_dir)
        marker["roles"]["R"]["size"] += 1
        _write_marker(out_dir, marker)
    elif case == "marker-digest-stale":
        marker = _read_marker(out_dir)
        marker["roles"]["R"]["sha256"] = hashlib.sha256(b"another database").hexdigest()
        _write_marker(out_dir, marker)
    elif case == "marker-digest-malformed":
        marker = _read_marker(out_dir)
        marker["roles"]["R"]["sha256"] = "deadbeef"
        _write_marker(out_dir, marker)
    elif case == "marker-size-negative":
        marker = _read_marker(out_dir)
        marker["roles"]["R"]["size"] = -1
        _write_marker(out_dir, marker)
    elif case == "marker-size-bool":
        marker = _read_marker(out_dir)
        marker["roles"]["R"]["size"] = True
        _write_marker(out_dir, marker)
    else:
        raise AssertionError(case)

    before = _snapshot_files(out_dir)
    proc = _run_generator(out_dir, "--clean", "--roles", "R", seed=22)

    assert proc.returncode != 0, proc.stdout
    assert "refusing --clean" in proc.stderr and "nothing was deleted" in proc.stderr, proc.stderr
    assert "ownership marker" in proc.stderr, proc.stderr
    if case == "replaced-db":
        assert _precious_rows(r_db) == [("user data",)]
        assert "modified" in proc.stderr
    elif case == "same-size-tamper":
        assert "modified" in proc.stderr
    elif case in ("marker-digest-malformed", "marker-size-negative", "marker-size-bool"):
        assert "invalid" in proc.stderr
    else:
        assert "modified" in proc.stderr
    # Fail closed: the (possibly real) database, the stale marker and every other file are intact.
    assert _snapshot_files(out_dir) == before


def test_clean_accepts_uppercase_hex_marker_digest(tmp_path):
    out_dir = tmp_path / "fixtures"
    r_db = _generate_r(out_dir)
    marker = _read_marker(out_dir)
    marker["roles"]["R"]["sha256"] = marker["roles"]["R"]["sha256"].upper()
    _write_marker(out_dir, marker)
    proc, manifest = _run_cli(out_dir, seed=23, extra=["--clean", "--roles", "R"])
    assert manifest["roles_generated"] == ["R"]
    assert _read_marker(out_dir)["roles"]["R"]["sha256"] == _sha256(r_db)


def test_clean_and_non_clean_reject_orphan_sidecars(tmp_path):
    for suffix in ("-wal", "-shm", "-journal"):
        # Case 1: orphan sidecar next to an ABSENT target (no marker, nothing owned).
        out_dir = tmp_path / f"orphan-absent{suffix}"
        g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
        sidecar = Path(str(g_db) + suffix)
        sidecar.parent.mkdir(parents=True)
        sidecar.write_bytes(b"ORPHAN-SENTINEL")
        before = _snapshot_files(out_dir)
        proc = _run_generator(out_dir, "--clean", "--roles", "G", seed=5)
        assert proc.returncode != 0, proc.stdout
        assert "refusing --clean" in proc.stderr and "orphan sidecar" in proc.stderr, proc.stderr
        assert _snapshot_files(out_dir) == before and not g_db.exists()
        assert not (out_dir / OWNERSHIP_MARKER_NAME).exists()
        proc = _run_generator(out_dir, "--roles", "G", seed=5)
        assert proc.returncode != 0, proc.stdout
        assert "refusing to overwrite" in proc.stderr and suffix in proc.stderr, proc.stderr
        assert _snapshot_files(out_dir) == before and not g_db.exists()

        # Case 2: orphan sidecar next to a PRESENT but unowned (real user) database.
        out_dir = tmp_path / f"orphan-unowned{suffix}"
        g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
        g_bytes = _write_external_sqlite_db(g_db)
        rows_before = _precious_rows(g_db)  # read before planting the sidecar: sqlite would consume it
        sidecar = Path(str(g_db) + suffix)
        sidecar.write_bytes(b"ORPHAN-SENTINEL")
        before = _snapshot_files(out_dir)
        proc = _run_generator(out_dir, "--clean", "--roles", "G", seed=5)
        assert proc.returncode != 0, proc.stdout
        assert "refusing --clean" in proc.stderr and "not owned" in proc.stderr, proc.stderr
        assert _snapshot_files(out_dir) == before
        assert g_db.read_bytes() == g_bytes and sidecar.read_bytes() == b"ORPHAN-SENTINEL"
        proc = _run_generator(out_dir, "--roles", "G", seed=5)
        assert proc.returncode != 0, proc.stdout
        assert "refusing to overwrite" in proc.stderr, proc.stderr
        assert _snapshot_files(out_dir) == before
        assert _precious_rows(g_db) == rows_before == [("user data",)]

        # Case 3: owned database with a stray sidecar, WITHOUT --clean: nothing may be replaced
        # or deleted (the stray sidecar would otherwise be silently unlinked after os.replace).
        out_dir = tmp_path / f"owned-sidecar{suffix}"
        _run_cli(out_dir, seed=6, extra=["--roles", "G"])
        g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
        g_before = _sha256(g_db)
        sidecar = Path(str(g_db) + suffix)
        sidecar.write_bytes(b"STRAY-SENTINEL")
        before = _snapshot_files(out_dir)
        proc = _run_generator(out_dir, "--roles", "G", seed=6)
        assert proc.returncode != 0, proc.stdout
        assert "refusing to overwrite" in proc.stderr, proc.stderr
        assert _snapshot_files(out_dir) == before and _sha256(g_db) == g_before
        assert sidecar.read_bytes() == b"STRAY-SENTINEL"
        assert _read_marker(out_dir)["roles"]["G"]["sha256"] == g_before
        # With --clean the stray sidecar is STILL refused: generated fixtures never have sidecars
        # and the marker records no sidecar ownership, so neither the sidecar nor the otherwise
        # unmodified owned database is deleted (codex-3 P0-01).
        _assert_clean_refusal(_run_generator(out_dir, "--clean", "--roles", "G", seed=7),
            "refusing --clean", "sidecar", "nothing was deleted")
        assert _snapshot_files(out_dir) == before and _sha256(g_db) == g_before
        assert sidecar.read_bytes() == b"STRAY-SENTINEL"
        # Only after the operator removes the stray sidecar manually does --clean regenerate.
        sidecar.unlink()
        proc, manifest = _run_cli(out_dir, seed=8, extra=["--clean", "--roles", "G"])
        assert manifest["roles_generated"] == ["G"]
        assert _read_marker(out_dir)["roles"]["G"]["sha256"] == _sha256(g_db)
        assert not any(os.path.lexists(p) for p in _sidecars_of(g_db))


@pytest.mark.parametrize("suffix", ["-wal", "-shm", "-journal"])
@pytest.mark.parametrize("sidecar_kind", ["regular-file", "directory", "symlink-to-db", "dangling-symlink"])
def test_clean_refuses_stray_sidecar_next_to_owned_db_and_preserves_every_byte(tmp_path, suffix, sidecar_kind):
    out_dir = tmp_path / "fixtures"
    _, first = _run_cli(out_dir, seed=61, extra=["--roles", "G"])
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    sidecar = Path(str(g_db) + suffix)
    external = tmp_path / "external-target.txt"
    external.write_bytes(b"EXTERNAL-TARGET")
    if sidecar_kind == "regular-file":
        sidecar.write_bytes(b"STRAY-SENTINEL")
    elif sidecar_kind == "directory":
        sidecar.mkdir()
    elif sidecar_kind == "symlink-to-db":
        sidecar.symlink_to(g_db)
    else:
        sidecar.symlink_to(tmp_path / "does-not-exist")
    marker_path = out_dir / OWNERSHIP_MARKER_NAME
    db_bytes = g_db.read_bytes()
    marker_bytes = marker_path.read_bytes()
    assert _sha256(g_db) == _read_marker(out_dir)["roles"]["G"]["sha256"]  # database itself is unmodified
    before = _snapshot_files(out_dir)
    assert os.path.lexists(sidecar)

    for extra in (["--clean"], ["--clean", "--roles", "G"], ["--roles", "G"]):
        proc = _run_generator(out_dir, *extra, seed=62)
        assert proc.returncode == 1, proc.stdout
        if "--clean" in extra:
            _assert_clean_refusal(proc, "refusing --clean", suffix, "not owned by this generator", "nothing was deleted")
        else:
            _assert_clean_refusal(proc, "refusing to overwrite", suffix)
        assert _snapshot_files(out_dir) == before

    # Byte-for-byte preservation of the stray sidecar, the requested database and the marker.
    assert _snapshot_files(out_dir) == before
    assert g_db.read_bytes() == db_bytes
    assert marker_path.read_bytes() == marker_bytes == json.dumps(
        _read_marker(out_dir), indent=2, sort_keys=True
    ).encode("utf-8") + b"\n"
    if sidecar_kind == "regular-file":
        assert sidecar.read_bytes() == b"STRAY-SENTINEL"
    elif sidecar_kind == "directory":
        assert sidecar.is_dir()
    elif sidecar_kind == "symlink-to-db":
        assert sidecar.is_symlink() and os.readlink(sidecar) == str(g_db)
        assert g_db.read_bytes() == db_bytes
    else:
        assert sidecar.is_symlink() and not sidecar.exists()
    assert external.read_bytes() == b"EXTERNAL-TARGET"
    assert first["roles_generated"] == ["G"] and (out_dir / EXPECTED_RELATIVE_PATHS["G"]).is_file()
    # Marker entries for roles generated in this directory are untouched.
    assert sorted(_read_marker(out_dir)["roles"]) == ["G"]


@pytest.mark.parametrize("which", ["R", "A"])
def test_clean_sidecar_on_any_requested_role_blocks_all_roles_atomically(tmp_path, which):
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=64, extra=["--roles", "R,A,G"])
    db = {role: out_dir / rel for role, rel in EXPECTED_RELATIVE_PATHS.items() if role in ("R", "A", "G")}
    bytes_before = {role: p.read_bytes() for role, p in db.items()}
    marker_bytes = (out_dir / OWNERSHIP_MARKER_NAME).read_bytes()
    sidecar = Path(str(db[which]) + "-shm")
    sidecar.write_bytes(b"STRAY-SHM")
    before = _snapshot_files(out_dir)

    proc = _run_generator(out_dir, "--clean", "--roles", "R,A,G", seed=65)

    _assert_clean_refusal(proc, "refusing --clean", "sidecar", f"role {which}", "nothing was deleted")
    assert _snapshot_files(out_dir) == before
    for role, p in db.items():
        assert p.read_bytes() == bytes_before[role]
    assert sidecar.read_bytes() == b"STRAY-SHM"
    assert (out_dir / OWNERSHIP_MARKER_NAME).read_bytes() == marker_bytes
    assert sorted(_read_marker(out_dir)["roles"]) == ["A", "G", "R"]


@pytest.mark.parametrize("order", ["R,A", "A,R"])
def test_clean_mixed_valid_and_invalid_roles_deletes_nothing(tmp_path, order):
    for variant in ("external-a", "tampered-a"):
        out_dir = tmp_path / f"{variant}-{order}"
        a_path = out_dir / EXPECTED_RELATIVE_PATHS["A"]
        if variant == "external-a":
            # R is generated and owned; A is a real user database the marker knows nothing about.
            _generate_r(out_dir, seed=31)
            a_bytes = _write_external_sqlite_db(a_path, "capture user data")
        else:
            # Both generated and owned, then A is tampered with after generation.
            _run_cli(out_dir, seed=31, extra=["--roles", "R,A"])
            a_bytes = a_path.read_bytes() + b"TAMPERED"
            a_path.write_bytes(a_bytes)
        r_bytes = (out_dir / EXPECTED_RELATIVE_PATHS["R"]).read_bytes()
        marker_before = (out_dir / OWNERSHIP_MARKER_NAME).read_bytes()
        before = _snapshot_files(out_dir)

        proc = _run_generator(out_dir, "--clean", "--roles", order, seed=32)

        assert proc.returncode != 0, proc.stdout
        assert "refusing --clean" in proc.stderr and "nothing was deleted" in proc.stderr, proc.stderr
        # The valid role R must survive too: the whole request is rejected atomically.
        assert _snapshot_files(out_dir) == before
        assert (out_dir / EXPECTED_RELATIVE_PATHS["R"]).read_bytes() == r_bytes
        assert a_path.read_bytes() == a_bytes
        assert (out_dir / OWNERSHIP_MARKER_NAME).read_bytes() == marker_before
        if variant == "external-a":
            assert _precious_rows(a_path) == [("capture user data",)]
            assert "not owned" in proc.stderr
        else:
            assert "modified" in proc.stderr
        # Nothing was regenerated: a non-clean rerun still refuses the occupied targets.
        proc = _run_generator(out_dir, "--roles", order, seed=32)
        assert proc.returncode != 0 and "refusing to overwrite" in proc.stderr
        assert _snapshot_files(out_dir) == before
# ---------------------------------------------------------------------------
# SQR-75 P1-01: --json-manifest must be validated before any cleanup/generation and must never
# overwrite protected fixture files, the ownership marker, sidecars or symlinks.
# ---------------------------------------------------------------------------


def _generate_all_roles_for_manifest_tests(tmp_path: Path, seed: int = 71) -> Path:
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=seed)
    return out_dir


def _refusing_manifest(proc: subprocess.CompletedProcess[str], *needles: str) -> None:
    assert proc.returncode == 1, f"expected exit 1, got {proc.returncode}\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
    assert proc.stdout == "", proc.stdout
    assert "Traceback" not in proc.stderr, proc.stderr
    assert proc.stderr.startswith("error: refusing --json-manifest: "), proc.stderr
    assert proc.stderr.count("\n") == 1, proc.stderr  # single actionable line, no traceback
    for needle in needles:
        assert needle in proc.stderr, f"missing {needle!r} in:\n{proc.stderr}"


@pytest.mark.parametrize(
    "target",
    [
        "requested-role-db", "unrequested-role-db", "ownership-marker",
        "sidecar-wal", "sidecar-shm", "sidecar-journal", "unrequested-role-sidecar",
    ],
)
@pytest.mark.parametrize("mode", ["--clean", "no-clean", "fresh-dir"])
def test_json_manifest_refuses_protected_fixture_paths_before_any_mutation(tmp_path, target, mode):
    external = tmp_path / "external"
    external.mkdir()
    sidecar_sentinel = b"SIDECAR-SENTINEL"
    if mode == "fresh-dir":
        out_dir = tmp_path / "fresh"  # nothing generated yet: must stay completely absent
        dest = {
            "requested-role-db": out_dir / EXPECTED_RELATIVE_PATHS["G"],
            "unrequested-role-db": out_dir / EXPECTED_RELATIVE_PATHS["R"],
            "ownership-marker": out_dir / OWNERSHIP_MARKER_NAME,
            "sidecar-wal": Path(str(out_dir / EXPECTED_RELATIVE_PATHS["G"]) + "-wal"),
            "sidecar-shm": Path(str(out_dir / EXPECTED_RELATIVE_PATHS["G"]) + "-shm"),
            "sidecar-journal": Path(str(out_dir / EXPECTED_RELATIVE_PATHS["G"]) + "-journal"),
            "unrequested-role-sidecar": Path(str(out_dir / EXPECTED_RELATIVE_PATHS["W"]) + "-wal"),
        }[target]
        # A stray file at the protected sidecar path must survive untouched as well.
        if "sidecar" in target:
            dest.parent.mkdir(parents=True)
            dest.write_bytes(sidecar_sentinel)
        before = _snapshot_files(tmp_path)
        proc = _run_generator(out_dir, "--roles", "G", seed=72, manifest=dest)
        _refusing_manifest(proc, str(dest), "nothing was generated or deleted")
        if "sidecar" in target:
            # Only the planted sidecar exists; no database, marker or other directory was created.
            assert sorted(p.relative_to(out_dir).as_posix() for p in out_dir.rglob("*") if p.is_file()) == [
                dest.relative_to(out_dir).as_posix()
            ]
            assert sorted(p.relative_to(out_dir).as_posix() for p in out_dir.rglob("*") if p.is_dir()) == sorted(
                anc.relative_to(out_dir).as_posix()
                for anc in [dest.parent, *dest.parent.parents]
                if anc != out_dir and out_dir in anc.parents
            )
            assert dest.read_bytes() == sidecar_sentinel
        else:
            assert not out_dir.exists(), "rejected --json-manifest must not even create --output-dir"
        assert _snapshot_files(tmp_path) == before
        return

    out_dir = _generate_all_roles_for_manifest_tests(tmp_path)
    assert sorted(_read_marker(out_dir)["roles"]) == sorted(ALL_ROLES)
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    sidecar_targets = {
        "sidecar-wal": Path(str(g_db) + "-wal"),
        "sidecar-shm": Path(str(g_db) + "-shm"),
        "sidecar-journal": Path(str(g_db) + "-journal"),
        "unrequested-role-sidecar": Path(str(out_dir / EXPECTED_RELATIVE_PATHS["W"]) + "-wal"),
    }
    if target in sidecar_targets:
        dest = sidecar_targets[target]
        dest.write_bytes(sidecar_sentinel)  # stray, unowned sidecar file that must survive
    else:
        dest = {
            "requested-role-db": g_db,
            "unrequested-role-db": out_dir / EXPECTED_RELATIVE_PATHS["R"],
            "ownership-marker": out_dir / OWNERSHIP_MARKER_NAME,
        }[target]
    assert dest.exists() and dest.is_file()
    dest_bytes = dest.read_bytes()
    dest_role = "G" if dest == g_db else "R"
    before = _snapshot_files(tmp_path)
    extra = ["--clean"] if mode == "--clean" else []

    proc = _run_generator(out_dir, *extra, "--roles", "G", seed=73, manifest=dest)

    _refusing_manifest(proc, str(dest), "nothing was generated or deleted")
    assert _snapshot_files(tmp_path) == before
    assert dest.read_bytes() == dest_bytes
    if target == "ownership-marker":
        assert "ownership marker" in proc.stderr
    elif "sidecar" in target:
        assert "sidecar" in proc.stderr and dest.read_bytes() == sidecar_sentinel
    else:
        assert f"role {dest_role} database" in proc.stderr
        assert _sha256(dest) == _read_marker(out_dir)["roles"][dest_role]["sha256"]
    # The previously generated databases are intact and still owned (a valid rerun works).
    assert sorted(_read_marker(out_dir)["roles"]) == sorted(ALL_ROLES)
    for role, rel in EXPECTED_RELATIVE_PATHS.items():
        assert _sha256(out_dir / rel) == _read_marker(out_dir)["roles"][role]["sha256"]


@pytest.mark.parametrize("kind", ["dangling", "to-regular-file", "to-role-db", "to-output-dir-component"])
def test_json_manifest_refuses_symlink_destinations(tmp_path, kind):
    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=74)
    regular = tmp_path / "notes.txt"
    regular.write_bytes(b"OPERATOR NOTES - KEEP")
    external_db = tmp_path / "external.db"
    external_bytes = _write_external_sqlite_db(external_db, "external user data")
    dest = tmp_path / "chosen-manifest.json"
    if kind == "dangling":
        dest.symlink_to(tmp_path / "missing-target.json")
    elif kind == "to-regular-file":
        dest.symlink_to(regular)
    elif kind == "to-role-db":
        dest.symlink_to(out_dir / EXPECTED_RELATIVE_PATHS["G"])
        g_db_bytes = (out_dir / EXPECTED_RELATIVE_PATHS["G"]).read_bytes()
    else:
        # Final component is a plain name, but an intermediate directory is a symlink into the
        # output directory: the resolved destination would land beside protected fixtures.
        dest = tmp_path / "alias-dir" / "sub" / "manifest.json"
        dest.parent.parent.mkdir()
        (dest.parent.parent / "sub").symlink_to(out_dir / "global", target_is_directory=True)
    before = _snapshot_files(tmp_path)

    for extra in ([], ["--clean"]):
        proc = _run_generator(out_dir, *extra, "--roles", "G", seed=75, manifest=dest)
        _refusing_manifest(proc, "is a symlink")
        assert _snapshot_files(tmp_path) == before

    if kind == "dangling":
        assert dest.is_symlink() and not dest.exists()
    elif kind == "to-regular-file":
        assert dest.is_symlink() and regular.read_bytes() == b"OPERATOR NOTES - KEEP"
        assert not (tmp_path / "missing-target.json").exists()
    elif kind == "to-role-db":
        assert dest.is_symlink()
        assert dest.read_bytes() == g_db_bytes  # role DB byte-for-byte unchanged
        assert sorted(p.name for p in (out_dir / "global").iterdir()) == ["config.db"]
    else:
        assert (dest.parent.parent / "sub").is_symlink() and not dest.exists()
        assert not list((out_dir / "global").glob("*.json"))  # nothing written through the symlinked dir
    assert external_db.read_bytes() == external_bytes and _precious_rows(external_db) == [("external user data",)]


@pytest.mark.parametrize("kind", ["output-dir", "plain-directory"])
def test_json_manifest_refuses_directory_destinations(tmp_path, kind):
    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=76)
    plain = tmp_path / "plain-dir"
    plain.mkdir()
    (plain / "keep.txt").write_bytes(b"KEEP")
    dest = {"output-dir": out_dir, "plain-directory": plain}[kind]
    before = _snapshot_files(tmp_path)
    proc = _run_generator(out_dir, "--roles", "G", seed=77, manifest=dest)
    _refusing_manifest(proc, "existing directory", str(dest))
    assert _snapshot_files(tmp_path) == before


def test_json_manifest_refuses_dotdot_alias_and_empty_destination(tmp_path):
    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=76)
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    # Lexically different, resolves onto the requested role database.
    alias = out_dir / "repo" / ".libra" / ".." / ".." / "global" / "config.db"
    assert os.path.realpath(alias) == os.path.realpath(g_db)
    before = _snapshot_files(tmp_path)
    proc = _run_generator(out_dir, "--roles", "G", "--clean", seed=78, manifest=alias)
    _refusing_manifest(proc, "role G database", "nothing was generated or deleted")
    assert _snapshot_files(tmp_path) == before
    proc = _run_generator(out_dir, "--roles", "G", manifest=Path("."))
    _refusing_manifest(proc, "empty")
    assert _snapshot_files(tmp_path) == before


def test_json_manifest_refuses_hardlink_to_protected_db(tmp_path):
    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=78)
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    hardlink = tmp_path / "sneaky-manifest.json"
    os.link(g_db, hardlink)
    before = _snapshot_files(tmp_path)
    proc = _run_generator(out_dir, "--roles", "G", seed=79, manifest=hardlink)
    _refusing_manifest(proc, str(hardlink), "role G database", "nothing was generated or deleted")
    assert _snapshot_files(tmp_path) == before and _sha256(g_db) == _read_marker(out_dir)["roles"]["G"]["sha256"]


def test_json_manifest_written_atomically_and_never_leaves_temp_files(tmp_path):
    out_dir = tmp_path / "fixtures"
    _, manifest = _run_cli(out_dir, seed=80)
    assert Path(manifest["json_manifest"]) == (out_dir.parent / f"{out_dir.name}-manifest.json").absolute()
    # Explicit destination in a not-yet-existing parent directory.
    dest = tmp_path / "nested" / "deeper" / "manifest.json"
    proc = _run_generator(out_dir, "--roles", "G", "--clean", seed=81, manifest=dest)
    assert proc.returncode == 0, proc.stderr
    written = json.loads(dest.read_text(encoding="utf-8"))
    assert written["roles_generated"] == ["G"] and written["seed"] == 81
    assert Path(written["json_manifest"]) == dest
    assert sorted(p.name for p in dest.parent.iterdir()) == ["manifest.json"]  # no .manifest.json.*.tmp left
    # Overwriting an existing regular, unprotected manifest file is allowed and atomic.
    dest.write_bytes(b"OLD")
    proc = _run_generator(out_dir, "--roles", "G", "--clean", seed=82, manifest=dest)
    assert proc.returncode == 0, proc.stderr
    assert json.loads(dest.read_text(encoding="utf-8"))["seed"] == 82
    assert sorted(p.name for p in dest.parent.iterdir()) == ["manifest.json"]
    # A manifest inside --output-dir (not a protected name) is permitted and leaves no temp files.
    inside = out_dir / "manifest.json"
    proc = _run_generator(out_dir, "--roles", "G", "--clean", seed=83, manifest=inside)
    assert proc.returncode == 0, proc.stderr
    assert inside.is_file() and not inside.is_symlink()
    names = {p.name for p in out_dir.iterdir()}
    assert {".sqr75-synthetic-fixtures.json", "global", "manifest.json"} <= names  # all roles still present
    assert not any(n.startswith(".manifest.json.") or n.startswith("..sqr75") for n in names)  # no temp files
    # A destination whose parent is an existing regular file fails cleanly without a traceback.
    blocked = tmp_path / "notes.txt" / "manifest.json"
    blocked.parent.write_bytes(b"NOT A DIRECTORY")
    before = _snapshot_files(tmp_path)
    proc = _run_generator(out_dir, "--roles", "G", "--clean", seed=84, manifest=blocked)
    _refusing_manifest(proc, "not a directory")
    assert _snapshot_files(tmp_path) == before  # rejected up front: fixtures were not regenerated


# ---------------------------------------------------------------------------
# SQR-75 P0-01: the verified file identity (st_dev, st_ino, size, sha256) is re-checked right
# before each unlink; a file swapped or modified after the all-or-nothing pass aborts the unlink.
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "case",
    [
        "replaced-inode-first-role",
        "modified-content-first-role",
        "sidecar-appears-first-role",
        "symlink-swap-first-role",
        "replaced-inode-second-role",
    ],
)
def test_clean_reverifies_file_identity_and_digest_immediately_before_unlink(tmp_path, monkeypatch, case):
    gen = _load_module("gen_reverify", GENERATOR_SCRIPT)
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=91, extra=["--roles", "G,S"])
    g_db, s_db = (out_dir / EXPECTED_RELATIVE_PATHS[r] for r in ("G", "S"))
    original_bytes = {"G": g_db.read_bytes(), "S": s_db.read_bytes()}
    original_inodes = {"G": g_db.stat().st_ino, "S": s_db.stat().st_ino}
    marker_bytes = (out_dir / OWNERSHIP_MARKER_NAME).read_bytes()
    real_digest = gen._digest_regular_file_no_follow
    calls = {"n": 0}
    # Call order inside _clean_requested_roles for roles G,S: pre-validate G, pre-validate S,
    # re-verify G (unlink G), re-verify S (unlink S). Tamper right after the relevant call returns.
    tamper_after_call = 3 if case.endswith("second-role") else 1
    target = s_db if case.endswith("second-role") else g_db
    replacement = b"REPLACED-FIXTURE-CONTENT"

    def tampering_digest(path):
        result = real_digest(path)
        calls["n"] += 1
        if calls["n"] == tamper_after_call:
            if "replaced-inode" in case:
                staging = target.parent / f".{target.name}.swap"
                staging.write_bytes(original_bytes["S" if target is s_db else "G"])
                os.replace(staging, target)  # identical bytes, different inode
            elif "modified-content" in case:
                data = bytearray(target.read_bytes())
                data[-1] ^= 0xFF  # same inode, same size, different digest
                with open(target, "r+b") as fh:
                    fh.seek(-1, os.SEEK_END)
                    fh.write(bytes(data[-1:]))
            elif "sidecar-appears" in case:
                Path(str(target) + "-wal").write_bytes(b"LATE-WAL")
            else:  # symlink swap
                moved = target.parent / f".{target.name}.moved"
                os.replace(target, moved)
                target.symlink_to(moved)
        return result

    monkeypatch.setattr(gen, "_digest_regular_file_no_follow", tampering_digest)
    before = _snapshot_files(out_dir)

    with pytest.raises(PermissionError) as excinfo:
        gen.generate_fixtures(out_dir, seed=92, roles=["G", "S"], clean_output=True)

    err = str(excinfo.value)
    assert "refusing --clean" in err and "after validation" in err and str(target) in err
    if case == "replaced-inode-second-role":
        # G was legitimately verified+unlinked before the tampered S was re-checked; the message
        # must say so instead of claiming nothing was deleted, name exactly what was removed,
        # and never promise a regeneration that does not happen (P2-01).
        assert not g_db.exists()
        assert "1 earlier verified database(s) were already removed" in err
        assert f"role G ({g_db})" in err and "role S" not in err.split("already removed")[1].split("—")[0]
        assert "generation was aborted" in err and "no database was regenerated" in err
        assert "re-run with --clean to regenerate every requested role" in err
        assert "will be regenerated" not in err and "nothing was deleted" not in err
        changed = {g_db.relative_to(out_dir).as_posix(), s_db.relative_to(out_dir).as_posix()}
    else:
        assert "nothing was deleted" in err and g_db.exists()
        assert "generation was aborted" in err and "will be regenerated" not in err
        changed = {g_db.relative_to(out_dir).as_posix()}
        if case == "symlink-swap-first-role":
            changed.add((g_db.parent / f".{g_db.name}.moved").relative_to(out_dir).as_posix())
    assert _unchanged_except(before, _snapshot_files(out_dir), changed)
    if "replaced-inode" in case:
        assert "was replaced (inode" in err and target.read_bytes() == original_bytes["S" if target is s_db else "G"]
        assert target.stat().st_ino != original_inodes["S" if target is s_db else "G"]
    elif "modified-content" in case:
        assert "was modified" in err and target.stat().st_ino == original_inodes["G"]
        assert target.read_bytes()[-1] != original_bytes["G"][-1]
    elif "sidecar-appears" in case:
        assert "acquired sidecar" in err and Path(str(target) + "-wal").read_bytes() == b"LATE-WAL"
    else:
        assert "no longer a regular file" in err and target.is_symlink()
        assert os.stat(target).st_size == len(original_bytes["G"])
    if case == "sidecar-appears-first-role":
        # The late sidecar is also still there (never unlinked), and the tampered DB itself is intact.
        assert Path(str(g_db) + "-wal").read_bytes() == b"LATE-WAL" and g_db.read_bytes() == original_bytes["G"]
    assert (out_dir / OWNERSHIP_MARKER_NAME).read_bytes() == marker_bytes
    assert s_db.exists()  # S is never reached after the abort on G, and never deleted after tampering


    # --- P1-01 (Round 4): case-insensitive aliases of protected paths ------------------------
#
# Before a database exists, ``os.path.samefile`` fails and ``realpath`` keeps the typed case, so
# on APFS/NTFS ``global/CONFIG.DB`` used to pass validation and the manifest then REPLACED the
# freshly generated SQLite database (or the ownership marker, or created a -WAL sidecar that blocks
# every later --clean). Every alias must be refused up front on every platform, case-sensitive or not.

CASE_ALIAS_TARGETS = {
    # (requested role G unless stated otherwise)
    "requested-role-db-upper": ("global/CONFIG.DB", "G"),
    "requested-role-db-upper-dir": ("GLOBAL/Config.Db", "G"),
    "unrequested-role-db": ("repo/.LIBRA/libra.DB", "R"),
    "unrequested-role-db-capture": ("repo/.libra/private/CAPTURE.DB", "A"),
    "ownership-marker-upper": (".SQR75-SYNTHETIC-FIXTURES.JSON", None),
    "ownership-marker-mixed": (".Sqr75-Synthetic-Fixtures.Json", None),
    "sidecar-wal": ("global/config.db-WAL", "G"),
    "sidecar-shm-upper": ("GLOBAL/CONFIG.DB-shm", "G"),
    "sidecar-journal-unrequested": ("repo/.libra/config-worktree/config.db-JOURNAL", "W"),
}


@pytest.mark.parametrize("alias", sorted(CASE_ALIAS_TARGETS))
@pytest.mark.parametrize("mode", ["fresh-dir", "--clean", "no-clean"])
def test_json_manifest_refuses_case_insensitive_aliases_of_protected_paths(tmp_path, alias, mode):
    rel_alias, role = CASE_ALIAS_TARGETS[alias]
    if mode == "fresh-dir":
        out_dir = tmp_path / "fresh"  # nothing exists yet: must stay completely absent
        dest = out_dir / rel_alias
        before = _snapshot_files(tmp_path)
        proc = _run_generator(out_dir, "--roles", "G", seed=201, manifest=dest)
        _refusing_manifest(proc, str(dest), "nothing was generated or deleted", "case-insensitive")
        assert f"role {role} database" in proc.stderr if role is not None else "ownership marker" in proc.stderr
        assert not out_dir.exists(), "a case alias must be refused before --output-dir is created"
        assert _snapshot_files(tmp_path) == before
        return

    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=202)
    marker = _read_marker(out_dir)
    assert sorted(marker["roles"]) == sorted(ALL_ROLES)
    dest = out_dir / rel_alias
    # On a case-insensitive filesystem the alias IS the existing protected file; the generator
    # must refuse it exactly like the lowercase spelling instead of overwriting it with JSON.
    if dest.exists():
        assert os.path.samefile(dest, out_dir / rel_alias.lower())
    before = _snapshot_files(tmp_path)
    extra = ["--clean"] if mode == "--clean" else []
    proc = _run_generator(out_dir, *extra, "--roles", "G", seed=203, manifest=dest)
    _refusing_manifest(proc, str(dest), "nothing was generated or deleted", "case-insensitive")
    if role is not None:
        assert f"role {role} database" in proc.stderr
        # The database itself is still the intact SQLite file; the alias is either absent (sidecar
        # alias) or the very same inode as that database (DB alias on a case-insensitive filesystem).
        db = out_dir / rel_alias.lower().split("-wal")[0].split("-shm")[0].split("-journal")[0]
        assert db.read_bytes()[:16] == b"SQLite format 3\x00"
        assert not dest.exists() or os.path.samefile(dest, db)
    else:
        assert "ownership marker" in proc.stderr
    assert _snapshot_files(tmp_path) == before
    # Every previously generated database is intact and still owned (a valid rerun works).
    for r, rel in EXPECTED_RELATIVE_PATHS.items():
        assert _sha256(out_dir / rel) == marker["roles"][r]["sha256"]
    assert _read_marker(out_dir) == marker
    assert sorted(_read_marker(out_dir)["roles"]) == sorted(ALL_ROLES)


@pytest.mark.parametrize(
    "rel_alias",
    [
        *[v[0] for v in CASE_ALIAS_TARGETS.values()],
        # Not protected: a sibling file whose name merely starts like a database, and the manifest's own name.
        "global/config.db.tmp",
        "manifest.json",
    ],
)
def test_case_alias_detection_does_not_depend_on_filesystem_case_sensitivity(tmp_path, rel_alias):
    # Unit level: the comparison itself is case-folded, so even on a case-sensitive filesystem
    # (where the alias would be a *different* new file) the destination is rejected, without any
    # file on disk (the output directory does not even exist yet).
    gen = _load_module("gen_case_alias_unit", GENERATOR_SCRIPT)
    absent_out = (tmp_path / "not-created-yet").resolve()
    protected_rel = rel_alias.lower()
    protected = {OWNERSHIP_MARKER_NAME, *EXPECTED_RELATIVE_PATHS.values()}
    protected |= {f"{db}{sfx}" for db in EXPECTED_RELATIVE_PATHS.values() for sfx in ("-wal", "-shm", "-journal")}
    fault = gen._json_manifest_destination_fault(absent_out / rel_alias, absent_out)
    if protected_rel in protected:
        assert fault is not None and "case-insensitive" in str(fault), (rel_alias, fault)
    else:
        assert fault is None, (rel_alias, fault)


@pytest.mark.parametrize("link_target", ["generated-db", "ownership-marker"])
def test_manifest_publish_guard_refuses_collision_that_appears_after_prevalidation(tmp_path, monkeypatch, link_target):
    # A hard link at the destination does not exist during the up-front validation (so the run
    # legitimately proceeds and regenerates the fixtures) but is planted right before the
    # manifest is published. The pre-publish guard must re-run the destination checks and raise
    # before _atomic_write_json replaces the protected inode with JSON.
    gen = _load_module("gen_prepublish_guard", GENERATOR_SCRIPT)
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=210)
    g_db = out_dir / EXPECTED_RELATIVE_PATHS["G"]
    marker_path = out_dir / OWNERSHIP_MARKER_NAME
    dest = tmp_path / "late-hardlink.json"
    real_write_marker = gen._write_ownership_marker

    def plant_hardlink_after_generation(out, roles_entries, seed):
        written = real_write_marker(out, roles_entries, seed)
        os.link(g_db if link_target == "generated-db" else written, dest)
        return written

    monkeypatch.setattr(gen, "_write_ownership_marker", plant_hardlink_after_generation)
    with pytest.raises(PermissionError) as excinfo:
        gen.generate_fixtures(out_dir, seed=211, roles=["G"], clean_output=True, json_manifest=dest)
    err = str(excinfo.value)
    assert err.startswith("refusing --json-manifest: ") and "after the fixtures were generated" in err
    assert ("role G database" if link_target == "generated-db" else "ownership marker") in err
    assert "the JSON manifest was not written" in err
    assert "nothing was generated or deleted" not in err  # would be a lie at this point
    protected = g_db if link_target == "generated-db" else marker_path
    assert os.path.samefile(dest, protected) and dest.stat().st_nlink >= 2  # nothing unlinked/replaced
    marker = _read_marker(out_dir)
    assert g_db.read_bytes()[:16] == b"SQLite format 3\x00" and _sha256(g_db) == marker["roles"]["G"]["sha256"]
    assert "databases" not in marker and marker["generator"] == gen.OWNERSHIP_GENERATOR  # marker is not the manifest
    assert not [p for p in tmp_path.rglob("*.tmp")]  # no temp file left behind


# ---------------------------------------------------------------------------
# Round 5 P2-01: a prospective --json-manifest path must not conflict with the protected fixture
# layout as a file/directory prefix in EITHER direction (requested or unrequested roles), while
# ordinary sibling destinations stay allowed.
# ---------------------------------------------------------------------------

PREFIX_CONFLICT_DESTINATIONS = {
    # The destination itself occupies a path a fixture needs as a directory.
    "fixture-dir-global": ("global", "must remain a directory"),
    "fixture-dir-repo-libra": ("repo/.libra", "must remain a directory"),
    # The destination requires a protected fixture file / sidecar / marker to become a directory.
    "db-descendant": ("global/config.db/report.json", "to become a directory"),
    "sidecar-descendant": ("global/config.db-wal/sub.json", "to become a directory"),
    "unrequested-db-descendant": ("system/config.db/sub.json", "to become a directory"),
    "marker-descendant": (f"{OWNERSHIP_MARKER_NAME}/manifest.json", "to become a directory"),
}

ALLOWED_SIBLING_DESTINATIONS = [
    "manifest.json",              # sibling of the ownership marker / role directories
    "global/manifest.json",       # sibling of the role G database inside its fixture directory
    "global/config.db.tmp",       # similarly named file, not a prefix conflict
    "repo/.libra/notes.json",     # inside a fixture directory, collides with nothing protected
]


@pytest.mark.parametrize("case", sorted(PREFIX_CONFLICT_DESTINATIONS))
def test_json_manifest_refuses_file_directory_prefix_conflicts(tmp_path, case):
    rel, needle = PREFIX_CONFLICT_DESTINATIONS[case]
    # The reported scenario: an R-only run against an absent output tree, where the manifest would
    # create a regular file where role G needs a directory (or directories where its database and
    # sidecar must reside). Nothing may be created at all.
    out_dir = tmp_path / "fresh"
    dest = out_dir / rel
    before = _snapshot_files(tmp_path)
    proc = _run_generator(out_dir, "--roles", "R", seed=301, manifest=dest)
    _refusing_manifest(proc, str(dest), "nothing was generated or deleted", needle)
    assert not out_dir.exists(), "a prefix conflict must be refused before --output-dir is created"
    assert _snapshot_files(tmp_path) == before

    # Same destinations against a fully generated tree (both --clean and non-clean runs).
    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=302)
    marker = _read_marker(out_dir)
    dest = out_dir / rel
    before = _snapshot_files(tmp_path)
    for extra in ([], ["--clean"]):
        proc = _run_generator(out_dir, *extra, "--roles", "R", seed=303, manifest=dest)
        _refusing_manifest(proc, str(dest), "nothing was generated or deleted")
        assert _snapshot_files(tmp_path) == before
    for role, relpath in EXPECTED_RELATIVE_PATHS.items():
        assert _sha256(out_dir / relpath) == marker["roles"][role]["sha256"]
    assert _read_marker(out_dir) == marker


def test_json_manifest_prefix_conflict_is_case_folded_and_component_wise(tmp_path):
    # Unit level: no file on disk at all, so the check must hold on a case-sensitive filesystem too,
    # and a merely similarly named sibling must never be mistaken for a prefix conflict.
    gen = _load_module("gen_prefix_conflict_unit", GENERATOR_SCRIPT)
    absent_out = (tmp_path / "not-created-yet").resolve()
    for rel in ("GLOBAL", "GLOBAL/Config.Db/report.json", "Global/config.db-WAL/sub.json", "REPO/.Libra"):
        fault = gen._json_manifest_destination_fault(absent_out / rel, absent_out)
        assert fault is not None, rel
        assert "directory" in str(fault), (rel, fault)
    for rel in ALLOWED_SIBLING_DESTINATIONS:
        assert gen._json_manifest_destination_fault(absent_out / rel, absent_out) is None, rel


@pytest.mark.parametrize("rel", ALLOWED_SIBLING_DESTINATIONS)
def test_json_manifest_allows_ordinary_sibling_destinations(tmp_path, rel):
    out_dir = _generate_all_roles_for_manifest_tests(tmp_path, seed=304)
    dest = out_dir / rel
    proc = _run_generator(out_dir, "--roles", "G", "--clean", seed=305, manifest=dest)
    assert proc.returncode == 0, proc.stderr
    written = json.loads(dest.read_text(encoding="utf-8"))
    assert written["roles_generated"] == ["G"] and written["seed"] == 305
    assert Path(written["json_manifest"]) == dest.absolute()
    assert dest.is_file() and not dest.is_symlink()
    marker = _read_marker(out_dir)
    assert sorted(marker["roles"]) == sorted(ALL_ROLES)
    for role, relpath in EXPECTED_RELATIVE_PATHS.items():
        assert _sha256(out_dir / relpath) == marker["roles"][role]["sha256"]
        assert (out_dir / relpath).is_file()
    assert (out_dir / "global" / "config.db").read_bytes()[:16] == b"SQLite format 3\x00"


def test_json_manifest_allows_sibling_inside_unrequested_role_directory(tmp_path):
    # R-only run into an absent tree: writing a manifest *inside* the directory role G needs is
    # still fine — it only ever creates a directory where a directory is required.
    out_dir = tmp_path / "fresh"
    dest = out_dir / "global" / "manifest.json"
    proc = _run_generator(out_dir, "--roles", "R", seed=306, manifest=dest)
    assert proc.returncode == 0, proc.stderr
    assert dest.is_file() and json.loads(dest.read_text(encoding="utf-8"))["roles_generated"] == ["R"]
    assert (out_dir / "global").is_dir()
    assert (out_dir / EXPECTED_RELATIVE_PATHS["R"]).read_bytes()[:16] == b"SQLite format 3\x00"


def test_manifest_publish_guard_refuses_prefix_conflict_after_prevalidation(tmp_path, monkeypatch):
    # The prefix conflict must also be caught by the pre-publish guard, not only up front: the
    # destination was safe before generation (nothing existed), and the fixtures are built before
    # the manifest would be published.
    gen = _load_module("gen_prefix_guard", GENERATOR_SCRIPT)
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=310, extra=["--roles", "R"])
    dest = out_dir / "global" / "config.db" / "report.json"  # role G is not requested: still absent
    monkeypatch.setattr(gen, "_validate_json_manifest_destination", lambda raw, out: Path(raw).absolute())
    with pytest.raises(PermissionError) as excinfo:
        gen.generate_fixtures(out_dir, seed=311, roles=["R"], clean_output=True, json_manifest=dest)
    err = str(excinfo.value)
    assert err.startswith("refusing --json-manifest: ") and "after the fixtures were generated" in err
    assert "to become a directory" in err and "the JSON manifest was not written" in err
    assert "nothing was generated or deleted" not in err  # would be a lie at this point
    assert not dest.exists() and not (out_dir / "global").exists()
    assert (out_dir / EXPECTED_RELATIVE_PATHS["R"]).read_bytes()[:16] == b"SQLite format 3\x00"
    assert not [p for p in tmp_path.rglob("*.tmp")]  # no temp file left behind


def test_manifest_publish_guard_refuses_directory_occupancy_after_prevalidation(tmp_path, monkeypatch):
    gen = _load_module("gen_prefix_guard_dir", GENERATOR_SCRIPT)
    out_dir = tmp_path / "fixtures"
    dest = out_dir / "global"  # role G is not requested: the directory does not exist yet
    monkeypatch.setattr(gen, "_validate_json_manifest_destination", lambda raw, out: Path(raw).absolute())
    with pytest.raises(PermissionError) as excinfo:
        gen.generate_fixtures(out_dir, seed=312, roles=["R"], json_manifest=dest)
    err = str(excinfo.value)
    assert err.startswith("refusing --json-manifest: ") and "after the fixtures were generated" in err
    assert "must remain a directory" in err and "the JSON manifest was not written" in err
    assert not dest.exists(), "the guard must not leave a regular file where role G needs a directory"
    assert (out_dir / EXPECTED_RELATIVE_PATHS["R"]).read_bytes()[:16] == b"SQLite format 3\x00"
    assert not [p for p in tmp_path.rglob("*.tmp")]


# ---------------------------------------------------------------------------
# Round 5 P2-02: a failing unlink() during --clean must report the same partial-cleanup state and
# recovery guidance as a re-verification abort, and must not claim the failed role was removed.
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("fail_role", ["G", "S"])
def test_clean_unlink_failure_reports_partial_cleanup_state(tmp_path, monkeypatch, fail_role):
    gen = _load_module("gen_unlink_failure", GENERATOR_SCRIPT)
    out_dir = tmp_path / "fixtures"
    _run_cli(out_dir, seed=320, extra=["--roles", "G,S"])
    g_db, s_db = (out_dir / EXPECTED_RELATIVE_PATHS[r] for r in ("G", "S"))
    original = {"G": g_db.read_bytes(), "S": s_db.read_bytes()}
    marker_bytes = (out_dir / OWNERSHIP_MARKER_NAME).read_bytes()
    target = g_db if fail_role == "G" else s_db
    other = s_db if fail_role == "G" else g_db
    real_unlink = Path.unlink

    def failing_unlink(self, *args, **kwargs):
        if os.path.realpath(str(self)) == os.path.realpath(str(target)):
            raise PermissionError(1, "Operation not permitted", str(self))
        return real_unlink(self, *args, **kwargs)

    monkeypatch.setattr(Path, "unlink", failing_unlink)
    with pytest.raises(PermissionError) as excinfo:
        gen.generate_fixtures(out_dir, seed=321, roles=["G", "S"], clean_output=True)
    err = str(excinfo.value)

    assert "refusing --clean" in err and "could not be unlinked" in err and "was not removed" in err
    assert str(target) in err and f"role {fail_role}" in err
    assert "generation was aborted" in err and "no database was regenerated" in err
    assert "re-run with --clean to regenerate every requested role" in err  # recovery guidance
    assert "will be regenerated" not in err
    # The failed role is never claimed as removed: it is recorded only after a successful unlink.
    assert target.exists() and target.read_bytes() == original[fail_role]
    if fail_role == "S":
        assert not g_db.exists()  # G was verified and unlinked before S failed
        assert "1 earlier verified database(s) were already removed" in err
        assert f"role G ({g_db})" in err
        assert "role S" not in err.split("already removed")[1].split("—")[0]
        assert "nothing was deleted" not in err
    else:
        assert s_db.exists() and s_db.read_bytes() == original["S"]
        assert "nothing was deleted" in err and "already removed" not in err
    assert other.exists() is (fail_role == "G")
    # Nothing was regenerated and the ownership marker was not rewritten.
    assert (out_dir / OWNERSHIP_MARKER_NAME).read_bytes() == marker_bytes
    assert not [p for p in out_dir.rglob("*.tmp")]


def test_sqr29_check_self_test_passes(tmp_path):
    proc = subprocess.run(
        [sys.executable, str(SQR29_SCRIPT), "--self-test"],
        env=_clean_env(tmp_path / "nonexistent-home"),
        cwd=str(REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert proc.returncode == 0, f"self-test failed:\n{proc.stdout}\n{proc.stderr}"
    assert "PASS" in proc.stdout


def test_sqr29_evaluator_direct_cases():
    mod = _load_module("check_sqr29_invalid", SQR29_SCRIPT)
    # Accepts exact compile_error in stderr.
    ok, reasons = mod.evaluate_cargo_result(
        101, "", "error: redb-default requires storage-redb\nerror: could not compile `libra-core` (lib)\n"
    )
    assert ok, reasons
    # Rejects exit 0 even if message string is printed.
    ok, _ = mod.evaluate_cargo_result(0, "", "redb-default requires storage-redb")
    assert not ok
    # Rejects cargo pre-resolution failure (feature missing from Cargo.toml).
    ok, reasons = mod.evaluate_cargo_result(
        101, "", "error: none of the selected packages contains this feature: redb-default\n"
    )
    assert not ok and reasons
    # Rejects unrelated compile error without expected message.
    ok, _ = mod.evaluate_cargo_result(101, "", "error[E0432]: unresolved import `foo`\n")
    assert not ok
