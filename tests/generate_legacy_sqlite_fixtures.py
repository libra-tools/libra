#!/usr/bin/env python3
"""Generate deterministic, synthetic legacy SQLite fixtures for all five Libra store roles.

Roles produced under ``--output-dir``:
  R  ``<out>/repo/.libra/libra.db``            (Repository; includes MCP store tables)
  A  ``<out>/repo/.libra/private/capture.db``  (Capture catalog)
  G  ``<out>/global/config.db``               (Global configuration)
  S  ``<out>/system/config.db``               (System configuration)
  W  ``<out>/repo/.libra/config-worktree/config.db`` (Worktree configuration; physical GlobalConfig)

The generator executes the real repository SQL bootstrap and registered migration DDLs from
``sql/`` (following ``crates/libra-core/src/internal/db/migration.rs`` and
``crates/libra-core/src/internal/db/schema.rs``), then populates purely synthetic rows.
It never touches the host ``HOME``, global/system Libra configuration, or any path outside
``--output-dir`` (and the optional ``--json-manifest`` file).

Ownership marker (SQR-75 fixture safety, codex-3 P0-01):
  Every successful run atomically writes ``<out>/.sqr75-synthetic-fixtures.json`` recording the
generator name, the seed and, per role, the relative path, SHA-256 digest and size of the
  database it produced. ``--clean`` only ever unlinks the database for the *requested* roles
  whose exact relative path is listed in a valid marker and whose live digest, size and inode
  identity (``st_dev``/``st_ino``) still match; the identity is re-verified immediately before each
  unlink. Generated fixtures are clean checkpointed single-file databases, so any existing
  ``-wal``/``-shm``/``-journal`` sidecar (even next to an otherwise verified owned database) is
  refused: the marker records no sidecar ownership and no sidecar is ever deleted. Any existing
  target without a valid ownership entry fails closed and nothing is deleted. Symlinked output
  directories / intermediate components / targets (and any target that resolves outside
  ``--output-dir``) are rejected before anything is generated or cleaned. ``--json-manifest`` is
  validated before any cleanup or generation and must not name the output directory, the
  ownership marker, or any role database / sidecar path (requested or not), nor may it conflict
  with the fixture layout as a file/directory prefix in either direction (it may not occupy a
  path a fixture needs as a directory, nor require a fixture file to become a directory); it is
  written atomically. Entries for untouched roles are preserved when regenerating a subset with
  ``--roles``.
  """

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import re
import sqlite3
import stat
import sys
import tempfile
from typing import Any, Iterable, Sequence
import unicodedata

REPO_ROOT = Path(__file__).resolve().parents[1]

# Role identifiers from plan-20261227 / SQR-01 inventory (R, A, G, S, W).
ROLE_R = "R"
ROLE_A = "A"
ROLE_G = "G"
ROLE_S = "S"
ROLE_W = "W"
ALL_ROLES = (ROLE_R, ROLE_A, ROLE_G, ROLE_S, ROLE_W)

SCHEMA_VERSIONS_DDL = (
    "CREATE TABLE IF NOT EXISTS `schema_versions` (\n"
    "    `version` INTEGER PRIMARY KEY,\n"
    "    `name` TEXT NOT NULL,\n"
    "    `applied_at` TEXT NOT NULL\n"
    ");"
)
CONFIG_KV_SQL = (
    "CREATE TABLE IF NOT EXISTS `config_kv` (\n"
    "    `id` INTEGER PRIMARY KEY AUTOINCREMENT,\n"
    "    `key` TEXT NOT NULL,\n"
    "    `value` TEXT NOT NULL,\n"
    "    `encrypted` INTEGER NOT NULL DEFAULT 0\n"
    ");\n"
    "CREATE INDEX IF NOT EXISTS idx_config_kv_key ON config_kv(`key`);"
)
CONFIGURATION_LEDGER_DDL = """
CREATE TABLE IF NOT EXISTS configuration_schema_versions (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL
);
"""
CONFIGURATION_BARRIER_SQL = (
    "CREATE TABLE IF NOT EXISTS schema_versions "
    "(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)"
)

CONFIGURATION_BASE_VERSION = 2026090601
CONFIGURATION_BASE_NAME = "configuration_base"
CONFIGURATION_BARRIER_VERSION = (1 << 63) - 1  # i64::MAX = 9223372036854775807
CONFIGURATION_BARRIER_NAME = "configuration_legacy_reader_barrier"

CAPTURE_SCHEMA_VERSION = 2026111601
CAPTURE_SCHEMA_NAME = "capture_database"
CAPTURE_SQL_FILE = "2026111601_capture_database.sql"

# On-demand derived FTS5 virtual table DDL from crates/libra-ai/src/memory/fts.rs (DM-08).
FTS5_DDL = (
    "CREATE VIRTUAL TABLE IF NOT EXISTS `memory_episode_fts` USING fts5( "
    "title, body, paths_text, "
    "content='memory_episode_search_doc', content_rowid='rowid', "
    "tokenize='unicode61 remove_diacritics 2' )"
)
FTS5_REBUILD_SQL = "INSERT INTO `memory_episode_fts`(`memory_episode_fts`) VALUES('rebuild')"

# Bridge publication tables created dynamically by git_state_store.rs / publication.rs.
BRIDGE_PUBLICATION_DDL = """
CREATE TABLE IF NOT EXISTS agent_bridge_publication (
    operation_id TEXT PRIMARY KEY,
    commit_oid TEXT NOT NULL,
    phase TEXT NOT NULL DEFAULT 'published'
);
CREATE TABLE IF NOT EXISTS agent_bridge_index_publication (
    operation_id TEXT PRIMARY KEY,
    index_digest TEXT NOT NULL,
    phase TEXT NOT NULL DEFAULT 'prepared'
);
"""

MCP_STORE_TABLES = [
    "agent_mcp_session",
    "agent_mcp_operation",
    "agent_mcp_checkpoint",
    "agent_mcp_link",
    "agent_mcp_intent",
    "agent_mcp_usage",
    "agent_mcp_lease",
]
EXTERNAL_REFERENCE_TABLES = [
    "symbolic_ref",
    "symbolic_reference",
    "namespace_reference",
    "pseudo_reference",
    "generic_reference",
]
OMITTED_TABLES_UNDER_TEST = EXTERNAL_REFERENCE_TABLES[1:] + MCP_STORE_TABLES  # 11 tables

AGENT_KIND_SPECS = {
    2026101901: (
        "agent_kind_grok",
        "grok",
        "agent_session__gk_new",
        ["claude_code", "cursor", "codex", "gemini", "opencode", "copilot", "factory_ai", "grok"],
        ["claude_code", "cursor", "codex", "gemini", "opencode", "copilot", "factory_ai"],
    ),
    2026103001: (
        "agent_kind_hermes",
        "hermes",
        "agent_session__hm_new",
        [
            "claude_code", "cursor", "codex", "gemini", "opencode", "copilot", "factory_ai",
            "grok", "hermes",
        ],
        ["claude_code", "cursor", "codex", "gemini", "opencode", "copilot", "factory_ai", "grok"],
    ),
    2026103101: (
        "agent_kind_pi",
        "pi",
        "agent_session__pi_new",
        [
            "claude_code", "cursor", "codex", "gemini", "opencode", "copilot", "factory_ai",
            "grok", "hermes", "pi",
        ],
        [
            "claude_code", "cursor", "codex", "gemini", "opencode", "copilot", "factory_ai",
            "grok", "hermes",
        ],
    ),
}


# ---------------------------------------------------------------------------
# Migration registry extraction (mirrors repository_migrations() in migration.rs)
# ---------------------------------------------------------------------------

def _split_rust_vec_items(body: str) -> list[str]:
    items: list[str] = []
    cur: list[str] = []
    depth = 0
    in_str = False
    escaped = False
    for ch in body:
        if in_str:
            cur.append(ch)
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
            cur.append(ch)
            continue
        if ch in "({[":
            depth += 1
        elif ch in ")}]":
            depth -= 1
        if ch == "," and depth == 0:
            text = "".join(cur).strip()
            if text:
                items.append(text)
            cur = []
        else:
            cur.append(ch)
    tail = "".join(cur).strip()
    if tail:
        items.append(tail)
    return items


def repository_migration_registry(repo_root: Path = REPO_ROOT) -> list[tuple[int, str, str]]:
    """Return ordered (version, name, sql_filename) for the 80 Repository migrations.

    Parses ``repository_migrations()`` from
    ``crates/libra-core/src/internal/db/migration.rs`` so version numbers, receipt
    names and order match the production registry (including renamed file/version
    pairs such as 2026092701 -> 2026090701_ai_task_run_base_commit_ref.sql).
    """
    path = repo_root / "crates" / "libra-core" / "src" / "internal" / "db" / "migration.rs"
    text = path.read_text(encoding="utf-8")
    start = text.index("pub(crate) fn repository_migrations()")
    vec_start = text.index("vec![", start)
    bracket_depth = 1
    in_str = False
    escaped = False
    j = vec_start + 5
    while bracket_depth > 0:
        ch = text[j]
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]":
                bracket_depth -= 1
        j += 1
    raw_body = text[vec_start + 5 : j - 1]
    clean_body = re.sub(r"//[^\n]*", "", raw_body)
    consts = dict(re.findall(r"const\s+(\w+):\s*i64\s*=\s*(\d+)", text))
    # Constants defined in submodule or via `pub(super) const`:
    consts.setdefault("operation_v2_branch_convergence::VERSION", "2026090801")
    conv_path = (
        repo_root
        / "crates"
        / "libra-core"
        / "src"
        / "internal"
        / "db"
        / "migration"
        / "operation_v2_branch_convergence.rs"
    )
    if conv_path.exists():
        conv_text = conv_path.read_text(encoding="utf-8")
        m_ver = re.search(r"const\s+VERSION:\s*i64\s*=\s*(\d+)", conv_text)
        if m_ver:
            consts["operation_v2_branch_convergence::VERSION"] = m_ver.group(1)
    for name, val in re.findall(r"const\s+(\w+):\s*i64\s*=\s*(\d+)", text):
        consts[name] = val

    migrations: list[tuple[int, str, str]] = []
    for item in _split_rust_vec_items(clean_body):
        m = re.search(
            r'(?:sql_migration\(\s*|version:\s*)([A-Za-z0-9_:]+|\d+)\s*,\s*(?:name:\s*)?"([^"]+)"',
            item,
        )
        f = re.search(r'/sql/migrations/([^"]+\.sql)"', item)
        if not m or not f:
            raise RuntimeError(f"unrecognized repository migration entry: {item[:160]!r}")
        raw_ver = m.group(1)
        version = int(consts.get(raw_ver, raw_ver))
        migrations.append((version, m.group(2), f.group(1)))
    versions = [v for v, _, _ in migrations]
    if versions != sorted(versions) or len(set(versions)) != len(versions):
        raise RuntimeError("repository migration versions must be strictly increasing")
    return migrations


# ---------------------------------------------------------------------------
# Helpers for the faithful Rust DDL runner equivalents
# ---------------------------------------------------------------------------

def _quote_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def _closing_paren(sql: str, open_idx: int) -> int | None:
    depth = 0
    for idx in range(open_idx, len(sql)):
        if sql[idx] == "(":
            depth += 1
        elif sql[idx] == ")":
            depth -= 1
            if depth == 0:
                return idx
    return None


def _agent_kind_list_span(sql: str) -> tuple[int, int]:
    lower = sql.lower()
    is_ident = lambda b: b is not None and (chr(b).isalnum() and chr(b).isascii() or chr(b) == "_")
    raw = lower.encode("utf-8")
    mentions: list[int] = []
    pos = 0
    while True:
        at = lower.find("agent_kind", pos)
        if at < 0:
            break
        before = raw[at - 1] if at > 0 else None
        after = raw[at + len("agent_kind")] if at + len("agent_kind") < len(raw) else None
        if not is_ident(before) and not is_ident(after):
            mentions.append(at)
        pos = at + 1
    if len(mentions) != 2:
        raise RuntimeError("agent_session CHECK has unexpected agent_kind mention count")
    operand = mentions[1]
    check_at = lower.rfind("check", 0, operand)
    if check_at < 0:
        raise RuntimeError("agent_session CHECK keyword missing")
    check_open = lower.index("(", check_at + 5)
    check_close = _closing_paren(sql, check_open)
    if check_close is None:
        raise RuntimeError("unclosed CHECK parenthesis")
    after_operand = lower[operand + len("agent_kind") :].lstrip("`\"[] \t\r\n")
    if not after_operand.startswith("in"):
        raise RuntimeError("agent_kind CHECK operand not followed by IN")
    after_in = after_operand[2:].lstrip()
    open_idx = len(lower) - len(after_in)
    close_idx = _closing_paren(sql, open_idx)
    if close_idx is None or close_idx >= check_close:
        raise RuntimeError("unclosed IN list in agent_kind CHECK")
    return open_idx, close_idx


def _rename_create_table(sql: str, new_name: str) -> str:
    lower = sql.lower()
    create = lower.index("create table") + len("create table")
    after = create
    while after < len(sql) and sql[after].isspace():
        after += 1
    name_start = after
    rest = sql[name_start:]
    if rest[0] in "`\"":
        quote = rest[0]
        name_end = name_start + 2 + rest[1:].index(quote)
    elif rest[0] == "[":
        name_end = name_start + 2 + rest[1:].index("]")
    else:
        end_rel = re.search(r"[\s(]", rest)
        if not end_rel:
            raise RuntimeError("CREATE TABLE name has no terminator")
        name_end = name_start + end_rel.start()
    return sql[:name_start] + "`" + new_name + "`" + sql[name_end:]


def _names_schema_object(sql: str, name: str) -> bool:
    low = sql.lower()
    for form in (name.lower(), name.lower().replace('"', '""')):
        pos = 0
        while True:
            at = low.find(form, pos)
            if at < 0:
                break
            before = low[at - 1] if at > 0 else ""
            after = low[at + len(form)] if at + len(form) < len(low) else ""
            if not (before.isalnum() or before == "_") and not (after.isalnum() or after == "_"):
                return True
            pos = at + 1
    return False


def _agent_session_dependents(conn: sqlite3.Connection) -> list[tuple[str, str, str]]:
    rows = conn.execute(
        "SELECT type, name, tbl_name, sql FROM sqlite_master "
        "WHERE sql IS NOT NULL AND name != 'agent_session' "
        "AND type IN ('index', 'trigger', 'view') ORDER BY type, name"
    ).fetchall()
    objects = [(r[0], r[1], r[2], r[3]) for r in rows]
    names = ["agent_session"]
    dependents: list[tuple[str, str, str]] = []
    while True:
        found = [
            (o[0], o[1], o[3])
            for o in objects
            if o[0] == "view"
            and all(o[1] != d[1] for d in dependents)
            and any(_names_schema_object(o[3], n) for n in names)
        ]
        if not found:
            break
        names.extend(d[1] for d in found)
        dependents.extend(found)
    for o in objects:
        kind, name, table, sql = o
        on_dependent = any(n.lower() == table.lower() for n in names)
        wanted = (kind == "index" and table.lower() == "agent_session") or (
            kind == "trigger"
            and (on_dependent or any(_names_schema_object(sql, n) for n in names))
        )
        if wanted:
            dependents.append((kind, name, sql))
    return dependents


def _apply_agent_kind_check_rebuild(
    conn: sqlite3.Connection,
    spec: tuple[str, str, str, list[str], list[str]],
    applied_at: str,
) -> None:
    """Mirror apply_agent_kind_check_dedicated (ADR-CAP-CHECK) for `expand=True`."""
    receipt_name, _marker, staging, with_values, without_values = spec
    row = conn.execute(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='agent_session'"
    ).fetchone()
    if not row:
        raise RuntimeError("agent_session missing before agent_kind CHECK rebuild")
    create_sql = row[0]
    open_idx, close_idx = _agent_kind_list_span(create_sql)
    # Claim-first receipt on a dedicated connection (foreign_keys OFF).
    conn.commit()
    conn.execute("PRAGMA foreign_keys=OFF")
    conn.execute("BEGIN")
    conn.execute(
        "INSERT OR IGNORE INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
        (_version_for_receipt_name(receipt_name), receipt_name, applied_at),
    )
    list_sql = ", ".join(f"'{v}'" for v in with_values)
    rewritten = create_sql[: open_idx + 1] + list_sql + create_sql[close_idx:]
    staging_ddl = _rename_create_table(rewritten, staging)
    dependents = _agent_session_dependents(conn)
    conn.execute(staging_ddl)
    cols = [r[1] for r in conn.execute("PRAGMA table_info(agent_session)").fetchall()]
    col_list = ", ".join(f"`{c}`" for c in cols)
    conn.execute(f"INSERT INTO `{staging}` ({col_list}) SELECT {col_list} FROM `agent_session`")
    for kind, name, _sql in dependents:
        if kind == "trigger":
            conn.execute(f"DROP TRIGGER {_quote_ident(name)}")
    for kind, name, _sql in reversed(dependents):
        if kind == "view":
            conn.execute(f"DROP VIEW {_quote_ident(name)}")
    conn.execute("DROP TABLE `agent_session`")
    conn.execute(f"ALTER TABLE `{staging}` RENAME TO `agent_session`")
    for want_kind in ("index", "view", "trigger"):
        for kind, _name, sql in dependents:
            if kind == want_kind:
                conn.execute(sql)
    conn.commit()
    conn.execute("PRAGMA foreign_keys=ON")
    fk = conn.execute("PRAGMA foreign_key_check").fetchall()
    integ = conn.execute("PRAGMA integrity_check").fetchone()[0]
    if fk or integ != "ok":
        raise RuntimeError(f"agent_kind rebuild verification failed: fk={fk[:3]} integrity={integ}")


def _version_for_receipt_name(receipt_name: str) -> int:
    for version, (name, *_rest) in AGENT_KIND_SPECS.items():
        if name == receipt_name:
            return version
    raise KeyError(receipt_name)


def _add_column_if_missing(conn: sqlite3.Connection, table: str, column: str, ddl: str) -> None:
    cols = [r[1] for r in conn.execute(f"PRAGMA table_info({_quote_ident(table)})").fetchall()]
    if cols and column not in cols:
        conn.execute(ddl)


def _apply_compat_before_migration(conn: sqlite3.Connection, version: int, name: str) -> None:
    """Mirror apply_migration_compatibility() for non-special-case versions."""
    if version == 2026092701 and name == "ai_task_run_base_commit_ref":
        _add_column_if_missing(
            conn,
            "ai_index_task_run",
            "base_commit_ref",
            "ALTER TABLE `ai_index_task_run` ADD COLUMN `base_commit_ref` TEXT",
        )
        return
    if version == 2026071407 and name == "agent_subagent_replication":
        for table, col, ddl in [
            ("agent_session", "sync_revision", "ALTER TABLE `agent_session` ADD COLUMN `sync_revision` INTEGER NOT NULL DEFAULT 1"),
            ("agent_checkpoint", "sync_revision", "ALTER TABLE `agent_checkpoint` ADD COLUMN `sync_revision` INTEGER NOT NULL DEFAULT 1"),
            ("agent_subagent_content_claim", "revision_cursor", "ALTER TABLE `agent_subagent_content_claim` ADD COLUMN `revision_cursor` INTEGER NOT NULL DEFAULT 0"),
            ("agent_subagent_content_claim", "sync_revision", "ALTER TABLE `agent_subagent_content_claim` ADD COLUMN `sync_revision` INTEGER NOT NULL DEFAULT 1"),
            ("agent_subagent_link", "sync_revision", "ALTER TABLE `agent_subagent_link` ADD COLUMN `sync_revision` INTEGER NOT NULL DEFAULT 1"),
        ]:
            _add_column_if_missing(conn, table, col, ddl)
        conn.execute(
            "UPDATE `agent_subagent_content_claim` SET `revision_cursor` = `current_revision` "
            "WHERE `revision_cursor` < `current_revision`"
        )


def _legacy_operation_namespace_ddl() -> str:
    return """CREATE TABLE IF NOT EXISTS legacy_operation (
     op_id TEXT PRIMARY KEY, repo_id TEXT NOT NULL, view_id TEXT NOT NULL,
     command_name TEXT NOT NULL, description TEXT NOT NULL, actor TEXT NOT NULL,
     args_digest TEXT, start_ts INTEGER NOT NULL, end_ts INTEGER, status TEXT NOT NULL,
     worktree_id TEXT NOT NULL DEFAULT '', scope_provenance TEXT NOT NULL DEFAULT 'unknown',
     restorable INTEGER NOT NULL DEFAULT 1, control_slot TEXT, claim_owner TEXT,
     scope_kind TEXT NOT NULL DEFAULT 'unknown');
     CREATE INDEX IF NOT EXISTS idx_legacy_operation_repo_order
       ON legacy_operation(repo_id, end_ts DESC, start_ts DESC, op_id DESC);
     CREATE INDEX IF NOT EXISTS idx_legacy_operation_dedup_scope
       ON legacy_operation(repo_id, worktree_id, command_name, args_digest, status, end_ts);
     CREATE UNIQUE INDEX IF NOT EXISTS idx_legacy_operation_control_slot
       ON legacy_operation(repo_id, worktree_id)
       WHERE status = 'running' AND control_slot IS NOT NULL;
     CREATE TRIGGER IF NOT EXISTS legacy_operation_scope_provenance_domain_insert
       BEFORE INSERT ON legacy_operation
       FOR EACH ROW WHEN NEW.scope_provenance NOT IN ('declared', 'unknown')
       BEGIN
         SELECT RAISE(ABORT, 'legacy_operation.scope_provenance must be either declared or unknown');
       END;
     CREATE TRIGGER IF NOT EXISTS legacy_operation_scope_provenance_domain_update
       BEFORE UPDATE OF scope_provenance ON legacy_operation
       FOR EACH ROW WHEN NEW.scope_provenance NOT IN ('declared', 'unknown')
       BEGIN
         SELECT RAISE(ABORT, 'legacy_operation.scope_provenance must be either declared or unknown');
       END;
     CREATE TRIGGER IF NOT EXISTS legacy_operation_scope_kind_domain_insert
       BEFORE INSERT ON legacy_operation
       FOR EACH ROW WHEN NEW.scope_kind NOT IN ('main', 'linked', 'repository', 'unknown')
       BEGIN
         SELECT RAISE(ABORT, 'legacy_operation.scope_kind must be main, linked, repository or unknown');
       END;
     CREATE TRIGGER IF NOT EXISTS legacy_operation_scope_kind_domain_update
       BEFORE UPDATE OF scope_kind ON legacy_operation
       FOR EACH ROW WHEN NEW.scope_kind NOT IN ('main', 'linked', 'repository', 'unknown')
       BEGIN
         SELECT RAISE(ABORT, 'legacy_operation.scope_kind must be main, linked, repository or unknown');
       END;
     CREATE TABLE IF NOT EXISTS legacy_operation_parent (
       op_id TEXT NOT NULL, parent_op_id TEXT NOT NULL,
       PRIMARY KEY (op_id, parent_op_id));
     CREATE INDEX IF NOT EXISTS idx_legacy_operation_parent_parent
       ON legacy_operation_parent(parent_op_id, op_id);
     CREATE TABLE IF NOT EXISTS legacy_operation_view (
       view_id TEXT PRIMARY KEY, repo_id TEXT NOT NULL, head_kind TEXT NOT NULL,
       head_target TEXT NOT NULL, created_at INTEGER NOT NULL);
     CREATE INDEX IF NOT EXISTS idx_legacy_operation_view_repo_created
       ON legacy_operation_view(repo_id, created_at DESC);
     CREATE TABLE IF NOT EXISTS legacy_operation_view_ref (
       view_id TEXT NOT NULL, ref_kind TEXT NOT NULL, ref_name TEXT NOT NULL,
       ref_remote TEXT NOT NULL, target_oid TEXT NOT NULL,
       PRIMARY KEY (view_id, ref_kind, ref_name, ref_remote));
     CREATE TABLE IF NOT EXISTS legacy_operation_view_workspace (
       view_id TEXT NOT NULL, pointer_kind TEXT NOT NULL, pointer_value TEXT NOT NULL,
       PRIMARY KEY (view_id, pointer_kind));"""


def _copy_legacy_table(conn: sqlite3.Connection, source: str, target: str, ddl: str, insert_sql: str) -> None:
    if not _table_exists(conn, source):
        return
    conn.executescript(f"DROP TABLE IF EXISTS {target}__staging; {ddl}")
    conn.executescript(insert_sql)
    conn.executescript(f"DROP TABLE {source}; ALTER TABLE {target}__staging RENAME TO {target};")


def _table_exists(conn: sqlite3.Connection, table: str) -> bool:
    return (
        conn.execute(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", (table,)
        ).fetchone()
        is not None
    )


def _apply_operation_v2(conn: sqlite3.Connection, canonical_sql: str) -> None:
    """Mirror apply_operation_v2_migration() + legacy_operation_namespace_ddl() + canonical_sql."""
    cols = [r[1] for r in conn.execute("PRAGMA table_info(operation)").fetchall()] if _table_exists(conn, "operation") else []
    is_v1 = "view_id" in cols
    if is_v1:
        conn.executescript(
            """CREATE TABLE legacy_operation__staging (
             op_id TEXT PRIMARY KEY, repo_id TEXT NOT NULL, view_id TEXT NOT NULL,
             command_name TEXT NOT NULL, description TEXT NOT NULL, actor TEXT NOT NULL,
             args_digest TEXT, start_ts INTEGER NOT NULL, end_ts INTEGER, status TEXT NOT NULL,
             worktree_id TEXT NOT NULL DEFAULT '', scope_provenance TEXT NOT NULL DEFAULT 'unknown',
             restorable INTEGER NOT NULL DEFAULT 1, control_slot TEXT, claim_owner TEXT,
             scope_kind TEXT NOT NULL DEFAULT 'unknown');"""
        )
        def expr(c: str, fallback: str) -> str:
            return c if c in cols else fallback
        empty_str = "''"
        insert_sql = (
            "INSERT INTO legacy_operation__staging (op_id, repo_id, view_id, command_name, "
            "description, actor, args_digest, start_ts, end_ts, status, worktree_id, "
            "scope_provenance, restorable, control_slot, claim_owner, scope_kind) "
            f"SELECT {expr('op_id', empty_str)}, {expr('repo_id', empty_str)}, {expr('view_id', empty_str)}, "
            f"{expr('command_name', empty_str)}, {expr('description', empty_str)}, {expr('actor', empty_str)}, "
            f"{expr('args_digest', 'NULL')}, {expr('start_ts', '0')}, {expr('end_ts', 'NULL')}, "
            f"{expr('status', empty_str)}, COALESCE({expr('worktree_id', 'NULL')}, ''), "
            f"COALESCE({expr('scope_provenance', 'NULL')}, 'unknown'), "
            f"COALESCE({expr('restorable', 'NULL')}, 1), {expr('control_slot', 'NULL')}, "
            f"{expr('claim_owner', 'NULL')}, COALESCE({expr('scope_kind', 'NULL')}, 'unknown') "
            "FROM operation"
        )
        conn.executescript(insert_sql)
        conn.executescript(
            "DROP TABLE operation; ALTER TABLE legacy_operation__staging RENAME TO legacy_operation;"
        )
    if _table_exists(conn, "operation_parent"):
        parent_cols = [r[1] for r in conn.execute("PRAGMA table_info(operation_parent)").fetchall()]
        if "ordinal" not in parent_cols:
            _copy_legacy_table(
                conn,
                "operation_parent",
                "legacy_operation_parent",
                "CREATE TABLE legacy_operation_parent__staging (op_id TEXT NOT NULL, parent_op_id TEXT NOT NULL, PRIMARY KEY (op_id, parent_op_id));",
                "INSERT INTO legacy_operation_parent__staging (op_id, parent_op_id) SELECT op_id, parent_op_id FROM operation_parent;",
            )
    _copy_legacy_table(
        conn,
        "operation_view",
        "legacy_operation_view",
        "CREATE TABLE legacy_operation_view__staging (view_id TEXT PRIMARY KEY, repo_id TEXT NOT NULL, head_kind TEXT NOT NULL, head_target TEXT NOT NULL, created_at INTEGER NOT NULL);",
        "INSERT INTO legacy_operation_view__staging (view_id, repo_id, head_kind, head_target, created_at) SELECT view_id, repo_id, head_kind, head_target, created_at FROM operation_view;",
    )
    _copy_legacy_table(
        conn,
        "operation_view_ref",
        "legacy_operation_view_ref",
        "CREATE TABLE legacy_operation_view_ref__staging (view_id TEXT NOT NULL, ref_kind TEXT NOT NULL, ref_name TEXT NOT NULL, ref_remote TEXT NOT NULL, target_oid TEXT NOT NULL, PRIMARY KEY (view_id, ref_kind, ref_name, ref_remote));",
        "INSERT INTO legacy_operation_view_ref__staging (view_id, ref_kind, ref_name, ref_remote, target_oid) SELECT view_id, ref_kind, ref_name, ref_remote, target_oid FROM operation_view_ref;",
    )
    _copy_legacy_table(
        conn,
        "operation_view_workspace",
        "legacy_operation_view_workspace",
        "CREATE TABLE legacy_operation_view_workspace__staging (view_id TEXT NOT NULL, pointer_kind TEXT NOT NULL, pointer_value TEXT NOT NULL, PRIMARY KEY (view_id, pointer_kind));",
        "INSERT INTO legacy_operation_view_workspace__staging (view_id, pointer_kind, pointer_value) SELECT view_id, pointer_kind, pointer_value FROM operation_view_workspace;",
    )
    conn.executescript(_legacy_operation_namespace_ddl())
    conn.executescript(canonical_sql)


def _apply_convergence_0801(conn: sqlite3.Connection, barrier_sql: str, applied_at: str) -> None:
    receipt = conn.execute("SELECT name FROM schema_versions WHERE version = 2026090101").fetchone()
    if receipt is None:
        _apply_operation_v2(
            conn,
            (REPO_ROOT / "sql" / "migrations" / "2026090101_operation_v2.sql").read_text(encoding="utf-8"),
        )
        conn.execute(
            "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
            (2026090101, "operation_v2", applied_at),
        )
    conn.executescript(barrier_sql)


def _normalize_pre_scope_shapes(conn: sqlite3.Connection, current_version: int) -> None:
    """Mirror normalize_rebase_state_shape / normalize_bisect_state_shape in run_builtin_migrations."""
    if current_version < 2026072301:
        conn.executescript(
            """
            CREATE TABLE IF NOT EXISTS `rebase_state` (
                `id`           INTEGER PRIMARY KEY AUTOINCREMENT,
                `head_name`    TEXT NOT NULL,
                `onto`         TEXT NOT NULL,
                `orig_head`    TEXT NOT NULL,
                `current_head` TEXT NOT NULL,
                `todo`         TEXT NOT NULL,
                `todo_actions` TEXT NOT NULL DEFAULT '',
                `done`         TEXT NOT NULL,
                `stopped_sha`  TEXT,
                `autosquash`   INTEGER NOT NULL DEFAULT 0,
                `empty_mode`   TEXT NOT NULL DEFAULT 'keep'
            );
            """
        )
        for col, ddl in [
            ("autosquash", "ALTER TABLE `rebase_state` ADD COLUMN `autosquash` INTEGER NOT NULL DEFAULT 0"),
            ("todo_actions", "ALTER TABLE `rebase_state` ADD COLUMN `todo_actions` TEXT NOT NULL DEFAULT ''"),
            ("empty_mode", "ALTER TABLE `rebase_state` ADD COLUMN `empty_mode` TEXT NOT NULL DEFAULT 'keep'"),
        ]:
            _add_column_if_missing(conn, "rebase_state", col, ddl)
        conn.executescript(
            """
            CREATE TABLE IF NOT EXISTS `bisect_state` (
                `id`             INTEGER PRIMARY KEY AUTOINCREMENT,
                `orig_head`      TEXT NOT NULL,
                `orig_head_name` TEXT,
                `bad`            TEXT,
                `good`           TEXT NOT NULL,
                `current`        TEXT,
                `skipped`        TEXT,
                `steps`          INTEGER,
                `completed`      INTEGER NOT NULL DEFAULT 0,
                `first_parent`   INTEGER NOT NULL DEFAULT 0,
                `worktree_id`    TEXT NOT NULL DEFAULT ''
            );
            """
        )
        for col, ddl in [
            ("completed", "ALTER TABLE `bisect_state` ADD COLUMN `completed` INTEGER NOT NULL DEFAULT 0"),
            ("first_parent", "ALTER TABLE `bisect_state` ADD COLUMN `first_parent` INTEGER NOT NULL DEFAULT 0"),
            ("worktree_id", "ALTER TABLE `bisect_state` ADD COLUMN `worktree_id` TEXT NOT NULL DEFAULT ''"),
        ]:
            _add_column_if_missing(conn, "bisect_state", col, ddl)


def build_repository_schema(conn: sqlite3.Connection, repo_root: Path, applied_at: str) -> list[int]:
    """Bootstrap + all 80 Repository migrations in exact production order.

    ``applied_at`` is fixed (derived deterministically) for reproducible receipts;
    migration timestamps embedded in SQL (2026073101's datetime('now')) are normalized
    to ``applied_at`` afterwards so row contents are wall-clock independent.
    """
    conn.execute("PRAGMA foreign_keys=ON")
    conn.executescript(SCHEMA_VERSIONS_DDL)
    conn.executescript((repo_root / "sql" / "sqlite_20260309_init.sql").read_text(encoding="utf-8"))
    # Top-ups run before run_builtin_migrations in apply_database_schema_upgrades:
    conn.executescript(CONFIG_KV_SQL)
    conn.executescript(
        (repo_root / "sql" / "sqlite_20260415_ai_runtime_contract.sql").read_text(encoding="utf-8")
    )

    migrations = repository_migration_registry(repo_root)
    current = 0
    _normalize_pre_scope_shapes(conn, current)
    applied: list[int] = []
    for version, name, sql_file in migrations:
        if version == 2026090101:
            # Claim-first + operation v2 orchestration in one transaction.
            conn.execute("BEGIN")
            conn.execute(
                "INSERT OR IGNORE INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
                (version, name, applied_at),
            )
            _apply_operation_v2(conn, (repo_root / "sql" / "migrations" / sql_file).read_text(encoding="utf-8"))
            conn.commit()
            applied.append(version)
            continue
        if version == 2026090801:
            conn.execute("BEGIN")
            conn.execute(
                "INSERT OR IGNORE INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
                (version, name, applied_at),
            )
            _apply_convergence_0801(
                conn, (repo_root / "sql" / "migrations" / sql_file).read_text(encoding="utf-8"), applied_at
            )
            conn.commit()
            applied.append(version)
            continue
        if version in AGENT_KIND_SPECS:
            _apply_agent_kind_check_rebuild(conn, AGENT_KIND_SPECS[version], applied_at)
            applied.append(version)
            continue

        _apply_compat_before_migration(conn, version, name)
        sql_text = (repo_root / "sql" / "migrations" / sql_file).read_text(encoding="utf-8")
        # executescript commits any pending implicit transaction first; run outside explicit txn.
        conn.commit()
        conn.executescript(sql_text)
        conn.execute(
            "INSERT OR IGNORE INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
            (version, name, applied_at),
        )
        conn.commit()
        if version == 2026073101:
            # Normalize datetime('now') written by the migration itself so fixtures are wall-clock free.
            conn.execute(
                "UPDATE metadata_kv SET created_at=?, updated_at=? WHERE key='stash.reflog.generation'",
                (applied_at, applied_at),
            )
            conn.commit()
        applied.append(version)

    # Dynamic bridge publication tables (not in migration SQL) + on-demand FTS5 derived virtual table.
    conn.executescript(BRIDGE_PUBLICATION_DDL)
    conn.executescript(FTS5_DDL)
    conn.execute(FTS5_REBUILD_SQL)
    conn.commit()
    return applied


def build_capture_schema(conn: sqlite3.Connection, repo_root: Path, applied_at: str) -> None:
    """Create A (`capture.db`) schema from 2026111601_capture_database.sql and its receipt."""
    conn.execute("PRAGMA foreign_keys=ON")
    conn.executescript((repo_root / "sql" / "migrations" / CAPTURE_SQL_FILE).read_text(encoding="utf-8"))
    conn.execute(
        "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
        (CAPTURE_SCHEMA_VERSION, CAPTURE_SCHEMA_NAME, applied_at),
    )
    conn.commit()


def build_config_schema(conn: sqlite3.Connection, repo_root: Path, applied_at: str) -> None:
    """Create G, S, or W schema (physical DatabaseRole::GlobalConfig).

    Exact DDLs and receipts from crates/libra-core/src/internal/db/schema.rs and
    crates/libra-core/src/internal/db.rs:
      - bootstraps: `2026090601_legacy_config_table.sql` (`config`) + `CONFIG_KV_SQL` (`config_kv`)
      - ledger `configuration_schema_versions` with base row `(2026090601, 'configuration_base')`
      - legacy ledger `schema_versions` with the sole compatibility barrier row
        `(i64::MAX, 'configuration_legacy_reader_barrier')` written by `write_configuration_barrier`.
    """
    conn.execute("PRAGMA foreign_keys=ON")
    conn.executescript(CONFIGURATION_LEDGER_DDL)
    conn.executescript(CONFIG_KV_SQL)
    legacy_cfg_sql = (repo_root / "sql" / "migrations" / "2026090601_legacy_config_table.sql").read_text(encoding="utf-8")
    conn.executescript(legacy_cfg_sql)
    # Upgrade transaction in upgrade_configuration_transaction: INSERT receipt then DDL.
    conn.execute(
        "INSERT INTO configuration_schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
        (CONFIGURATION_BASE_VERSION, CONFIGURATION_BASE_NAME, applied_at),
    )
    # Sole barrier writer: db::write_configuration_barrier.
    conn.execute("UPDATE `config_kv` SET `id` = `id` WHERE 0")
    conn.executescript(CONFIGURATION_BARRIER_SQL)
    conn.execute(
        "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
        (CONFIGURATION_BARRIER_VERSION, CONFIGURATION_BARRIER_NAME, applied_at),
    )
    conn.commit()


# ---------------------------------------------------------------------------
# Synthetic data population
# ---------------------------------------------------------------------------

def _hex(rng: random.Random, n: int) -> str:
    return "".join(rng.choice("0123456789abcdef") for _ in range(n))


def _fixed_ts(rng: random.Random, base: int = 1766966400000) -> int:
    # Deterministic base 2025-12-29T00:00:00Z + bounded jitter from seeded RNG.
    return base + rng.randint(0, 1_000_000)


def populate_repository(conn: sqlite3.Connection, rng: random.Random, repo_id: str, include_legacy_symbolic_ref: bool) -> None:
    """Populate R with synthetic repository, AI, memory, bridge, MCP and reference rows.

    Covers all 11 previously omitted tables (4 reference-family + 7 agent_mcp_*),
    memory_* projection tables, memory_episode_fts FTS5 search rows, and sqlite_sequence.
    When ``include_legacy_symbolic_ref`` is True, non-empty legacy ``symbolic_ref``
    rows are also written to exercise fail-closed edge cases in SQLite export/migration.
    """
    conn.execute("PRAGMA foreign_keys=ON")
    t0 = _fixed_ts(rng)
    oids = [_hex(rng, 40) for _ in range(8)]
    commit_main, commit_tag, commit_remote = oids[0], oids[1], oids[2]

    def ex(sql: str, params: Sequence[Any]) -> None:
        conn.execute(sql, tuple(params))

    # Core config & config_kv (local scope inside R).
    ex("INSERT INTO config (configuration, name, key, value) VALUES (?,?,?,?)",
       ("core", None, "repositoryformatversion", "0"))
    ex("INSERT INTO config (configuration, name, key, value) VALUES (?,?,?,?)",
       ("core", None, "bare", "false"))
    ex("INSERT INTO config (configuration, name, key, value) VALUES (?,?,?,?)",
       ("remote", "origin", "url", "https://synthetic.invalid/repo.git"))
    for key, val in [
        ("core.repositoryformatversion", "0"),
        ("core.filemode", "true"),
        ("core.bare", "false"),
        ("core.logallrefupdates", "true"),
        ("core.objectformat", "sha1"),
        ("libra.repoid", repo_id),
        ("init.defaultbranch", "main"),
    ]:
        ex("INSERT INTO config_kv (key, value, encrypted) VALUES (?,?,0)", (key, val))

    # References (respecting SY-09 normalization and SY-14 canonical triggers).
    for name, kind, oid, remote, wt in [
        ("main", "Branch", commit_main, None, None),
        ("dev-synthetic", "Branch", commit_remote, None, None),
        ("v0.1.0-synth", "Tag", commit_tag, None, None),
        ("main", "Branch", commit_remote, "origin", None),
        ("HEAD", "Head", commit_main, None, None),
        ("origin", "Head", commit_remote, "origin", None),
    ]:
        ex('INSERT INTO reference (name, kind, `commit`, remote, worktree_id) VALUES (?,?,?,?,?)',
           (name, kind, oid, remote, wt))

    ex("INSERT INTO reflog (ref_name, old_oid, new_oid, committer_name, committer_email, timestamp, action, message, worktree_id) VALUES (?,?,?,?,?,?,?,?,?)",
       ("refs/heads/main", "0" * 40, commit_main, "Synthetic Committer", "synthetic@example.invalid", t0 // 1000, "commit (initial)", "synthetic initial commit", None))
    ex("INSERT INTO reflog (ref_name, old_oid, new_oid, committer_name, committer_email, timestamp, action, message, worktree_id) VALUES (?,?,?,?,?,?,?,?,?)",
       ("HEAD", commit_main, commit_tag, "Synthetic Committer", "synthetic@example.invalid", t0 // 1000 + 1, "checkout", "checkout moving from main to tag", None))

    ex("INSERT INTO notes (notes_ref, object, blob) VALUES (?,?,?)", ("refs/notes/commits", commit_main, oids[3]))
    for i, oid in enumerate(oids[:5]):
        ex("INSERT INTO object_index (o_id, o_type, o_size, repo_id, created_at, is_synced) VALUES (?,?,?,?,?,?)",
           (oid, ["commit", "tree", "blob"][i % 3], 128 + i * 17, repo_id, t0 // 1000 + i, i % 2))
    ex("INSERT INTO object_obliteration (oid, hash_kind, state, reason, actor, approval_source, requested_at, tombstone_written_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?)",
       (oids[5], "sha1", "obliterated", "synthetic fixture tombstone", "synthetic-operator", "sqr75-synthetic", "2026-12-29T00:00:00Z", "2026-12-29T00:00:01Z", "2026-12-29T00:00:01Z"))

    for ord_idx, oid in enumerate([commit_main, commit_tag], start=1):
        ex("INSERT INTO revision_ordinal (ref_name, ordinal, oid) VALUES (?,?,?)", ("refs/heads/main", ord_idx, oid))
    ex("INSERT INTO revision_ordinal_meta (ref_name, tip_oid, replace_sig, max_ordinal, built_at) VALUES (?,?,?,?,?)",
       ("refs/heads/main", commit_main, "", 2, "2026-12-29T00:00:00Z"))

    ex("INSERT INTO sequence_state (worktree_id, kind, head_name, head_orig, current_oid, todo, payload, updated_at) VALUES (?,?,?,?,?,?,?,?)",
       ("", "cherry-pick", "refs/heads/main", commit_main, commit_main, "pick " + oids[6][:7], '{"synthetic":true}', "2026-12-29T00:00:00Z"))
    ex("INSERT INTO rebase_state (worktree_id, head_name, onto, orig_head, current_head, todo, todo_actions, done, stopped_sha, autosquash, empty_mode) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
       ("", "refs/heads/main", commit_tag, commit_main, commit_main, "pick " + oids[7][:7], "", "pick " + commit_main[:7], None, 1, "drop"))
    ex("INSERT INTO bisect_state (worktree_id, orig_head, orig_head_name, bad, good, current, skipped, steps, completed, first_parent) VALUES (?,?,?,?,?,?,?,?,?,?)",
       ("", commit_main, "main", commit_remote, commit_main, oids[3], "[]", 2, 0, 0))
    ex("INSERT INTO worktree_lifecycle (worktree_id, state, path, reason, created_at, updated_at) VALUES (?,?,?,?,?,?)",
       ("wt-detached-synth-1", "detached_from_registry", "synthetic-worktrees/detached-1", "synthetic fixture", t0, t0))
    ex("INSERT INTO worktree_intent_journal (op, worktree_id, payload, stage, created_at) VALUES (?,?,?,?,?)",
       ("add", "wt-pending-synth-2", '{"path":"synthetic-worktrees/pending-2"}', "prepared", t0))
    ex("INSERT INTO workspace_record (workspace_id, repo_id, kind, worktree_id, path, owner_kind, owner_id, base_commit, branch, state, lease_owner, lease_fence, lease_expires_at, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("ws-synth-0001", repo_id, "linked", "wt-pending-synth-2", "synthetic-worktrees/pending-2", "agent", "synth-agent", commit_main, "main", "active", "synth-agent", 1, t0 + 60000, t0, t0))

    # Operation v2 + change lineage (scope_provenance must be 'declared' or 'unknown', scope_kind in domain).
    ops = [
        ("op-synth-001", "commit", "synthetic commit", commit_main, commit_tag, t0),
        ("op-synth-002", "branch", "synthetic branch create", commit_tag, commit_remote, t0 + 10),
    ]
    for op_id, cmd, desc, pre, post, ots in ops:
        ex("INSERT INTO operation (op_id, repo_id, format_version, kind, status, command_name, description, actor, worktree_id, scope_kind, pre_view_oid, post_view_oid, start_ts, end_ts, restorable, control_slot, claim_owner, scope_provenance) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
           (op_id, repo_id, 2, "command", "success", cmd, desc, "synthetic-user", "", "main", pre, post, ots, ots + 5, 1, None, None, "declared"))
        ex("INSERT INTO operation_head (repo_id, scope_key, op_id, generation) VALUES (?,?,?,?)",
           (repo_id, "main", op_id, 10 + len(op_id)))
    # Scope generation sentinel expected by operation store consumers.
    ex("INSERT INTO operation_head (repo_id, scope_key, op_id, generation) VALUES (?,?,?,?)",
       (repo_id, "main", "__scope_generation__", 99))
    ex("INSERT INTO operation_parent (op_id, parent_op_id, ordinal) VALUES (?,?,?)", ("op-synth-002", "op-synth-001", 0))
    ex("INSERT INTO operation_journal (journal_id, op_id, phase, pre_view_oid, target_view_oid, owner, updated_at) VALUES (?,?,?,?,?,?,?)",
       ("journal-synth-001", "op-synth-001", "completed", commit_main, commit_tag, "synthetic-user", t0 + 5))
    ex("INSERT INTO change_identity (change_id, repo_id, origin, created_op_id, created_at) VALUES (?,?,?,?,?)",
       ("chg-synth-0001", repo_id, "command", "op-synth-001", t0))
    ex("INSERT INTO change_revision (change_id, commit_oid, created_op_id, visibility, revision_ordinal) VALUES (?,?,?,?,?)",
       ("chg-synth-0001", commit_main, "op-synth-001", "visible", 1))
    ex("INSERT INTO change_predecessor (successor_oid, predecessor_oid, op_id, relation_kind, ordinal) VALUES (?,?,?,?,?)",
       (commit_tag, commit_main, "op-synth-001", "amend", 0))
    ex("INSERT INTO ai_operation_link (operation_id, session_id, run_id, tool_invocation_id, intent_id, repo_id, worktree_id, workspace_id, lease_generation, config_provenance_digest, redaction_version, change_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
       ("op-synth-001", "sess-synth-1", "run-synth-1", "tool-1", "intent-synth-1", repo_id, "", "ws-synth-0001", 1, None, "v1", "chg-synth-0001"))

    ex("INSERT INTO working_dirty (worktree_id, path, kind, source, marked_at, verified_at) VALUES (?,?,?,?,?,?)",
       ("", "src/main.rs", "modified", "status", "2026-12-29T00:00:00Z", None))
    ex("INSERT INTO working_dirty_meta (worktree_id, state, index_fingerprint, head_oid, scanned_at) VALUES (?,?,?,?,?)",
       ("", "clean", "synth-index-fp", commit_main, "2026-12-29T00:00:00Z"))
    ex("INSERT INTO layer (worktree_id, name, source, priority, enabled, created_at, updated_at) VALUES (?,?,?,?,?,?,?)",
       ("", "synth-layer", "manual", 1, 1, "2026-12-29T00:00:00Z", "2026-12-29T00:00:00Z"))
    ex("INSERT INTO layer_path (worktree_id, layer_name, path, content_hash, materialized_at) VALUES (?,?,?,?,?)",
       ("", "synth-layer", "src/extra.rs", _hex(rng, 40), "2026-12-29T00:00:00Z"))
    ex("INSERT INTO sparse_view (worktree_id, pattern, ordinal) VALUES (?,?,?)", ("", "src/", 0))
    ex("INSERT INTO sparse_view (worktree_id, pattern, ordinal) VALUES (?,?,?)", ("", "docs/", 1))
    ex("INSERT INTO sparse_view_meta (worktree_id, enabled) VALUES (?,?)", ("", 1))

    # AI projection graph (thread -> intents / scheduler / indexes -> validation -> risk -> proposal -> decision).
    ex("INSERT INTO ai_thread (thread_id, title, owner_kind, owner_id, owner_display_name, current_intent_id, latest_intent_id, metadata_json, archived, version, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
       ("thread-synth-1", "Synthetic fixture thread", "user", "user-synth-1", "Synthetic Owner", "intent-synth-1", "intent-synth-1", '{"synthetic":true}', 0, 2, t0, t0 + 20))
    ex("INSERT INTO ai_thread_participant (thread_id, actor_kind, actor_id, actor_display_name, role, joined_at) VALUES (?,?,?,?,?,?)",
       ("thread-synth-1", "user", "user-synth-1", "Synthetic Owner", "owner", t0))
    ex("INSERT INTO ai_thread_intent (thread_id, intent_id, ordinal, is_head, linked_at, link_reason) VALUES (?,?,?,?,?,?)",
       ("thread-synth-1", "intent-synth-1", 1, 1, t0, "initial-intent"))
    ex("INSERT INTO ai_scheduler_state (thread_id, selected_plan_id, active_task_id, active_run_id, metadata_json, version, updated_at) VALUES (?,?,?,?,?,?,?)",
       ("thread-synth-1", "plan-synth-1", "task-synth-1", "run-synth-1", "{}", 1, t0 + 5))
    ex("INSERT INTO ai_scheduler_plan_head (thread_id, plan_id, ordinal) VALUES (?,?,?)", ("thread-synth-1", "plan-synth-1", 1))
    ex("INSERT INTO ai_scheduler_selected_plan (thread_id, plan_id, ordinal) VALUES (?,?,?)", ("thread-synth-1", "plan-synth-1", 1))
    ex("INSERT INTO ai_live_context_window (thread_id, context_frame_id, position, source_kind, pin_kind, inserted_at) VALUES (?,?,?,?,?,?)",
       ("thread-synth-1", "ctx-synth-1", 0, "user", "pinned", t0))
    ex("INSERT INTO ai_index_intent_plan (intent_id, plan_id, created_at) VALUES (?,?,?)", ("intent-synth-1", "plan-synth-1", t0))
    ex("INSERT INTO ai_index_intent_task (intent_id, task_id, parent_task_id, origin_step_id, created_at) VALUES (?,?,?,?,?)",
       ("intent-synth-1", "task-synth-1", None, "step-synth-1", t0))
    ex("INSERT INTO ai_index_plan_step_task (plan_id, task_id, step_id, created_at) VALUES (?,?,?,?)",
       ("plan-synth-1", "task-synth-1", "step-synth-1", t0))
    ex("INSERT INTO ai_index_task_run (task_id, run_id, is_latest, created_at, base_commit_ref) VALUES (?,?,?,?,?)",
       ("task-synth-1", "run-synth-1", 1, t0, "refs/heads/main"))
    ex("INSERT INTO ai_index_run_event (run_id, event_id, event_kind, is_latest, created_at) VALUES (?,?,?,?,?)",
       ("run-synth-1", "event-synth-1", "tool_completed", 1, t0 + 3))
    ex("INSERT INTO ai_index_run_patchset (run_id, patchset_id, sequence, is_latest, created_at) VALUES (?,?,?,?,?)",
       ("run-synth-1", "ps-synth-1", 1, 1, t0 + 4))
    ex("INSERT INTO ai_index_intent_context_frame (intent_id, context_frame_id, relation_kind, created_at) VALUES (?,?,?,?)",
       ("intent-synth-1", "ctx-synth-1", "root", t0))
    ex("INSERT INTO ai_validation_report (report_id, thread_id, run_id, policy_version, stale, is_latest, summary_json, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?)",
       ("vr-synth-1", "thread-synth-1", "run-synth-1", "policy-v1", 0, 1, '{"passed":true}', t0 + 5, t0 + 5))
    ex("INSERT INTO ai_risk_score_breakdown (breakdown_id, thread_id, validation_report_id, policy_version, stale, is_latest, summary_json, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?)",
       ("risk-synth-1", "thread-synth-1", "vr-synth-1", "policy-v1", 0, 1, '{"risk":"low"}', t0 + 6, t0 + 6))
    ex("INSERT INTO ai_decision_proposal (proposal_id, thread_id, validation_report_id, risk_score_breakdown_id, policy_version, stale, is_latest, summary_json, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
       ("prop-synth-1", "thread-synth-1", "vr-synth-1", "risk-synth-1", "policy-v1", 0, 1, '{"proposal":"approve"}', t0 + 7, t0 + 7))
    ex("INSERT INTO ai_final_decision (decision_id, thread_id, decision_proposal_id, validation_report_id, policy_version, verdict, stale, is_latest, summary_json, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
       ("dec-synth-1", "thread-synth-1", "prop-synth-1", "vr-synth-1", "policy-v1", "approve", 0, 1, '{"final":true}', t0 + 8, t0 + 8))
    ex("INSERT INTO ai_thread_provider_metadata (thread_id, legacy_session_id, provider_thread_id, provider_kind, metadata_json, updated_at) VALUES (?,?,?,?,?,?)",
       ("thread-synth-1", "legacy-sess-1", "prov-thread-1", "synthetic-provider", "{}", t0))

    ex("INSERT INTO automation_log (id, rule_id, trigger_kind, action_kind, status, message, started_at, finished_at, details_json) VALUES (?,?,?,?,?,?,?,?,?)",
       ("auto-synth-1", "rule-synth-1", "manual", "notify", "success", "synthetic automation run", "2026-12-29T00:00:00Z", "2026-12-29T00:00:01Z", '{"synthetic":true}'))
    ex("INSERT INTO approved_permission (project_id, permission, pattern, created_at, source_worktree_id, source_session_id, source_workspace_id) VALUES (?,?,?,?,?,?,?)",
       (repo_id, "Bash", "cargo test *", t0, "", "", ""))
    ex("INSERT INTO source_call_log (id, session_id, source_slug, tool_name, registered_tool_name, tool_call_id, credential_ref, latency_ms, input_bytes, output_bytes, approval_decision, state_namespace, success, created_at, agent_run_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("src-call-1", "sess-synth-1", "synthetic-src", "lookup", "mcp__synthetic-src__lookup", "call-1", None, 12, 64, 128, "auto", "default", 1, "2026-12-29T00:00:00Z", "run-synth-1"))
    ex("INSERT INTO metadata_kv (scope, target, key, value, value_type, created_at, updated_at) VALUES (?,?,?,?,?,?,?)",
       ("custom", "main", "synthetic.note", "sqr75 synthetic metadata", "text", "2026-12-29T00:00:00Z", "2026-12-29T00:00:00Z"))

    # Memory projection tables + external-content FTS5 search index (DM-01, DM-10, DM-08).
    episodes = [
        ("ep-synth-001", "commit", commit_main, "Fixed compass parser regression in synthetic module",
         "Synthetic episode body explaining compass parser behavior and widget recovery steps.", "src/parser/compass.rs"),
        ("ep-synth-002", "commit", commit_tag, "Refactored nebula cache key encoding for deterministic tests",
         "Second synthetic memory episode describing nebula cache encoding and offline verification.", "src/cache/nebula.rs"),
        ("ep-synth-003", "agent_session", "sess-synth-1", "Investigated aurora telemetry latency in fixture workspace",
         "Third synthetic episode covering aurora telemetry latency and bounded retry analysis.", "src/telemetry/aurora.rs"),
    ]
    for idx, (ep_id, skind, skey, title, body, path) in enumerate(episodes, start=1):
        ex("INSERT INTO memory_episode (episode_id, repo_id, source_kind, source_key, outcome, actor, started_at, ended_at, anchor_commit, change_id, title, body, content_digest, producer, rules_version) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
           (ep_id, repo_id, skind, skey, "succeeded", "synthetic-agent", t0 + idx * 100, t0 + idx * 200, commit_main, "chg-synth-0001" if idx == 1 else None, title, body, _hex(rng, 64), "derived-v1", 1))
        ex("INSERT INTO memory_episode_evidence (episode_id, ordinal, kind, ref_id, link_confidence, resolution_status) VALUES (?,?,?,?,?,?)",
           (ep_id, 0, "commit", commit_main, "identity", "resolved"))
        ex("INSERT INTO memory_episode_path (episode_id, code_path, change_kind, blob_oid_at_end, ended_at) VALUES (?,?,?,?,?)",
           (ep_id, path.encode("utf-8"), "modified", oids[idx % 5], t0 + idx * 200))
        ex("INSERT INTO memory_episode_search_doc (rowid, episode_id, title, body, paths_text) VALUES (?,?,?,?,?)",
           (idx, ep_id, title, body, path))
    ex("INSERT INTO memory_projection_state (repo_id, source_kind, cursor_json, fingerprint, rules_version, schema_version, horizon_truncated, revoked_count, aged_out_count, rebuilt_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
       (repo_id, "commit", '{"cursor":"synthetic-cursor"}', _hex(rng, 64), 1, 1, 0, 0, 0, t0 + 1000))
    conn.execute(FTS5_REBUILD_SQL)

    # Inline R bridge tables (agent_bridge_* are also present in R from repository migrations).
    ex("INSERT INTO agent_bridge_session (bridge_session_id, source, repository_id, worktree_id, workspace_id, agent_id, session_state, schema_version, last_event_seq, last_acked_seq, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
       ("r-bridge-sess-1", "deepseek-harness", repo_id, "", "ws-synth-0001", "synth-agent-1", "open", 1, 4, 3, t0, t0 + 10))
    ex("INSERT INTO agent_bridge_operation (operation_id, bridge_session_id, method, params_digest, repository_id, workspace_id, status, result_digest, created_at, completed_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
       ("r-bridge-op-1", "r-bridge-sess-1", "workspace.snapshot", _hex(rng, 64), repo_id, "ws-synth-0001", "applied", _hex(rng, 64), t0, t0 + 5))
    ex("INSERT INTO agent_bridge_checkpoint (checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at) VALUES (?,?,?,?,?)",
       ("r-bridge-ck-1", "r-bridge-sess-1", "r-agent-ck-1", commit_main, t0 + 2))
    ex("INSERT INTO agent_bridge_event (bridge_session_id, event_seq, event_type, payload_sha256, payload, operation_id, created_at) VALUES (?,?,?,?,?,?,?)",
       ("r-bridge-sess-1", 1, "operation.requested", _hex(rng, 64), '{"synthetic":true}', "r-bridge-op-1", t0 + 1))
    ex("INSERT INTO agent_bridge_link (bridge_session_id, source_type, source_id, target_type, target_id, created_at) VALUES (?,?,?,?,?,?)",
       ("r-bridge-sess-1", "operation", "r-bridge-op-1", "checkpoint", "r-bridge-ck-1", t0 + 3))
    ex("INSERT INTO agent_bridge_publication (operation_id, commit_oid, phase) VALUES (?,?,?)",
       ("r-bridge-op-1", commit_main, "published"))
    ex("INSERT INTO agent_bridge_index_publication (operation_id, index_digest, phase) VALUES (?,?,?)",
       ("r-bridge-op-1", _hex(rng, 64), "published"))

    # All 7 agent_mcp_* tables, including schema_version/last_event_seq/last_acked_seq, link_id, created_at, and sqlite_sequence via agent_mcp_link.
    ex("INSERT INTO agent_mcp_session (bridge_session_id, source, repository_id, worktree_id, workspace_id, parent_session_id, agent_id, session_state, schema_version, last_event_seq, last_acked_seq, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("mcp-sess-1", "mcp", repo_id, "wt-main-synth", "ws-synth-0001", None, "mcp-agent-1", "open", 1, 12, 11, t0, t0 + 50))
    ex("INSERT INTO agent_mcp_session (bridge_session_id, source, repository_id, worktree_id, workspace_id, parent_session_id, agent_id, session_state, schema_version, last_event_seq, last_acked_seq, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("mcp-sess-2", "mcp", repo_id, None, None, "mcp-sess-1", "mcp-agent-2", "closed", 2, 30, 30, t0 + 100, t0 + 200))
    for idx, (sess, method, status) in enumerate([
        ("mcp-sess-1", "tools/list", "applied"),
        ("mcp-sess-1", "tools/call", "pending"),
        ("mcp-sess-2", "resources/read", "applied"),
    ], start=1):
        ex("INSERT INTO agent_mcp_operation (operation_id, bridge_session_id, method, params_digest, repository_id, workspace_id, status, result_digest, created_at, completed_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
           (f"mcp-op-{idx}", sess, method, _hex(rng, 64), repo_id, "ws-synth-0001" if idx < 3 else None, status, _hex(rng, 64) if status == "applied" else None, t0 + idx * 10, t0 + idx * 10 + 5 if status == "applied" else None))
    ex("INSERT INTO agent_mcp_checkpoint (checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at) VALUES (?,?,?,?,?)",
       ("mcp-ck-1", "mcp-sess-1", None, commit_main, t0 + 20))
    ex("INSERT INTO agent_mcp_checkpoint (checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at) VALUES (?,?,?,?,?)",
       ("mcp-ck-2", "mcp-sess-2", "ck-agent-x", commit_tag, t0 + 150))
    for i, (stype, sid, ttype, tid) in enumerate([
        ("operation", "mcp-op-1", "checkpoint", "mcp-ck-1"),
        ("event", "mcp-ev-9", "operation", "mcp-op-2"),
        ("commit", commit_main, "operation", "mcp-op-3"),
    ], start=1):
        ex("INSERT INTO agent_mcp_link (bridge_session_id, source_type, source_id, target_type, target_id, created_at) VALUES (?,?,?,?,?,?)",
           ("mcp-sess-1", stype, sid, ttype, tid, t0 + 30 + i))
    # Advance agent_mcp_link sqlite_sequence past max link_id to test non-trivial sequence preservation.
    for extra in range(5):
        ex("INSERT INTO agent_mcp_link (bridge_session_id, source_type, source_id, target_type, target_id, created_at) VALUES (?,?,?,?,?,?)",
           ("mcp-sess-1", "event", f"tmp-ev-{extra}", "checkpoint", f"tmp-ck-{extra}", t0 + 50 + extra))
    conn.execute("DELETE FROM agent_mcp_link WHERE source_id LIKE 'tmp-ev-%'")
    # sqlite_sequence for agent_mcp_link is now 8 (> max surviving link_id).

    ex("INSERT INTO agent_mcp_intent (operation_id, tool, request_json, created_at, result_json) VALUES (?,?,?,?,?)",
       ("mcp-op-1", "workspace.list", '{"root":"synthetic"}', t0 + 11, '{"workspaces":[]}'))
    ex("INSERT INTO agent_mcp_intent (operation_id, tool, request_json, created_at, result_json) VALUES (?,?,?,?,?)",
       ("mcp-op-2", "fs.read", '{"path":"README.md"}', t0 + 21, None))
    ex("INSERT INTO agent_mcp_usage (id, groups, payload_bytes) VALUES (?,?,?)", (1, 42, 65536))
    ex("INSERT INTO agent_mcp_lease (workspace_id, actor, claim_operation_id, lease_ttl_ms, created_at) VALUES (?,?,?,?,?)",
       ("ws-synth-0001", "mcp-agent-1", "mcp-op-1", 60000, t0))

    # Non-conflicting symbolic_reference rows (outside refs/heads/main namespace).
    for name, target, wt in [
        ("refs/keep/symbolic-alpha", "refs/heads/main", None),
        ("refs/keep/symbolic-beta", "refs/tags/v0.1.0-synth", None),
        ("SYNTH_ALIAS_ROOT", "refs/heads/dev-synthetic", "wt-linked-synth-99"),
    ]:
        ex("INSERT INTO symbolic_reference (name, target, worktree_id) VALUES (?,?,?)", (name, target, wt))

    # Namespace, pseudo, and generic references.
    ex("INSERT INTO namespace_reference (namespace, refname, target_oid) VALUES (?,?,?)", ("review-ns", "refs/heads/topic-alpha", commit_main))
    ex("INSERT INTO namespace_reference (namespace, refname, target_oid) VALUES (?,?,?)", ("review-ns", "refs/heads/topic-beta", commit_remote))
    for name, oid, wt in [
        ("ORIG_HEAD", commit_tag, None),
        ("FETCH_HEAD", commit_remote, None),
        ("ORIG_HEAD", commit_main, "wt-linked-synth-99"),
    ]:
        ex("INSERT INTO pseudo_reference (name, target_oid, worktree_id) VALUES (?,?,?)", (name, oid, wt))
    for name, oid in [
        ("refs/pull/42/head", commit_main),
        ("refs/odd/synthetic", commit_tag),
        ("refs/replace/" + commit_main, commit_remote),
    ]:
        ex("INSERT INTO generic_reference (name, target_oid) VALUES (?,?)", (name, oid))

    # Optional legacy `symbolic_ref` rows (table exists via 2026111702; non-empty triggers fail-closed legacy export behavior).
    if include_legacy_symbolic_ref:
        for name, target in [
            ("refs/heads/legacy-sym-alpha", "refs/heads/main"),
            ("refs/heads/legacy-sym-beta", "refs/tags/v0.1.0-synth"),
        ]:
            ex("INSERT INTO symbolic_ref (name, target) VALUES (?,?)", (name, target))

    conn.commit()


def populate_capture(conn: sqlite3.Connection, rng: random.Random, repo_id: str) -> None:
    """Populate A (`capture.db`) with all 25 capture tables and rich agent_bridge_*/session rows."""
    conn.execute("PRAGMA foreign_keys=ON")
    t0 = _fixed_ts(rng, 1766970000000)
    oids = [_hex(rng, 40) for _ in range(6)]
    ts_iso = "2026-12-29T00:10:00Z"

    def ex(sql: str, params: Sequence[Any]) -> None:
        conn.execute(sql, tuple(params))

    ex("INSERT INTO capture_catalog_copy_receipt (id, copied_at) VALUES (1, ?)", (ts_iso,))
    ex("INSERT INTO agent_capture_cloud_base (repo_id, remote_generation, updated_at) VALUES (?,?,?)", (repo_id, 3, t0))

    sessions = [
        ("a-sess-1", "claude_code", "prov-claude-1", "active", "synthetic-worktrees/main", None, None, "legacy_unknown"),
        ("a-sess-2", "codex", "prov-codex-1", "condensed", "synthetic-worktrees/wt2", "wt-linked-2", "repo-scope", "scoped"),
        ("a-sess-3", "pi", "prov-pi-1", "stopped", "synthetic-worktrees/wt3", "wt-linked-3", "repo-scope", "scoped"),
    ]
    for sid, kind, prov, state, wdir, wt, ws, scope_state in sessions:
        if scope_state == "scoped":
            ws_fence = 1 if ws is not None else None
            ex("INSERT INTO agent_session (session_id, agent_kind, provider_session_id, thread_id, state, working_dir, worktree_id, parent_commit, metadata_json, redaction_report, started_at, last_event_at, schema_version, sync_revision, repo_id, workspace_id, workspace_fence, scope_state) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
               (sid, kind, prov, "thread-synth-1", state, wdir, wt, oids[0], '{"synthetic":true}', '{"redacted":0}', t0, t0 + 100, 1, 2, repo_id, ws, ws_fence, scope_state))
        else:
            ex("INSERT INTO agent_session (session_id, agent_kind, provider_session_id, thread_id, state, working_dir, parent_commit, metadata_json, redaction_report, started_at, last_event_at, schema_version, sync_revision) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
               (sid, kind, prov, "thread-synth-1", state, wdir, oids[0], '{"synthetic":true}', '{}', t0, t0 + 100, 1, 1))

    ex("INSERT INTO agent_session_commit (session_id, hash_kind, commit_oid) VALUES (?,?,?)", ("a-sess-1", "sha1", oids[0]))
    ex("INSERT INTO agent_session_commit (session_id, hash_kind, commit_oid) VALUES (?,?,?)", ("a-sess-1", "sha256", _hex(rng, 64)))
    ex("INSERT INTO agent_session_commit (session_id, hash_kind, commit_oid) VALUES (?,?,?)", ("a-sess-2", "blake3", _hex(rng, 64)))

    for cid, sid, scope, parent_ck in [
        ("a-ck-1", "a-sess-1", "committed", None),
        ("a-ck-2", "a-sess-1", "temporary", "a-ck-1"),
        ("a-ck-3", "a-sess-2", "committed", None),
    ]:
        ex("INSERT INTO agent_checkpoint (checkpoint_id, session_id, parent_checkpoint_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, tool_use_id, description, created_at, sync_revision) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
           (cid, sid, parent_ck, scope, oids[0], oids[1], oids[2], oids[3], "toolu_synth_1", "synthetic checkpoint", t0 + 50, 1))

    for idx, granted in enumerate([1, 0], start=1):
        ex("INSERT INTO agent_audit_log (audit_id, timestamp, user_id, user_name, action, checkpoint_id, scope, export_path, justification, granted) VALUES (?,?,?,?,?,?,?,?,?,?)",
           (f"a-audit-{idx}", f"2026-12-29T00:1{idx}:00Z", "synth-user", "Synthetic User", "raw_export", "a-ck-1", "full", None, "synthetic audit event", granted))

    # Bridge tables inside A (deepseek-harness source).
    ex("INSERT INTO agent_bridge_session (bridge_session_id, source, repository_id, worktree_id, workspace_id, agent_id, session_state, schema_version, last_event_seq, last_acked_seq, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-bridge-sess-1", "deepseek-harness", repo_id, "wt-linked-2", "ws-linked-2", "harness-agent-1", "open", 1, 7, 6, t0, t0 + 100))
    ex("INSERT INTO agent_bridge_session (bridge_session_id, source, repository_id, worktree_id, workspace_id, agent_id, session_state, schema_version, last_event_seq, last_acked_seq, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-bridge-sess-2", "deepseek-harness", repo_id, None, None, "harness-agent-2", "flushing", 1, 15, 15, t0 + 100, t0 + 200))
    for i, (sess, st, status) in enumerate([
        ("a-bridge-sess-1", "checkpoint.create", "applied"),
        ("a-bridge-sess-1", "commit.create", "pending"),
        ("a-bridge-sess-2", "review.run", "failed"),
    ], start=1):
        ex("INSERT INTO agent_bridge_operation (operation_id, bridge_session_id, method, params_digest, repository_id, workspace_id, status, result_digest, created_at, completed_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
           (f"a-bop-{i}", sess, st, _hex(rng, 64), repo_id, "ws-linked-2" if i < 3 else None, status, _hex(rng, 64) if status != "pending" else None, t0 + i * 10, t0 + i * 10 + 5 if status != "pending" else None))
    ex("INSERT INTO agent_bridge_checkpoint (checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at) VALUES (?,?,?,?,?)",
       ("a-bck-1", "a-bridge-sess-1", "a-ck-1", oids[0], t0 + 12))
    ex("INSERT INTO agent_bridge_checkpoint (checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at) VALUES (?,?,?,?,?)",
       ("a-bck-2", "a-bridge-sess-2", None, oids[1], t0 + 120))
    for seq in range(1, 6):
        ex("INSERT INTO agent_bridge_event (bridge_session_id, event_seq, event_type, payload_sha256, payload, operation_id, created_at) VALUES (?,?,?,?,?,?,?)",
           ("a-bridge-sess-1", seq, "harness.event", _hex(rng, 64), json.dumps({"seq": seq, "synthetic": True}), "a-bop-1" if seq % 2 else None, t0 + seq))
    for i, (stype, sid, ttype, tid) in enumerate([
        ("event", "1", "checkpoint", "a-bck-1"),
        ("operation", "a-bop-1", "checkpoint", "a-bck-1"),
        ("commit", oids[0], "checkpoint", "a-bck-2"),
    ], start=1):
        ex("INSERT INTO agent_bridge_link (bridge_session_id, source_type, source_id, target_type, target_id, created_at) VALUES (?,?,?,?,?,?)",
           ("a-bridge-sess-1", stype, sid, ttype, tid, t0 + 30 + i))

    # Coverage claims / revisions / conflicts.
    ex("INSERT INTO agent_coverage_claim (session_id, logical_turn_key, coverage_schema_version, coverage_digest, completeness, revision, state, checkpoint_id, traces_commit, source_channel, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-sess-1", "turn-1", 1, _hex(rng, 64), "complete", 1, "catalog_committed", "a-ck-1", oids[3], "live", t0 + 60, t0 + 60))
    ex("INSERT INTO agent_coverage_claim (session_id, logical_turn_key, coverage_schema_version, coverage_digest, completeness, revision, state, owner, lease_expires_at, fence_token, source_channel, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-sess-1", "turn-2", 1, _hex(rng, 64), "incomplete", 0, "reserved_live", "synth-owner", t0 + 10000, 1, "live", t0 + 70, t0 + 70))
    ex("INSERT INTO agent_coverage_revision (session_id, logical_turn_key, coverage_schema_version, revision, checkpoint_id, coverage_digest, completeness, source_channel, created_at) VALUES (?,?,?,?,?,?,?,?,?)",
       ("a-sess-1", "turn-1", 1, 1, "a-ck-1", _hex(rng, 64), "complete", "live", t0 + 60))
    ex("INSERT INTO agent_coverage_conflict (session_id, logical_turn_key, coverage_schema_version, incumbent_revision, incumbent_digest, incumbent_checkpoint_id, incoming_digest, incoming_source_channel, incoming_observed_at, incoming_canonical_json, incoming_redaction_report_json) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
       ("a-sess-1", "turn-1", 1, 1, _hex(rng, 64), "a-ck-1", _hex(rng, 64), "export", t0 + 80, '{"turn":1}', '{"ok":true}'))

    # Export jobs & import identities / tombstones / incarnations.
    ex("INSERT INTO agent_export_job (job_id, agent_kind, provider_session_id, owner, lease_expires_at, fence_token, observed_generation, processed_generation, state, created_at, updated_at, ttl_expires_at, repo_id, worktree_id, workspace_id, workspace_fence, scope_state) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-job-1", "claude_code", "prov-claude-1", "synth-owner", t0 + 5000, 1, 4, 4, "idle", t0, t0, t0 + 60000, repo_id, "wt-main", "ws-1", 1, "scoped"))
    ex("INSERT INTO agent_export_job (job_id, agent_kind, provider_session_id, state, created_at, updated_at, ttl_expires_at, scope_state) VALUES (?,?,?,?,?,?,?,?)",
       ("a-job-2", "codex", "prov-codex-1", "inflight", t0, t0, t0 + 60000, "legacy_unknown"))
    ex("INSERT INTO agent_import_identity (identity_id, agent_kind, provider_session_id, source_kind, source_id, schema_version, observed_digest, committed_digest, next_ordinal, state, created_at, updated_at, repo_id, scope_state) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-imp-1", "claude_code", "prov-import-1", "jsonl", "projects/synthetic/sess.jsonl", 1, _hex(rng, 64), _hex(rng, 64), 12, "committed", t0, t0, repo_id, "legacy_unknown"))
    ex("INSERT INTO agent_import_tombstone (tombstone_id, agent_kind, provider_session_id, erased_session_id, source_fingerprint, erased_at) VALUES (?,?,?,?,?,?)",
       ("a-tomb-1", "gemini", "prov-erased-1", "a-sess-erased-never-reinsert", "fp-synthetic", t0))
    ex("INSERT INTO agent_capture_incarnation (agent_kind, provider_session_id, next_session_sync_revision, source_namespace, updated_at) VALUES (?,?,?,?,?)",
       ("claude_code", "prov-claude-1", 4, _hex(rng, 32), t0))

    # Subagent content claims / revisions / links.
    ex("INSERT INTO agent_subagent_content_claim (parent_session_id, provider_kind, source_key, content_schema_version, current_revision, current_checkpoint_id, current_digest, state, fence_token, created_at, updated_at, revision_cursor, sync_revision) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
       ("a-sess-1", "claude_code", "subagent-task-1", 1, 1, "a-ck-1", _hex(rng, 64), "idle", 1, t0, t0, 1, 1))
    ex("INSERT INTO agent_subagent_content_revision (parent_session_id, provider_kind, source_key, content_schema_version, revision, checkpoint_id, content_digest, source_channel, partial, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
       ("a-sess-1", "claude_code", "subagent-task-1", 1, 1, "a-ck-1", _hex(rng, 64), "import", 0, t0))
    # Use a fresh checkpoint for the link PK so it can reference a-ck-3 distinctly if needed.
    ex("INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES (?,?,?,?,?,?,?)",
       ("a-ck-sub", "a-sess-1", "subagent", oids[1], oids[2], oids[3], t0 + 70))
    ex("INSERT INTO agent_subagent_link (content_checkpoint_id, parent_session_id, link_state, boundary_checkpoint_id, stable_subagent_id, created_at, updated_at, sync_revision) VALUES (?,?,?,?,?,?,?,?)",
       ("a-ck-sub", "a-sess-1", "resolved", "a-ck-1", "subagent-task-1", t0, t0, 1))

    ex("INSERT INTO agent_checkpoint_prune_tombstone (checkpoint_id, session_id, pruned_at) VALUES (?,?,?)", ("a-ck-pruned", "a-sess-3", t0))

    ex("INSERT INTO agent_workspace_scope_audit (audit_id, action, agent_kind, provider_session_id, repo_id, worktree_id, workspace_id, workspace_fence, actor, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
       ("a-wsa-1", "adopt_legacy_capture_scope", "codex", "prov-codex-1", repo_id, "wt-linked-2", "ws-linked-2", 1, "synthetic-operator", t0))

    for i, (model, tokens) in enumerate([("synth-model-a", 1200), ("synth-model-b", 3400)], start=1):
        ex("INSERT INTO agent_usage_stats (id, session_id, thread_id, agent_run_id, run_id, provider, model, request_kind, prompt_tokens, completion_tokens, cached_tokens, total_tokens, tool_call_count, wall_clock_ms, cost_estimate_micro_dollars, cost_usd, success, created_at, agent_name, repo_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
           (f"a-usage-{i}", "a-sess-1", "thread-synth-1", "run-synth-1", f"a-run-{i}", "synthetic-llm", model, "completion", tokens, tokens // 4, 0, tokens + tokens // 4, 2, 150, 120, 0.00012, 1, "2026-12-29T00:15:00Z", "synth-agent", repo_id))

    conn.commit()


def populate_config(conn: sqlite3.Connection, scope_label: str, rng: random.Random) -> None:
    """Populate config and config_kv rows for G, S, or W without touching real secrets."""
    conn.execute("PRAGMA foreign_keys=ON")
    base_items = [
        ("user", None, "name", f"Synthetic {scope_label} User"),
        ("user", None, "email", f"synthetic-{scope_label.lower()}@example.invalid"),
        ("core", None, "editor", "synthetic-editor"),
        ("init", None, "defaultBranch", "main" if scope_label != "W" else "wt-branch"),
    ]
    if scope_label == "G":
        base_items.extend([
            ("credential", "https://synthetic.invalid", "helper", "store --file=/synthetic/helper"),
            ("alias", None, "co", "checkout"),
        ])
    elif scope_label == "S":
        base_items.append(("http", None, "sslBackend", "synthetic-ssl"))
    else:
        base_items.append(("branch", "wt-branch", "remote", "origin"))

    for cfg, name, key, val in base_items:
        conn.execute("INSERT INTO config (configuration, name, key, value) VALUES (?,?,?,?)", (cfg, name, key, val))

    kv_items = [
        (f"sqr75.synthetic.{scope_label.lower()}.plain", f"value-{rng.randint(1000, 9999)}", 0),
        ("core.bare", "false" if scope_label != "W" else "true", 0),
    ]
    if scope_label != "S":
        # Synthetic encrypted-looking blob marker (never a real key or ciphertext from host).
        kv_items.append((f"sqr75.synthetic.{scope_label.lower()}.flag", "encrypted-flag-value", 0))
    for key, val, enc in kv_items:
        conn.execute("INSERT INTO config_kv (key, value, encrypted) VALUES (?,?,?)", (key, val, enc))
    # Delete a middle AUTOINCREMENT row so sqlite_sequence diverges from max surviving id for some tables.
    conn.commit()


# ---------------------------------------------------------------------------
# Manifest / digest / integrity verification
# ---------------------------------------------------------------------------

def _quote_table(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def _canonical_value(val: Any) -> Any:
    if isinstance(val, bytes):
        return {"$blob_hex": val.hex()}
    if isinstance(val, (int, float, str)) or val is None:
        return val
    return {"$str": str(val)}


def _table_digest(columns: list[str], rows: list[tuple[Any, ...]]) -> str:
    # Deterministic ordering independent of storage scan order, while keeping exact column tuples.
    encoded_rows = [json.dumps([_canonical_value(v) for v in row], ensure_ascii=False, separators=(",", ":")) for row in rows]
    encoded_rows.sort()
    payload = json.dumps({"columns": columns, "rows": encoded_rows}, ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()


def inspect_database(path: Path, role: str) -> dict[str, Any]:
    """Open a closed database read-only and compute its full logical manifest & checks."""
    uri = f"{path.resolve().as_uri()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    try:
        conn.execute("PRAGMA foreign_keys=ON")
        integrity = conn.execute("PRAGMA integrity_check").fetchone()[0]
        fk_check = conn.execute("PRAGMA foreign_key_check").fetchall()
        user_version = conn.execute("PRAGMA user_version").fetchone()[0]
        schema_version = conn.execute("PRAGMA schema_version").fetchone()[0]
        page_count = conn.execute("PRAGMA page_count").fetchone()[0]

        schema_rows = conn.execute(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name"
        ).fetchall()
        schema_digest = hashlib.sha256(
            json.dumps(schema_rows, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        ).hexdigest()

        tables: dict[str, Any] = {}
        sequence_map: dict[str, int] = {}
        for row in conn.execute("SELECT name, seq FROM sqlite_sequence ORDER BY name").fetchall():
            sequence_map[row[0]] = row[1]

        table_names = [
            r[0]
            for r in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
            ).fetchall()
        ]
        for table in table_names:
            cols = [r[1] for r in conn.execute(f"PRAGMA table_info({_quote_table(table)})").fetchall()]
            rows = conn.execute(f"SELECT * FROM {_quote_table(table)}").fetchall()
            tables[table] = {
                "row_count": len(rows),
                "columns": cols,
                "sha256": _table_digest(cols, rows),
            }

        views = [r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='view' ORDER BY name").fetchall()]

        sv_rows = (
            [
                list(r)
                for r in conn.execute(
                    "SELECT version, name, applied_at FROM schema_versions ORDER BY version"
                ).fetchall()
            ]
            if "schema_versions" in tables
            else None
        )
        csv_rows = (
            [
                list(r)
                for r in conn.execute(
                    "SELECT version, name, applied_at FROM configuration_schema_versions ORDER BY version"
                ).fetchall()
            ]
            if "configuration_schema_versions" in tables
            else None
        )

        logical_doc = {
            "role": role,
            "user_version": user_version,
            "tables": {name: tables[name] for name in sorted(tables)},
            "sqlite_sequence": sequence_map,
            "schema_sha256": schema_digest,
            "ledgers": {
                "configuration_schema_versions": csv_rows,
                "schema_versions": sv_rows,
            },
        }
        logical_sha256 = hashlib.sha256(
            json.dumps(logical_doc, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        ).hexdigest()

        file_sha256 = hashlib.sha256(path.read_bytes()).hexdigest()

        manifest: dict[str, Any] = {
            "role": role,
            "path": str(path),
            "integrity_check": integrity,
            "foreign_key_check_count": len(fk_check),
            "user_version": user_version,
            "schema_version": schema_version,
            "page_count": page_count,
            "file_size_bytes": path.stat().st_size,
            "table_count": len(table_names),
            "tables": tables,
            "views": views,
            "row_counts": {name: tables[name]["row_count"] for name in table_names},
            "sqlite_sequence": sequence_map,
            "schema_sha256": schema_digest,
            "logical_sha256": logical_sha256,
            "file_sha256": file_sha256,
            "schema_versions": sv_rows,
            "configuration_schema_versions": csv_rows,
        }

        # Role-specific receipts & required table assertions.
        if role == ROLE_R:
            missing = [t for t in OMITTED_TABLES_UNDER_TEST + ["memory_episode_fts"] if t not in table_names]
            if missing:
                raise RuntimeError(f"R database missing required tables: {missing}")
            manifest["mcp_store_tables_present"] = [t for t in MCP_STORE_TABLES if t in table_names]
            manifest["external_reference_tables_present"] = [
                t for t in EXTERNAL_REFERENCE_TABLES if t in table_names and t != "symbolic_ref"
            ]
            max_sv = conn.execute("SELECT MAX(version) FROM schema_versions").fetchone()[0]
            manifest["max_schema_version"] = max_sv
            manifest["schema_versions_count"] = len(manifest["schema_versions"] or [])
            # Verify FTS5 search works in a read-only connection on the generated fixture.
            hits = conn.execute(
                "SELECT d.episode_id FROM `memory_episode_fts` f "
                "JOIN `memory_episode_search_doc` d ON d.rowid = f.rowid "
                "WHERE `memory_episode_fts` MATCH ? ORDER BY d.episode_id",
                ("compass",),
            ).fetchall()
            manifest["fts5_probe"] = {
                "query": "compass",
                "matched_episode_ids": [r[0] for r in hits],
            }
            if not hits:
                raise RuntimeError("FTS5 probe returned zero matches on freshly generated R fixture")
        elif role == ROLE_A:
            manifest["schema_versions_count"] = len(manifest["schema_versions"] or [])
            max_sv = conn.execute("SELECT MAX(version) FROM schema_versions").fetchone()[0]
            manifest["max_schema_version"] = max_sv
        else:
            barrier_row = conn.execute(
                "SELECT version, name FROM schema_versions WHERE name = ?",
                (CONFIGURATION_BARRIER_NAME,),
            ).fetchall()
            if barrier_row != [(CONFIGURATION_BARRIER_VERSION, CONFIGURATION_BARRIER_NAME)]:
                raise RuntimeError(f"{role} configuration barrier mismatch: {barrier_row}")
            base_row = conn.execute(
                "SELECT version, name FROM configuration_schema_versions WHERE name = ?",
                (CONFIGURATION_BASE_NAME,),
            ).fetchall()
            if base_row != [(CONFIGURATION_BASE_VERSION, CONFIGURATION_BASE_NAME)]:
                raise RuntimeError(f"{role} configuration base receipt mismatch: {base_row}")
            manifest["configuration_base_present"] = True
            manifest["configuration_barrier_version"] = CONFIGURATION_BARRIER_VERSION
            manifest["configuration_barrier_present"] = True

        if integrity != "ok" or fk_check:
            raise RuntimeError(
                f"{role} integrity verification failed: integrity={integrity!r}, fk_errors={len(fk_check)}"
            )
        return manifest
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Generation orchestration
# ---------------------------------------------------------------------------

ROLE_RELATIVE_PATHS = {
    ROLE_R: Path("repo") / ".libra" / "libra.db",
    ROLE_A: Path("repo") / ".libra" / "private" / "capture.db",
    ROLE_G: Path("global") / "config.db",
    ROLE_S: Path("system") / "config.db",
    ROLE_W: Path("repo") / ".libra" / "config-worktree" / "config.db",
}

DEFAULT_SEED = 20261227
APPLIED_AT = "2026-12-29T00:00:00+00:00"
DEFAULT_REPO_ID = "cd5b6c7e-1f4a-4caa-9c34-0318be6ea8ef"

# Ownership marker written inside --output-dir (SQR-75 fixture safety). "roles" maps each
# generated role to {"path": <relative posix path>, "sha256": <hex>, "size": <bytes>, "seed": <int>}.
OWNERSHIP_MARKER_NAME = ".sqr75-synthetic-fixtures.json"
OWNERSHIP_GENERATOR = "generate_legacy_sqlite_fixtures.py"
OWNERSHIP_MARKER_FORMAT_VERSION = 1
SIDECAR_SUFFIXES = ("-wal", "-shm", "-journal")
_SHA256_HEX_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def _role_rel_key(role: str) -> str:
    """Canonical marker key / path for a role (always POSIX, relative to output_dir)."""
    return ROLE_RELATIVE_PATHS[role].as_posix()


def _sidecar_paths(db_path: Path) -> list[Path]:
    return [Path(f"{db_path}{suffix}") for suffix in SIDECAR_SUFFIXES]


def _existing_target_files(db_path: Path) -> list[Path]:
    """Existing database / sidecar files for one role target (dangling symlinks count as present)."""
    return [p for p in [db_path, *_sidecar_paths(db_path)] if os.path.lexists(p)]


def _existing_sidecar_files(db_path: Path) -> list[Path]:
    """Sidecar paths for one role target that exist in any form (regular file, dir, symlink,
    including a dangling symlink)."""
    return [p for p in _sidecar_paths(db_path) if os.path.lexists(p)]


def _file_digest_and_size(path: Path) -> dict[str, Any]:
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
            size += len(chunk)
    return {"sha256": digest.hexdigest(), "size": size}


_O_NOFOLLOW = getattr(os, "O_NOFOLLOW", 0)
_O_REGULAR_ONLY = getattr(os, "O_REGULAR", 0)  # FreeBSD/macOS extra guard; 0 elsewhere


def _digest_regular_file_no_follow(path: Path) -> dict[str, Any]:
    """SHA-256 + byte size + inode identity of ``path`` opened with ``O_NOFOLLOW``.

    The digest is bound to the inode that was ``fstat``-ed, so a symlink swap or a non-regular
    file at ``path`` is rejected instead of being hashed. ``OSError`` propagates to the caller.
    """
    fd = os.open(path, os.O_RDONLY | _O_NOFOLLOW | _O_REGULAR_ONLY)
    try:
        st = os.fstat(fd)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise PermissionError(f"refusing to hash non-regular file: {path}")
        digest = hashlib.sha256()
        size = 0
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            digest.update(chunk)
            size += len(chunk)
        return {"sha256": digest.hexdigest(), "size": size, "st_dev": st.st_dev, "st_ino": st.st_ino}
    finally:
        os.close(fd)


def _assert_safe_output_tree(output_dir: Path, out: Path, roles: Sequence[str]) -> None:
    """Fail closed on symlinks or containment escapes before anything is generated or cleaned.

    Checks ``output_dir`` itself, the ownership marker path, and for every requested role every
    existing intermediate component strictly below ``out`` up to ``out / rel``, plus that each
    target resolves to a location inside ``out``.
    """
    if output_dir.is_symlink():
        raise PermissionError(f"refusing symlinked --output-dir: {output_dir}")
    if out.is_symlink():  # defensive: `out` is resolved, so this can only trip on a race
        raise PermissionError(f"refusing symlinked --output-dir: {out}")
    marker_path = out / OWNERSHIP_MARKER_NAME
    if marker_path.is_symlink():
        raise PermissionError(f"refusing symlinked ownership marker: {marker_path}")
    for role in roles:
        target = out / ROLE_RELATIVE_PATHS[role]
        component = target.parent
        while component != out:
            if component.is_symlink():
                raise PermissionError(
                    f"refusing symlinked path inside --output-dir: {component} (role {role} target {target})"
                )
            if component == component.parent:  # walked past the anchor without reaching `out`
                raise PermissionError(f"role {role} target {target} is not inside --output-dir {out}")
            component = component.parent
        if target.is_symlink():
            raise PermissionError(f"refusing symlinked fixture target: {target} (role {role})")
        try:
            resolved = target.resolve()
            resolved.relative_to(out)
        except (OSError, ValueError) as exc:
            raise PermissionError(
                f"refusing fixture target {target} (role {role}) that resolves outside --output-dir {out}: {exc}"
            ) from exc


def _read_ownership_marker(out: Path) -> dict[str, Any] | None:
    """Return the parsed, validated ownership marker in ``out`` or ``None`` when absent.

    A present-but-invalid envelope raises ``ValueError`` (fail closed) so ``--clean`` never deletes
    based on untrusted metadata. Per-role entry validation (path, digest, size) is performed by
    ``_clean_requested_roles`` immediately before any deletion.
    """
    marker_path = out / OWNERSHIP_MARKER_NAME
    if not marker_path.exists():
        return None
    try:
        doc = json.loads(marker_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise ValueError(
            f"ownership marker {marker_path} is unreadable or corrupt ({exc}); "
            "refusing to --clean — delete it manually if you accept that --clean will fail closed"
        ) from exc
    if not isinstance(doc, dict) or doc.get("generator") != OWNERSHIP_GENERATOR:
        raise ValueError(
            f"ownership marker {marker_path} was not written by {OWNERSHIP_GENERATOR}; refusing to --clean"
        )
    roles = doc.get("roles")
    if not isinstance(roles, dict):
        raise ValueError(f"ownership marker {marker_path} lacks a valid 'roles' mapping; refusing to --clean")
    return doc


def _refuse_clean(reason: str) -> PermissionError:
    return PermissionError(
        f"refusing --clean: {reason}; nothing was deleted — "
        "remove the file manually or choose another --output-dir"
    )


def _refuse_sidecar(role: str, rel_key: str, sidecars: list[Path], db_present: bool) -> PermissionError:
    shown = ", ".join(str(p) for p in sidecars)
    if not db_present:
        detail = (
            f"orphan sidecar file(s) {shown} exist without the database {rel_key!r} (role {role}); "
            "they are not owned by this generator"
        )
    else:
        detail = (
            f"existing SQLite sidecar file(s) {shown} for role {role} next to {rel_key!r}; "
            "generated synthetic fixtures are clean checkpointed single-file databases that never "
            "have -wal/-shm/-journal sidecars, the ownership marker records no sidecar metadata, "
            "and such files may hold pending or recoverable database state, so they are not owned "
            "by this generator"
        )
    return PermissionError(
        f"refusing --clean: {detail}; nothing was deleted — "
        "remove the file(s) manually or choose another --output-dir"
    )


def _validate_owned_target(out: Path, role: str, db_path: Path, sidecars: list[Path], entry: Any) -> dict[str, Any]:
    """Prove that ``db_path`` is the unmodified owned fixture for ``role`` and return its identity.

    Ownership requires a marker entry for ``role`` naming the exact relative database path, a
    well-formed sha256/size pair, a present regular (non-symlink) database file, and a live digest
    + byte size equal to the recorded values. Sidecars are never owned: any existing sidecar
    (even next to an otherwise verified database) is refused before anything is deleted.
    Returns ``{"sha256", "size", "st_dev", "st_ino"}`` captured from the verified inode.
    """
    marker_path = out / OWNERSHIP_MARKER_NAME
    rel_key = _role_rel_key(role)
    shown = [str(p) for p in [db_path, *sidecars]]
    if not os.path.lexists(db_path):
        raise _refuse_sidecar(role, rel_key, sidecars, db_present=False)
    if not isinstance(entry, dict):
        raise _refuse_clean(
            f"existing fixture file(s) {shown} are not owned by this generator "
            f"(no valid {rel_key!r} entry in ownership marker {marker_path})"
        )
    if entry.get("path") != rel_key:
        raise _refuse_clean(
            f"existing fixture file(s) {shown} are not owned by this generator "
            f"(ownership marker {marker_path} entry for role {role!r} names path {entry.get('path')!r}, "
            f"expected {rel_key!r})"
        )
    sha256 = entry.get("sha256")
    if not isinstance(sha256, str) or _SHA256_HEX_RE.match(sha256) is None:
        raise _refuse_clean(
            f"existing fixture file(s) {shown} have an invalid sha256 in ownership marker {marker_path} "
            f"for role {role!r}"
        )
    size = entry.get("size")
    if not isinstance(size, int) or isinstance(size, bool) or size < 0:
        raise _refuse_clean(
            f"existing fixture file(s) {shown} have an invalid size in ownership marker {marker_path} "
            f"for role {role!r}"
        )
    try:
        st = os.lstat(db_path)
    except OSError as exc:
        raise _refuse_clean(f"cannot verify owned fixture {db_path} ({exc})") from exc
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise _refuse_clean(
            f"owned fixture {db_path} is not a regular file (symlink={stat.S_ISLNK(st.st_mode)}); "
            "only a regular, unmodified database is ever cleaned"
        )
    try:
        live = _digest_regular_file_no_follow(db_path)  # O_NOFOLLOW + fstat: digest bound to the inode
    except OSError as exc:
        raise _refuse_clean(f"cannot verify owned fixture {db_path} ({exc})") from exc
    if live["size"] != size or live["sha256"] != sha256.lower():
        raise _refuse_clean(
            f"existing fixture {db_path} was modified after it was generated "
            f"(ownership marker {marker_path} records size {size} / sha256 {sha256.lower()}, "
            f"live file has size {live['size']} / sha256 {live['sha256']}); "
            "it may contain user data"
        )
    return live


def _removed_roles_state(removed: Sequence[tuple[str, Path]]) -> str:
    """Truthful description of what a failed ``--clean`` already unlinked, for the abort message.

    Generation is aborted by the caller, so the message must never promise regeneration; it names
    the exact roles/paths already removed and how to recover.
    """
    if not removed:
        return "nothing was deleted"
    named = ", ".join(f"role {role} ({path})" for role, path in removed)
    return (
        f"{len(removed)} earlier verified database(s) were already removed in this --clean run: {named}"
    )


def _partial_clean_abort(
    db_path: Path, role: str, reason: str, already_removed: Sequence[tuple[str, Path]]
) -> PermissionError:
    """Build the ``PermissionError`` for a ``--clean`` run that aborted after validating a role.

    Shared by every phase-2 abort (re-verification failure *and* a failing ``unlink``), so a
    partial cleanup always reports the same truthful facts: which earlier databases were already
    removed, that the failing role was *not* removed, that generation was aborted (nothing was
    regenerated) and how to recover. ``already_removed`` must only contain roles whose ``unlink``
    actually succeeded.
    """
    return PermissionError(
        f"refusing --clean: fixture {db_path} (role {role}) {reason} after validation; "
        f"{_removed_roles_state(already_removed)} — generation was aborted and no database was "
        "regenerated; inspect and resolve the conflicting or modified file manually (or remove it), "
        "then re-run with --clean to regenerate every requested role"
    )


def _reverify_before_unlink(
    db_path: Path, role: str, expected: dict[str, Any], already_removed: Sequence[tuple[str, Path]]
) -> None:
    """Re-verify identity + digest of ``db_path`` immediately before unlinking it.

    Rejects a symlink / non-regular file, a different inode (``st_dev``, ``st_ino``), a changed
    size or digest, and any sidecar that appeared since validation. ``already_removed`` lists the
    ``(role, path)`` pairs already unlinked in this run so the failure message stays truthful.
    """
    def _abort(reason: str) -> PermissionError:
        return _partial_clean_abort(db_path, role, reason, already_removed)

    appeared = _existing_sidecar_files(db_path)
    if appeared:
        raise _abort(f"acquired sidecar file(s) {[str(p) for p in appeared]}")
    try:
        st = os.lstat(db_path)
    except OSError as exc:
        raise _abort(f"disappeared ({exc})") from exc
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise _abort("is no longer a regular file (symlink or special file)")
    if (st.st_dev, st.st_ino) != (expected["st_dev"], expected["st_ino"]):
        raise _abort(f"was replaced (inode {st.st_dev}:{st.st_ino} != verified {expected['st_dev']}:{expected['st_ino']})")
    try:
        live = _digest_regular_file_no_follow(db_path)
    except (OSError, PermissionError) as exc:
        raise _abort(f"cannot be re-verified ({exc})") from exc
    if (live["st_dev"], live["st_ino"]) != (expected["st_dev"], expected["st_ino"]):
        raise _abort("was replaced while being re-read (inode changed)")
    if live["size"] != expected["size"] or live["sha256"] != expected["sha256"]:
        raise _abort(f"was modified (size {live['size']} / sha256 {live['sha256']} != verified {expected['size']} / {expected['sha256']})")


def _clean_requested_roles(out: Path, requested: Sequence[str], marker: dict[str, Any] | None) -> None:
    """Unlink only requested-role databases explicitly owned by an unmodified marker entry.

    Phase 1 validates every requested role first: the database must be a regular, non-symlink
    file whose live digest, byte size and inode identity match the marker entry, and no
    ``-wal``/``-shm``/``-journal`` sidecar may exist (sidecars are never owned or deleted). If
    any role fails, a ``PermissionError`` is raised before a single file is removed across all
    requested roles (atomic fail closed). Phase 2 re-verifies each database's inode identity,
    digest and size via ``os.lstat`` + ``O_NOFOLLOW`` immediately before unlinking it and aborts
    if anything changed in between. Unrecognized files and roles outside ``requested`` are never
    touched. A failing ``unlink`` aborts with the same partial-cleanup summary (earlier removals,
    no regeneration, recovery guidance) as a re-verification failure, and a role is recorded as
    removed only after its ``unlink`` actually succeeded.
    """
    owned_roles = marker["roles"] if marker is not None else {}
    verified: list[tuple[Path, str, dict[str, Any]]] = []
    for role in requested:
        db_path = out / ROLE_RELATIVE_PATHS[role]
        sidecars = _existing_sidecar_files(db_path)
        if not sidecars and not os.path.lexists(db_path):
            continue
        live = _validate_owned_target(out, role, db_path, sidecars, owned_roles.get(role))
        if sidecars:  # owned + unmodified database, yet a sidecar showed up: still refuse
            raise _refuse_sidecar(role, _role_rel_key(role), sidecars, db_present=True)
        verified.append((db_path, role, live))
    # Phase 2 (re-verify, then unlink) tracks exactly which ``(role, path)`` pairs were removed so a
    # later abort can name them instead of merely counting them.
    removed: list[tuple[str, Path]] = []
    for db_path, role, expected in verified:
        _reverify_before_unlink(db_path, role, expected, removed)
        try:
            db_path.unlink()
        except OSError as exc:
            # A failing unlink must not reach the generic CLI handler bare: report the same partial
            # cleanup state and recovery guidance as a re-verification abort, and never list this
            # role as removed (it is recorded only after the unlink actually succeeded).
            raise _partial_clean_abort(
                db_path, role, f"could not be unlinked ({exc}), so it was not removed", removed
            ) from exc
        removed.append((role, db_path))


def _fsync_directory(directory: Path) -> None:
    """Best-effort durability for a directory entry (rename/unlink); not supported on some platforms."""
    try:
        fd = os.open(directory, os.O_RDONLY)
    except OSError:
        return  # platforms without directory fds (e.g. Windows) cannot fsync a directory
    try:
        os.fsync(fd)
    except OSError:
        pass
    finally:
        os.close(fd)


def _atomic_write_json(target: Path, doc: Any) -> None:
    """Atomically write ``doc`` as UTF-8 JSON (tempfile in the same dir + fsync + os.replace + dir fsync)."""
    payload = json.dumps(doc, indent=2, sort_keys=True) + "\n"
    fd, tmp_name = tempfile.mkstemp(prefix=f".{target.name}.", suffix=".tmp", dir=str(target.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(payload)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_name, target)
    except BaseException:
        Path(tmp_name).unlink(missing_ok=True)
        raise
    _fsync_directory(target.parent)


def _write_ownership_marker(out: Path, roles_entries: dict[str, dict[str, Any]], seed: int) -> Path:
    """Atomically (tempfile + os.replace) write the ownership manifest inside ``out``."""
    marker_path = out / OWNERSHIP_MARKER_NAME
    doc = {
        "generator": OWNERSHIP_GENERATOR,
        "format_version": OWNERSHIP_MARKER_FORMAT_VERSION,
        "seed": seed,
        "roles": {role: roles_entries[role] for role in sorted(roles_entries)},
    }
    _atomic_write_json(marker_path, doc)
    return marker_path


def _protected_manifest_targets(out: Path) -> dict[Path, str]:
    """Paths inside the resolved output directory that --json-manifest must never name."""
    protected: dict[Path, str] = {out: "--output-dir itself"}
    marker_path = out / OWNERSHIP_MARKER_NAME
    protected[marker_path] = "ownership marker"
    for role in ALL_ROLES:  # requested AND unrequested roles alike
        db_path = out / ROLE_RELATIVE_PATHS[role]
        protected.setdefault(db_path, f"role {role} database")
        for p in _sidecar_paths(db_path):
            protected.setdefault(p, f"role {role} database sidecar")
    return protected


def _protected_fixture_layout(out: Path) -> tuple[dict[Path, str], dict[Path, str]]:
    """Split the protected fixture paths into ``(must_stay_files, must_stay_directories)``.

    ``must_stay_files``: the ownership marker plus every role database and sidecar (requested or
    not). ``must_stay_directories``: ``out`` itself and every intermediate directory a role
    database needs (e.g. ``global``, ``repo/.libra/private``), again for every role whether or not
    it is requested by this run — an R-only run must not be able to place a manifest where role G
    later needs a directory.
    """
    files: dict[Path, str] = {out / OWNERSHIP_MARKER_NAME: "ownership marker"}
    dirs: dict[Path, str] = {out: "--output-dir itself"}
    dir_roles: dict[Path, set[str]] = {}
    for role in ALL_ROLES:  # requested AND unrequested roles alike
        db_path = out / ROLE_RELATIVE_PATHS[role]
        files.setdefault(db_path, f"role {role} database")
        for p in _sidecar_paths(db_path):
            files.setdefault(p, f"role {role} database sidecar")
        parent = db_path.parent
        while parent != out and parent != parent.parent:
            dir_roles.setdefault(parent, set()).add(role)
            parent = parent.parent
    for path, roles in dir_roles.items():
        dirs[path] = "fixture directory for role " + ", ".join(sorted(roles))
    return files, dirs


def _same_existing_file(a: Path, b: Path) -> bool:
    try:
        return os.path.samefile(a, b)  # also catches hard links to a protected inode
    except OSError:
        return False


def _folded_path_key(path: str) -> str:
    """Conservative identity key used to compare two paths regardless of letter case.

    ``os.path.normcase`` (lower-cases and normalizes separators on Windows) plus ``casefold`` and
    NFC normalization make ``global/CONFIG.DB`` compare equal to ``global/config.db`` on every
    platform, including case-sensitive filesystems. Over-matching only refuses a ``--json-manifest``
    destination (fail closed); it never causes a file to be written or removed.
    """
    return unicodedata.normalize("NFC", os.path.normcase(os.path.abspath(path))).casefold()


def _folded_path_identities(path: Path) -> set[str]:
    """Case-folded identities of ``path``: lexical absolute path, full ``realpath``, and the
    ``realpath`` of its longest *existing* ancestor joined with the not-yet-existing remainder.

    ``realpath`` keeps the letter case of a non-existent final component and ``os.path.samefile``
    fails before the protected database exists, so for an absent ``global/CONFIG.DB`` on a
    case-insensitive filesystem (APFS default, NTFS/exFAT) only the resolved-ancestor form proves
    that it is the same future file as ``global/config.db``.
    """
    absolute = os.path.abspath(str(path))
    identities = {_folded_path_key(absolute), _folded_path_key(os.path.realpath(absolute))}
    ancestor = Path(absolute)
    tail: list[str] = []
    while not os.path.lexists(ancestor) and ancestor != ancestor.parent:
        tail.append(ancestor.name)
        ancestor = ancestor.parent
    resolved_ancestor = os.path.realpath(str(ancestor))
    identities.add(_folded_path_key(os.path.join(resolved_ancestor, *reversed(tail))))
    return identities


def _folded_path_components(key: str) -> tuple[str, ...]:
    """Split a folded path key into components so containment is never a raw string prefix."""
    normalized = key
    for sep in {os.sep, os.altsep or os.sep}:
        normalized = normalized.replace(sep, "/")
    return tuple(part for part in normalized.split("/") if part)


def _folded_contains(ancestor: set[str], other: set[str], *, strict: bool) -> bool:
    """True when some identity in ``ancestor`` is a (strict) component-wise ancestor of one in ``other``."""
    for a in ancestor:
        ca = _folded_path_components(a)
        for b in other:
            cb = _folded_path_components(b)
            shorter = len(ca) < len(cb) if strict else len(ca) <= len(cb)
            if shorter and cb[: len(ca)] == ca:
                return True
    return False


def _manifest_prefix_conflict_fault(manifest_path: Path, out: Path) -> PermissionError | None:
    """Return the reason ``manifest_path`` would conflict with the fixture layout, or ``None``.

    The manifest is published with ``os.replace`` after creating its parent directories, so it can
    corrupt the output tree in both directions even when it never *names* a protected path:

    * the destination is (or is an ancestor of) a protected fixture directory — a regular file
      would be created where a directory is required (``global``);
    * the destination is an ancestor of a protected fixture file — a regular file would be created
      where a directory holding that database/sidecar/marker is required (``repo/.libra``);
    * a protected fixture file is a strict ancestor of the destination — publishing would require
      turning that database or sidecar into a directory (``global/config.db/report.json``).

    A destination *inside* a protected directory that collides with no protected file stays
    allowed (ordinary sibling manifest destinations such as ``manifest.json`` or
    ``global/manifest.json``). Comparison is component-wise on case-folded identities, so a merely
    similarly named sibling (``global/config.db.tmp``) is never mistaken for a prefix conflict.
    """
    files, dirs = _protected_fixture_layout(out)
    identities = _folded_path_identities(manifest_path)
    for protected, label in dirs.items():
        if _folded_contains(identities, _folded_path_identities(protected), strict=False):
            return PermissionError(
                f"destination {manifest_path} would be created as a regular file where the "
                f"{label} {protected} must remain a directory"
            )
    for protected, label in files.items():
        protected_ids = _folded_path_identities(protected)
        if _folded_contains(identities, protected_ids, strict=True):
            return PermissionError(
                f"destination {manifest_path} would be created as a regular file where the "
                f"{label} {protected} requires a directory"
            )
        if _folded_contains(protected_ids, identities, strict=True):
            return PermissionError(
                f"destination {manifest_path} would require the {label} {protected} to become a directory"
            )
    return None


def _json_manifest_destination_fault(manifest_path: Path, out: Path) -> PermissionError | None:
    """Return the reason the absolute ``manifest_path`` must not receive the manifest, or ``None``.

    Rejects a destination that is (or steps through) a symlink, an existing directory, whose
    nearest existing ancestor is not a directory, or that names the output directory / ownership
    marker / any role database or sidecar path (for every role, requested or not, existing or not).
    A protected path is matched by lexical path, ``os.path.realpath``, inode identity
    (``samefile`` also catches hard links) and a conservative case-folded comparison of both
    paths and of their longest existing ancestor's ``realpath`` joined with the remaining tail.
    File/directory prefix conflicts against the protected fixture layout (in both directions, for
    requested and unrequested roles) are rejected as well; see
    ``_manifest_prefix_conflict_fault``.
    """
    # Any symlinked component (existing or dangling) is refused: resolving through it could
    # redirect the atomic replace onto a protected location.
    component = manifest_path
    while True:
        if os.path.lexists(component) and os.path.islink(component):
            return PermissionError(
                f"destination {manifest_path} must not pass through symlinks ({component} is a symlink)"
            )
        if component == component.parent:
            break
        component = component.parent
    if os.path.lexists(manifest_path) and os.path.isdir(manifest_path):
        return PermissionError(f"destination {manifest_path} is an existing directory; pass a file path instead")
    # The nearest existing ancestor must be a directory: otherwise creating the parent or the
    # tempfile would fail only after the fixtures had already been regenerated.
    ancestor = manifest_path.parent
    while not os.path.lexists(ancestor):
        ancestor = ancestor.parent
    if not os.path.isdir(ancestor):
        return PermissionError(f"{ancestor} is not a directory, so the destination {manifest_path} cannot be created")
    identities = _folded_path_identities(manifest_path)
    real_target = os.path.realpath(manifest_path)
    for protected, label in _protected_manifest_targets(out).items():
        # Case-folded match: also fires for the exact spelling, which is why it is checked first
        # so the hint can explain a typed path whose letter case differs from the protected one.
        folded_match = bool(identities & _folded_path_identities(protected))
        if (
            folded_match
            or manifest_path == protected
            or real_target == os.path.realpath(protected)
            or _same_existing_file(manifest_path, protected)
        ):
            hint = " (resolved / case-insensitive path match)" if str(manifest_path) != str(protected) else ""
            return PermissionError(f"destination {manifest_path} names the {label} {protected}{hint}")
    return _manifest_prefix_conflict_fault(manifest_path, out)


def _validate_json_manifest_destination(raw_manifest: Path, out: Path) -> Path:
    """Validate ``--json-manifest`` before any cleanup or generation and return its absolute path.

    Raises ``PermissionError`` (``refusing --json-manifest: …; nothing was generated or deleted``)
    for every condition checked by ``_json_manifest_destination_fault``.
    """
    if str(raw_manifest) == "" or str(raw_manifest) == ".":
        raise PermissionError("refusing --json-manifest: destination path is empty; nothing was generated or deleted")
    manifest_path = Path(raw_manifest).absolute()  # lexical; never resolved through symlinks
    fault = _json_manifest_destination_fault(manifest_path, out)
    if fault is not None:
        raise PermissionError(f"refusing --json-manifest: {fault}; nothing was generated or deleted — pass a separate file path")
    return manifest_path


def _guard_manifest_publish(manifest_dest: Path, out: Path) -> None:
    """Re-run every destination check immediately before the manifest is published.

    The up-front validation runs before ``--output-dir`` and its fixtures exist, so ``samefile``
    cannot answer for a database that has not been generated yet, and nothing stops a hard link,
    symlink, directory or case alias from appearing at the destination while the fixtures are
    built. A collision detected now aborts before ``_atomic_write_json`` replaces anything; the
    message must not claim that nothing was generated, because the fixtures already were.
    """
    fault = _json_manifest_destination_fault(manifest_dest, out)
    if fault is not None:
        raise PermissionError(
            f"refusing --json-manifest: {fault} after the fixtures were generated "
            f"(the destination was safe before generation); the JSON manifest was not written — "
            "every requested fixture database was generated and the ownership marker is up to date; "
            "re-run with a separate file path to write the manifest"
        )


def _repo_id_for_seed(seed: int) -> str:
    rng = random.Random(seed ^ 0x51A7E)
    # Stable RFC-4122 shaped synthetic UUID derived solely from seed.
    raw = bytearray(rng.getrandbits(8) for _ in range(16))
    raw[6] = (raw[6] & 0x0F) | 0x40
    raw[8] = (raw[8] & 0x3F) | 0x80
    h = raw.hex()
    return f"{h[0:8]}-{h[8:12]}-{h[12:16]}-{h[16:20]}-{h[20:32]}"


def _create_single_db_atomic(target: Path, builder) -> dict[str, Any]:
    """Build in a sibling temp file then atomically rename so failures never leave half-built DBs.

    Only the transient ``tmp_path`` sidecars are cleaned before publishing. The target location
    must be vacant (no database, no ``-wal``/``-shm``/``-journal`` sidecar, no symlink) when
    ``os.replace`` runs; otherwise ``FileExistsError`` is raised and nothing at the target is
    removed or overwritten.
    """
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{target.name}.", suffix=".tmp", dir=str(target.parent))
    os.close(fd)
    tmp_path = Path(tmp_name)
    tmp_path.unlink(missing_ok=True)  # let sqlite create it cleanly with default page size
    try:
        conn = sqlite3.connect(str(tmp_path), isolation_level=None)
        try:
            conn.execute("PRAGMA page_size = 4096")
            conn.execute("PRAGMA journal_mode = DELETE")
            conn.execute("PRAGMA synchronous = FULL")
            builder(conn)
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            conn.commit()
        finally:
            conn.close()
        # Clean any transient sidecars before publishing.
        for suffix in SIDECAR_SUFFIXES:
            Path(f"{tmp_path}{suffix}").unlink(missing_ok=True)
        # Never replace or delete something that appeared at the target after the caller's check.
        occupied = _existing_target_files(target)
        if occupied:
            raise FileExistsError(
                f"refusing to overwrite existing fixture file(s) {[str(p) for p in occupied]} "
                f"at target {target}"
            )
        os.replace(tmp_path, target)
    except BaseException:
        for p in [tmp_path] + _sidecar_paths(tmp_path):
            p.unlink(missing_ok=True)
        raise
    return inspect_database(target, builder.role_label)  # type: ignore[attr-defined]


def generate_fixtures(
    output_dir: Path,
    seed: int = DEFAULT_SEED,
    include_legacy_symbolic_ref: bool = False,
    roles: Iterable[str] = ALL_ROLES,
    clean_output: bool = False,
    json_manifest: Path | None = None,
) -> dict[str, Any]:
    """Generate all requested role databases inside ``output_dir`` and return the manifest dict.

    When ``json_manifest`` is given, its destination is validated before any cleanup or
    generation (symlinks, directories, output dir, ownership marker, any role database or
    sidecar, including case-insensitive aliases and hard links) and the same checks are re-run
    after generation, right before the manifest is written there atomically.
    """
    raw_out = Path(output_dir)
    out = raw_out.resolve()
    # Refuse filesystem root (never consult host HOME so isolated/nonexistent HOME stays untouched).
    if out == Path(out.anchor):
        raise ValueError(f"refusing to generate fixtures into unsafe output directory: {out}")

    requested = list(dict.fromkeys(roles))  # preserve order, drop duplicates
    for r in requested:
        if r not in ALL_ROLES:
            raise ValueError(f"unknown role {r!r}; expected one of {ALL_ROLES}")
    if not requested:
        raise ValueError("no roles requested; pass at least one of " + ",".join(ALL_ROLES))

    # Safety checks precede any creation/cleaning: reject symlinked output_dir / components / targets
    # and anything that resolves outside output_dir (even if the directory does not exist yet).
    _assert_safe_output_tree(raw_out, out, requested)
    # --json-manifest is validated before the directory is created, anything is cleaned or any
    # fixture is generated, so a rejected destination leaves the tree byte-for-byte untouched.
    manifest_dest = _validate_json_manifest_destination(json_manifest, out) if json_manifest is not None else None
    out.mkdir(parents=True, exist_ok=True)
    marker_path = out / OWNERSHIP_MARKER_NAME
    marker = _read_ownership_marker(out)

    if clean_output:
        # Remove only requested role files the marker explicitly owns (and that are unmodified);
        # fail closed otherwise, before deleting anything.
        _clean_requested_roles(out, requested, marker)

    # Atomic all-or-nothing existence check across every requested role BEFORE any role is
    # generated: after a successful --clean nothing may remain, and without --clean any existing
    # database or orphan sidecar refuses the whole run (no partial regeneration of other roles).
    for role in requested:
        occupied = _existing_target_files(out / ROLE_RELATIVE_PATHS[role])
        if occupied:
            raise FileExistsError(
                f"refusing to overwrite existing fixture file(s) {[str(p) for p in occupied]} "
                f"for role {role} without --clean; nothing was generated"
            )

    # Entries for roles not touched by this run are carried over verbatim.
    marker_roles: dict[str, dict[str, Any]] = dict(marker["roles"]) if marker is not None else {}

    databases: dict[str, Any] = {}
    for role in requested:
        db_path = out / ROLE_RELATIVE_PATHS[role]
        # Per-role deterministic RNG seeded by (seed, role) so subsets stay reproducible.
        role_seed = seed ^ (sum(ord(ch) for ch in role) * 7919)
        rng = random.Random(role_seed)
        repo_id = _repo_id_for_seed(seed)

        if role == ROLE_R:
            def build_r(conn: sqlite3.Connection) -> None:
                build_repository_schema(conn, REPO_ROOT, APPLIED_AT)
                populate_repository(conn, rng, repo_id, include_legacy_symbolic_ref)
        elif role == ROLE_A:
            def build_r(conn: sqlite3.Connection) -> None:
                build_capture_schema(conn, REPO_ROOT, APPLIED_AT)
                populate_capture(conn, rng, repo_id)
        else:
            scope_label = role  # G, S, or W
            def build_r(conn: sqlite3.Connection) -> None:
                build_config_schema(conn, REPO_ROOT, APPLIED_AT)
                populate_config(conn, scope_label, rng)

        build_r.role_label = role  # type: ignore[attr-defined]
        info = _create_single_db_atomic(db_path, build_r)
        info["relative_path"] = str(ROLE_RELATIVE_PATHS[role])
        databases[role] = info
        entry = _file_digest_and_size(db_path)
        marker_roles[role] = {
            "path": _role_rel_key(role),
            "sha256": entry["sha256"],
            "size": entry["size"], "seed": seed,
        }

    # Publish the ownership manifest only after every requested database was generated.
    _write_ownership_marker(out, marker_roles, seed)

    manifest = {
        "generator": OWNERSHIP_GENERATOR,
        "format_version": 1,
        "synthetic": True,
        "contains_real_user_data": False,
        "seed": seed,
        "applied_at_fixed": APPLIED_AT,
        "repository_id": _repo_id_for_seed(seed),
        "include_legacy_symbolic_ref": include_legacy_symbolic_ref,
        "output_dir": str(out),
        "ownership_marker": str(marker_path),
        "json_manifest": str(manifest_dest) if manifest_dest is not None else None,
        "roles_generated": requested,
        "databases": databases,
    }
    # Combined deterministic logical digest across all generated roles.
    combined = {
        role: {
            "logical_sha256": databases[role]["logical_sha256"],
            "row_counts": databases[role]["row_counts"],
            "sqlite_sequence": databases[role]["sqlite_sequence"],
            "user_version": databases[role]["user_version"],
            "schema_version": databases[role]["schema_version"],
        }
        for role in sorted(databases)
    }
    manifest["combined_logical_sha256"] = hashlib.sha256(
        json.dumps(combined, sort_keys=True, separators=(",", ":")).encode("utf-8")
    ).hexdigest()
    if manifest_dest is not None:
        # Only reached after every requested database and the ownership marker were published. The
        # destination was validated up front, but that ran before any fixture existed, so it is
        # re-validated (inode / hard link / symlink / case alias) right before the atomic replace.
        _guard_manifest_publish(manifest_dest, out)
        manifest_dest.parent.mkdir(parents=True, exist_ok=True)
        _atomic_write_json(manifest_dest, manifest)
    return manifest


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, required=True, help="Isolated destination directory for synthetic fixtures")
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED, help=f"Deterministic PRNG seed (default: {DEFAULT_SEED})")
    parser.add_argument(
        "--include-legacy-symbolic-ref",
        action="store_true",
        help="Also populate non-empty legacy symbolic_ref rows in R (fail-closed edge case)",
    )
    parser.add_argument(
        "--json-manifest",
        type=Path,
        default=None,
        help="Write JSON manifest to this path atomically; the path is validated before anything is "
        "generated or cleaned and must not be a symlink, a directory, the --output-dir, the ownership "
        "marker, or any role database / sidecar file, nor may it occupy (or require) a path that a "
        "fixture needs as a directory / file (always prints compact JSON summary to stdout)",
    )
    parser.add_argument(
        "--roles",
        type=str,
        default=",".join(ALL_ROLES),
        help=f"Comma-separated subset of roles (default: {','.join(ALL_ROLES)})",
    )
    parser.add_argument(
        "--clean",
        action="store_true",
        help="Remove previously generated role databases (owned via the .sqr75-synthetic-fixtures.json marker) "
        "for the requested --roles before regenerating; fails closed if any existing target is unowned or "
        "modified, or if any -wal/-shm/-journal sidecar file exists (sidecars are never owned or deleted)",
    )
    args = parser.parse_args(argv)

    roles = [r.strip() for r in args.roles.split(",") if r.strip()]
    try:
        manifest = generate_fixtures(
            args.output_dir,
            seed=args.seed,
            include_legacy_symbolic_ref=args.include_legacy_symbolic_ref,
            roles=roles,
            clean_output=args.clean,
            json_manifest=args.json_manifest,
        )
    except Exception as exc:  # noqa: BLE001 - CLI surfaces clean actionable failure, no traceback
        if isinstance(exc, PermissionError) and str(exc).startswith("refusing --json-manifest:"):
            print(f"error: {exc}", file=sys.stderr)
        else:
            print(f"error: failed to generate legacy SQLite fixtures: {exc}", file=sys.stderr)
        return 1

    summary = {
        "seed": manifest["seed"],
        "output_dir": manifest["output_dir"],
        "combined_logical_sha256": manifest["combined_logical_sha256"],
        "roles": {
            role: {
                "path": info["relative_path"],
                "logical_sha256": info["logical_sha256"],
                "table_count": info["table_count"],
                "row_counts": info["row_counts"],
                "integrity_check": info["integrity_check"],
            }
            for role, info in manifest["databases"].items()
        },
    }
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
