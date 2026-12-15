//! `tests/agent_bridge_migration_test.rs` — migration contract for the bridge
//! durable projection (plan-20260818 LB-02).
//!
//! Covers fresh bootstrap, old→new upgrade, repeated apply, and the
//! forward-only down/freeze semantics: the down path refuses while any bridge
//! row exists (never deleting acked events/evidence) and only drops the tables
//! on an empty database.

use libra::internal::db::migration::{
    MigrationError, MigrationRunner, builtin_migrations, run_builtin_migrations,
};
use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

const BRIDGE_TABLES: &[&str] = &[
    "agent_bridge_session",
    "agent_bridge_event",
    "agent_bridge_operation",
    "agent_bridge_checkpoint",
    "agent_bridge_link",
];

fn builtin_runner() -> Result<MigrationRunner, MigrationError> {
    let mut runner = MigrationRunner::new();
    runner.extend(
        builtin_migrations()
            .into_iter()
            .filter(|migration| migration.version < 2026090101),
    )?;
    Ok(runner)
}

async fn table_exists(db: &sea_orm::DatabaseConnection, table: &str) -> bool {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type='table' AND name=?",
            [table.into()],
        ))
        .await
        .expect("query sqlite_master");
    !rows.is_empty()
}

/// Fresh bootstrap: applying every builtin migration creates all five bridge
/// tables.
#[tokio::test]
async fn fresh_bootstrap_creates_bridge_tables() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db)
        .await
        .expect("builtin migrations apply");
    for table in BRIDGE_TABLES {
        assert!(table_exists(&db, table).await, "missing table {table}");
    }
}

/// Old→new upgrade: a database at the previous max migration (2026081301)
/// lacks the bridge tables; applying the remainder adds them.
#[tokio::test]
async fn old_db_upgrade_adds_bridge_tables() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = builtin_runner().expect("registry builds");
    runner
        .run_pending_up_to(&db, 2026081301)
        .await
        .expect("apply up to previous migration");
    for table in BRIDGE_TABLES {
        assert!(
            !table_exists(&db, table).await,
            "{table} must not exist yet"
        );
    }
    runner
        .run_pending(&db)
        .await
        .expect("apply the remainder (including 2026081801)");
    for table in BRIDGE_TABLES {
        assert!(
            table_exists(&db, table).await,
            "missing table {table} after upgrade"
        );
    }
}

/// Repeated apply is a no-op (idempotent migrations).
#[tokio::test]
async fn repeated_apply_is_idempotent() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db).await.expect("first apply");
    run_builtin_migrations(&db)
        .await
        .expect("second apply is a no-op");
    for table in BRIDGE_TABLES {
        assert!(table_exists(&db, table).await, "missing table {table}");
    }
}

/// The down migration REFUSES while any acked bridge row exists (forward-only
/// freeze — never delete acked events/evidence as a rollback shortcut), and
/// succeeds only once the database is empty.
#[tokio::test]
async fn migration_up_down_preserves_acked_events() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = builtin_runner().expect("registry builds");
    runner.run_pending(&db).await.expect("apply all");
    assert!(table_exists(&db, "agent_bridge_event").await);

    // Insert an acked event (a durable projection row).
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_session \
         (bridge_session_id, source, repository_id, session_state, schema_version, \
          last_event_seq, last_acked_seq, created_at, updated_at) \
         VALUES ('s1', 'deepseek-harness', 'repo1', 'closed', 1, 1, 1, 0, 0)",
        [],
    ))
    .await
    .expect("insert session");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_event \
         (bridge_session_id, event_seq, event_type, payload_sha256, payload, created_at) \
         VALUES ('s1', 1, 'tool/result', 'abc', '{}', 0)",
        [],
    ))
    .await
    .expect("insert acked event");

    // Down to the previous version must FAIL (the freeze guard blocks it),
    // leaving the acked event intact.
    let down = runner.rollback_to(&db, 2026081301).await;
    assert!(down.is_err(), "down with bridge rows must refuse");
    assert!(
        table_exists(&db, "agent_bridge_event").await,
        "rows preserved"
    );
    assert!(
        table_exists(&db, "agent_bridge_session").await,
        "rows preserved"
    );

    // After the rows are gone, the down succeeds and drops the tables.
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "DELETE FROM agent_bridge_session",
    ))
    .await
    .expect("clear bridge rows");
    runner
        .rollback_to(&db, 2026081301)
        .await
        .expect("down succeeds on empty database");
    for table in BRIDGE_TABLES {
        assert!(!table_exists(&db, table).await, "{table} should be dropped");
    }
}

/// The schema enforces the fixed `deepseek-harness` source and the bounded
/// event payload cap via CHECK constraints.
#[tokio::test]
async fn schema_enforces_source_and_payload_caps() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db).await.expect("apply");

    // Wrong source is rejected by the CHECK constraint.
    let bad_source = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO agent_bridge_session \
             (bridge_session_id, source, repository_id, session_state, schema_version, \
              last_event_seq, last_acked_seq, created_at, updated_at) \
             VALUES ('s-x', 'claude-code', 'repo1', 'open', 1, 0, 0, 0, 0)",
            [],
        ))
        .await;
    assert!(
        bad_source.is_err(),
        "non-deepseek-harness source must be rejected"
    );

    // Oversized event payload is rejected by the CHECK constraint.
    let big_payload = "x".repeat(256 * 1024 + 1);
    let oversize = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO agent_bridge_session \
             (bridge_session_id, source, repository_id, session_state, schema_version, \
              last_event_seq, last_acked_seq, created_at, updated_at) \
             VALUES ('s2', 'deepseek-harness', 'repo1', 'open', 1, 0, 0, 0, 0)",
            [],
        ))
        .await;
    assert!(oversize.is_ok(), "valid session insert");
    let oversize = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO agent_bridge_event \
             (bridge_session_id, event_seq, event_type, payload_sha256, payload, created_at) \
             VALUES ('s2', 1, 'tool/result', 'abc', ?, 0)",
            [big_payload.into()],
        ))
        .await;
    assert!(oversize.is_err(), "payload over 256 KiB must be rejected");
}

// =========================================================================
// MC-03: Repository-only `2026120201_agent_mcp_store` migration gates
// =========================================================================

const PRE_MCP_STORE_VERSION: i64 = 2026120102;
const MCP_STORE_VERSION: i64 = 2026120201;

const MCP_TABLES: &[&str] = &[
    "agent_mcp_checkpoint",
    "agent_mcp_intent",
    "agent_mcp_lease",
    "agent_mcp_link",
    "agent_mcp_operation",
    "agent_mcp_session",
    "agent_mcp_usage",
];

fn full_builtin_runner() -> Result<MigrationRunner, MigrationError> {
    let mut runner = MigrationRunner::new();
    runner.extend(builtin_migrations())?;
    Ok(runner)
}

async fn sqlite_master_snapshot(
    db: &sea_orm::DatabaseConnection,
) -> Vec<(String, String, Option<String>)> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT type, name, sql FROM sqlite_master \
             WHERE name NOT LIKE 'sqlite_%' \
             ORDER BY type, name",
        ))
        .await
        .expect("query sqlite_master");
    rows.into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("type"),
                row.try_get_by_index::<String>(1).expect("name"),
                row.try_get_by_index::<Option<String>>(2).expect("sql"),
            )
        })
        .collect()
}

async fn schema_versions_snapshot(db: &sea_orm::DatabaseConnection) -> Vec<(i64, String)> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT version, name FROM schema_versions ORDER BY version",
        ))
        .await
        .expect("query schema_versions");
    rows.into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<i64>(0).expect("version"),
                row.try_get_by_index::<String>(1).expect("name"),
            )
        })
        .collect()
}

async fn tables_with_prefix_sql(
    db: &sea_orm::DatabaseConnection,
    prefix: &str,
) -> Vec<(String, String)> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT name, sql FROM sqlite_master \
             WHERE type = 'table' AND name LIKE ? \
             ORDER BY name",
            [format!("{prefix}%").into()],
        ))
        .await
        .expect("query prefixed tables");
    rows.into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("name"),
                row.try_get_by_index::<String>(1).expect("sql"),
            )
        })
        .collect()
}

async fn bridge_row_counts(db: &sea_orm::DatabaseConnection) -> Vec<(String, i64)> {
    let mut counts = Vec::with_capacity(BRIDGE_TABLES.len());
    for table in BRIDGE_TABLES {
        let count: i64 = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!("SELECT COUNT(*) FROM `{table}`"),
            ))
            .await
            .expect("count bridge rows")
            .expect("count row")
            .try_get_by_index(0)
            .expect("count value");
        counts.push(((*table).to_string(), count));
    }
    counts
}

async fn seed_harness_rows(db: &sea_orm::DatabaseConnection) {
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_session \
         (bridge_session_id, source, repository_id, session_state, schema_version, \
          last_event_seq, last_acked_seq, created_at, updated_at) \
         VALUES ('h-sess-1', 'deepseek-harness', 'repo-h', 'open', 1, 1, 1, 10, 10)",
    ))
    .await
    .expect("seed harness session");
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_event \
         (bridge_session_id, event_seq, event_type, payload_sha256, payload, created_at) \
         VALUES ('h-sess-1', 1, 'turn/done', 'sha-e1', '{}', 11)",
    ))
    .await
    .expect("seed harness event");
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_operation \
         (operation_id, bridge_session_id, method, params_digest, repository_id, status, created_at) \
         VALUES ('h-op-1', 'h-sess-1', 'checkpoint.create', 'sha-p1', 'repo-h', 'applied', 12)",
    ))
    .await
    .expect("seed harness op");
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_checkpoint \
         (checkpoint_id, bridge_session_id, target_oid, created_at) \
         VALUES ('h-ck-1', 'h-sess-1', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 13)",
    ))
    .await
    .expect("seed harness checkpoint");
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO agent_bridge_link \
         (bridge_session_id, source_type, source_id, target_type, target_id, created_at) \
         VALUES ('h-sess-1', 'checkpoint', 'h-ck-1', 'operation', 'h-op-1', 14)",
    ))
    .await
    .expect("seed harness link");
}

async fn seed_mcp_row(db: &sea_orm::DatabaseConnection) {
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO agent_mcp_session \
         (bridge_session_id, source, repository_id, session_state, schema_version, \
          last_event_seq, last_acked_seq, created_at, updated_at) \
         VALUES ('mcp~actor1', 'mcp', 'repo-m', 'open', 1, 0, 0, 10, 10)",
    ))
    .await
    .expect("seed mcp session");
}

#[cfg(feature = "storage-sqlite")]
async fn config_db_snapshot(
    path: &std::path::Path,
    role: libra::internal::db::schema::DatabaseRole,
) -> (Option<i64>, Vec<String>, String) {
    use sha2::{Digest, Sha256};

    let conn =
        libra::internal::db::establish_connection_for_role(path.to_str().expect("utf8 path"), role)
            .await
            .expect("open config db");
    let receipt = libra::internal::db::schema::current_schema_version_for_role(&conn, role)
        .await
        .expect("read config receipt");
    let tables: Vec<String> = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        ))
        .await
        .expect("list tables")
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("table name"))
        .collect();
    let kv_rows = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, key, value, encrypted FROM config_kv ORDER BY id",
        ))
        .await
        .expect("read config_kv");
    let mut hasher = Sha256::new();
    for row in kv_rows {
        let id: i64 = row.try_get_by_index(0).unwrap_or_default();
        let key: String = row.try_get_by_index(1).unwrap_or_default();
        let val: String = row.try_get_by_index(2).unwrap_or_default();
        let enc: bool = row.try_get_by_index(3).unwrap_or(false);
        hasher.update(format!("{id}|{key}|{val}|{enc}\n").as_bytes());
    }
    conn.close().await.expect("close config db");
    (receipt, tables, hex::encode(hasher.finalize()))
}

#[cfg(feature = "storage-sqlite")]
fn isolated_libra_cmd(
    cwd: &std::path::Path,
    home: &std::path::Path,
    global_db: &std::path::Path,
    system_db: &std::path::Path,
    args: &[&str],
) -> std::process::Command {
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("create config home");
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", system_db)
        .env("LIBRA_STORAGE_BACKEND", "sqlite")
        .env("LANG", "C")
        .env("LC_ALL", "C");
    cmd
}

#[tokio::test]
async fn mcp_tables_created() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db)
        .await
        .expect("builtin migrations apply");
    let found: Vec<String> = tables_with_prefix_sql(&db, "agent_mcp_")
        .await
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let expected: Vec<String> = MCP_TABLES.iter().map(|name| (*name).to_string()).collect();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn harness_table_sql_unchanged() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = full_builtin_runner().expect("runner");
    runner
        .run_pending_up_to(&db, PRE_MCP_STORE_VERSION)
        .await
        .expect("apply pre-MC-03");
    let before = tables_with_prefix_sql(&db, "agent_bridge_").await;
    assert_eq!(before.len(), BRIDGE_TABLES.len());
    let applied = runner
        .run_pending_up_to(&db, MCP_STORE_VERSION)
        .await
        .expect("apply MC-03");
    assert_eq!(applied, vec![MCP_STORE_VERSION]);
    let after_mcp = tables_with_prefix_sql(&db, "agent_bridge_").await;
    assert_eq!(after_mcp, before);
    // Subsequent migrations above MC-03 must also leave `agent_bridge_*` DDL untouched.
    runner
        .run_pending(&db)
        .await
        .expect("apply post-MC-03 migrations");
    let after_tip = tables_with_prefix_sql(&db, "agent_bridge_").await;
    assert_eq!(after_tip, before);
}

#[tokio::test]
async fn harness_rows_unchanged() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = full_builtin_runner().expect("runner");
    runner
        .run_pending_up_to(&db, PRE_MCP_STORE_VERSION)
        .await
        .expect("apply pre-MC-03");
    seed_harness_rows(&db).await;
    let before = bridge_row_counts(&db).await;
    runner.run_pending(&db).await.expect("apply MC-03");
    let after = bridge_row_counts(&db).await;
    assert_eq!(after, before);
    assert!(after.iter().all(|(_, count)| *count == 1));
}

#[tokio::test]
async fn mcp_session_source_check() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db).await.expect("apply");
    let rejected = db
        .execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "INSERT INTO agent_mcp_session \
             (bridge_session_id, source, repository_id, session_state, schema_version, \
              last_event_seq, last_acked_seq, created_at, updated_at) \
             VALUES ('bad-src', 'deepseek-harness', 'repo1', 'open', 1, 0, 0, 0, 0)",
        ))
        .await;
    assert!(
        rejected.is_err(),
        "agent_mcp_session must reject source='deepseek-harness'"
    );
    let accepted = db
        .execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "INSERT INTO agent_mcp_session \
             (bridge_session_id, source, repository_id, session_state, schema_version, \
              last_event_seq, last_acked_seq, created_at, updated_at) \
             VALUES ('mcp~ok', 'mcp', 'repo1', 'open', 1, 0, 0, 0, 0)",
        ))
        .await;
    assert!(
        accepted.is_ok(),
        "agent_mcp_session must accept source='mcp'"
    );
}

#[tokio::test]
async fn mcp_tables_fresh_matches_upgrade() {
    let fresh = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&fresh).await.expect("fresh apply");
    let fresh_sql = tables_with_prefix_sql(&fresh, "agent_mcp_").await;

    let upgraded = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = full_builtin_runner().expect("runner");
    runner
        .run_pending_up_to(&upgraded, PRE_MCP_STORE_VERSION)
        .await
        .expect("pre-upgrade");
    runner.run_pending(&upgraded).await.expect("upgrade");
    let upgraded_sql = tables_with_prefix_sql(&upgraded, "agent_mcp_").await;

    assert_eq!(fresh_sql, upgraded_sql);
    assert_eq!(fresh_sql.len(), MCP_TABLES.len());
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn mcp_migration_interrupted_rolls_back() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let global_db = home.join("global.db");
    let system_db = home.join("system.db");

    let init = isolated_libra_cmd(&repo, &home, &global_db, &system_db, &["init"])
        .output()
        .expect("run init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let db_path = repo.join(".libra").join("libra.db");
    let url = format!("sqlite://{}", db_path.display());
    let conn = Database::connect(&url).await.expect("connect repo db");
    let runner = full_builtin_runner().expect("runner");
    runner
        .rollback_to(&conn, PRE_MCP_STORE_VERSION)
        .await
        .expect("rollback empty MC-03 to pre-upgrade state");
    let before_master = sqlite_master_snapshot(&conn).await;
    let before_versions = schema_versions_snapshot(&conn).await;
    conn.close().await.expect("close before");

    let failed = isolated_libra_cmd(&repo, &home, &global_db, &system_db, &["status"])
        .env("LIBRA_TEST", "1")
        .env(
            "LIBRA_TEST_MIGRATION_FAIL_AFTER",
            MCP_STORE_VERSION.to_string(),
        )
        .output()
        .expect("run status with failpoint");
    assert!(
        !failed.status.success(),
        "migration with failpoint armed must fail and roll back"
    );

    let conn = Database::connect(&url).await.expect("reopen repo db");
    let after_master = sqlite_master_snapshot(&conn).await;
    let after_versions = schema_versions_snapshot(&conn).await;
    conn.close().await.expect("close after");

    assert_eq!(after_master, before_master);
    assert_eq!(after_versions, before_versions);
}

#[tokio::test]
async fn mcp_store_migration_replay_is_idempotent() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    run_builtin_migrations(&db).await.expect("first apply");
    let first_master = sqlite_master_snapshot(&db).await;
    let first_versions = schema_versions_snapshot(&db).await;

    run_builtin_migrations(&db)
        .await
        .expect("second apply must succeed as no-op");
    let second_master = sqlite_master_snapshot(&db).await;
    let second_versions = schema_versions_snapshot(&db).await;

    assert_eq!(second_master, first_master);
    assert_eq!(second_versions, first_versions);
}

#[tokio::test]
async fn mcp_down_refuses_with_rows() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = full_builtin_runner().expect("runner");
    runner
        .run_pending_up_to(&db, MCP_STORE_VERSION)
        .await
        .expect("apply up to MC-03");
    seed_mcp_row(&db).await;

    let result = runner.rollback_to(&db, PRE_MCP_STORE_VERSION).await;
    assert!(
        result.is_err(),
        "down migration must refuse while any agent_mcp_* row exists"
    );
}

#[tokio::test]
async fn mcp_down_keeps_rows() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = full_builtin_runner().expect("runner");
    runner
        .run_pending_up_to(&db, MCP_STORE_VERSION)
        .await
        .expect("apply up to MC-03");
    seed_mcp_row(&db).await;

    let before_master = sqlite_master_snapshot(&db).await;
    let before_versions = schema_versions_snapshot(&db).await;

    let result = runner.rollback_to(&db, PRE_MCP_STORE_VERSION).await;
    assert!(result.is_err(), "down migration must refuse with rows");

    let after_master = sqlite_master_snapshot(&db).await;
    let after_versions = schema_versions_snapshot(&db).await;
    assert_eq!(after_master, before_master);
    assert_eq!(after_versions, before_versions);

    let count: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM agent_mcp_session WHERE bridge_session_id = 'mcp~actor1'",
        ))
        .await
        .expect("query count")
        .expect("count row")
        .try_get_by_index(0)
        .expect("count value");
    assert_eq!(count, 1, "refused down migration must preserve MCP rows");
}

#[tokio::test]
async fn mcp_down_drops_empty_tables() {
    let db = Database::connect("sqlite::memory:").await.expect("connect");
    let runner = full_builtin_runner().expect("runner");
    runner
        .run_pending_up_to(&db, PRE_MCP_STORE_VERSION)
        .await
        .expect("apply pre-upgrade");
    let before_master = sqlite_master_snapshot(&db).await;

    let applied = runner
        .run_pending_up_to(&db, MCP_STORE_VERSION)
        .await
        .expect("apply MC-03");
    assert_eq!(applied, vec![MCP_STORE_VERSION]);
    assert_eq!(
        tables_with_prefix_sql(&db, "agent_mcp_").await.len(),
        MCP_TABLES.len()
    );

    let rolled_back = runner
        .rollback_to(&db, PRE_MCP_STORE_VERSION)
        .await
        .expect("down must succeed when all agent_mcp_* tables are empty");
    assert_eq!(rolled_back, vec![MCP_STORE_VERSION]);
    assert!(tables_with_prefix_sql(&db, "agent_mcp_").await.is_empty());
    assert_eq!(sqlite_master_snapshot(&db).await, before_master);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn mcp_migration_leaves_global_config() {
    use libra::internal::db::{create_database_for_role, schema::DatabaseRole};

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let global_db = home.join("global.db");
    let system_db = home.join("system.db");

    let conn = create_database_for_role(
        global_db.to_str().expect("utf8 path"),
        DatabaseRole::GlobalConfig,
    )
    .await
    .expect("create global config db");
    conn.close().await.expect("close global");

    let before = config_db_snapshot(&global_db, DatabaseRole::GlobalConfig).await;
    let init = isolated_libra_cmd(&repo, &home, &global_db, &system_db, &["init"])
        .output()
        .expect("run init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let after = config_db_snapshot(&global_db, DatabaseRole::GlobalConfig).await;
    assert_eq!(
        after, before,
        "Repository migration 2026120201 must not mutate GlobalConfig"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn mcp_migration_leaves_system_config() {
    use libra::internal::db::{create_database_for_role, schema::DatabaseRole};

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let global_db = home.join("global.db");
    let system_db = home.join("system.db");

    let conn = create_database_for_role(
        system_db.to_str().expect("utf8 path"),
        DatabaseRole::SystemConfig,
    )
    .await
    .expect("create system config db");
    conn.close().await.expect("close system");

    let before = config_db_snapshot(&system_db, DatabaseRole::SystemConfig).await;
    let init = isolated_libra_cmd(&repo, &home, &global_db, &system_db, &["init"])
        .output()
        .expect("run init");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let after = config_db_snapshot(&system_db, DatabaseRole::SystemConfig).await;
    assert_eq!(
        after, before,
        "Repository migration 2026120201 must not mutate SystemConfig"
    );
}
