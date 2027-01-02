#![cfg(feature = "storage-sqlite")]
//! Integration tests for the schema migration runner.
//!
//! Every test runs against an isolated, on-disk SQLite file inside
//! `tempfile::tempdir()` so the cases neither pollute each other nor
//! depend on the embedded canonical bootstrap path.

#[path = "helpers/workspace_sources.rs"]
mod workspace_sources;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    ffi::OsStr,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::Ordering,
    time::Duration,
};

use git_internal::hash::{HashKind, ObjectHash};
use libra::{
    internal::{
        ai::{
            capture::store::{self, CAPTURE_COPY_BATCH, CAPTURE_COPY_BATCH_PEAK},
            history::{agent_sessions_for_commit, link_agent_sessions_to_commit},
        },
        db::{
            self, DatabaseRole, SchemaCompatibility,
            migration::{
                Migration, MigrationError, MigrationRunner, builtin_migrations,
                builtin_runner as all_builtin_runner,
                run_builtin_migrations as run_all_builtin_migrations,
            },
        },
    },
    utils::test::{ConfigDbFixture, ScopedEnvVar},
};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement};
use serial_test::serial;
use tempfile::TempDir;

const CONFIG_ENV: [&str; 5] = [
    "LIBRA_CONFIG_GLOBAL_DB",
    "LIBRA_CONFIG_SYSTEM_DB",
    "HOME",
    "USERPROFILE",
    "XDG_CONFIG_HOME",
];

fn assert_config_db_fixture_env(fixture: &ConfigDbFixture) {
    assert_eq!(
        std::env::var_os(CONFIG_ENV[0]).as_deref(),
        Some(fixture.global_db().as_os_str())
    );
    assert_eq!(
        std::env::var_os(CONFIG_ENV[1]).as_deref(),
        Some(fixture.system_db().as_os_str())
    );
    assert_eq!(
        std::env::var_os(CONFIG_ENV[2]).as_deref(),
        Some(fixture.home().as_os_str())
    );
    assert_eq!(
        std::env::var_os(CONFIG_ENV[3]).as_deref(),
        Some(fixture.home().as_os_str())
    );
    assert_eq!(
        std::env::var_os(CONFIG_ENV[4]).as_deref(),
        Some(fixture.xdg_config_home().as_os_str())
    );
    assert!(fixture.contains(fixture.global_db()));
    assert!(fixture.contains(fixture.system_db()));
}

fn config_db_fixture_return_early() {
    let fixture = ConfigDbFixture::new().expect("create config DB fixture");
    assert_config_db_fixture_env(&fixture);
}

#[test]
#[serial(env)]
fn config_db_fixture_restores_caller_values_after_drop_and_early_return() {
    let sentinels = CONFIG_ENV.map(|key| ScopedEnvVar::set(key, format!("caller-{key}")));
    let expected = CONFIG_ENV.map(std::env::var_os);

    {
        let fixture = ConfigDbFixture::new().expect("create config DB fixture");
        assert_config_db_fixture_env(&fixture);
    }
    for (key, value) in CONFIG_ENV.into_iter().zip(expected.iter()) {
        assert_eq!(&std::env::var_os(key), value);
    }

    config_db_fixture_return_early();
    for (key, value) in CONFIG_ENV.into_iter().zip(expected.iter()) {
        assert_eq!(&std::env::var_os(key), value);
    }
    drop(sentinels);
}

#[test]
#[serial(env)]
fn config_db_fixture_restores_caller_values_after_panic() {
    let sentinels = CONFIG_ENV.map(|key| ScopedEnvVar::set(key, OsStr::new("caller-value")));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let fixture = ConfigDbFixture::new().expect("create config DB fixture");
        assert_config_db_fixture_env(&fixture);
        panic!("exercise fixture unwind");
    }));
    assert!(result.is_err());
    for key in CONFIG_ENV {
        assert_eq!(
            std::env::var_os(key).as_deref(),
            Some(OsStr::new("caller-value"))
        );
    }
    drop(sentinels);
}

#[tokio::test]
#[serial(env)]
async fn config_db_fixture_creates_sqlite_only_beneath_its_root() {
    let fixture = ConfigDbFixture::new().expect("create config DB fixture");
    for path in [fixture.global_db(), fixture.system_db()] {
        let conn = libra::internal::db::create_database(path.to_str().expect("UTF-8 DB path"))
            .await
            .expect("create isolated config database");
        conn.close().await.expect("close isolated config database");
        assert!(path.is_file(), "expected SQLite file at {}", path.display());
        assert!(fixture.contains(path));
    }
}

#[path = "db_migration/branch_convergence.rs"]
mod branch_convergence;
#[path = "db_migration/configuration_barrier.rs"]
mod configuration_barrier;
#[path = "db_migration/branch_convergence/historical_bootstrap.rs"]
mod historical_bootstrap;
#[path = "db_migration/legacy_config.rs"]
mod legacy_config;
#[path = "db_migration/role_scope.rs"]
mod role_scope;

#[cfg(unix)]
#[path = "helpers/config_repair.rs"]
mod repair_support;

#[cfg(all(unix, feature = "test-upgrade"))]
#[test]
fn global_schema_repair_transaction_is_atomic() {
    use repair_support::*;
    for stage in ["after_ledger", "after_barrier"] {
        let fixture = RepairFixture::new();
        let before = rowsets(&fixture.db);
        let (command, checkpoint) = fixture.checkpoint_command(stage);
        let mut child = ChildGuard::spawn(command);
        child.wait_checkpoint(&checkpoint);
        assert_eq!(
            rowsets(&fixture.db),
            before,
            "uncommitted schema must not escape"
        );
        resume(&checkpoint, false);
        let output = child.finish();
        assert!(!output.status.success());
        assert_secret_free(&output);
        assert_eq!(rowsets(&fixture.db), before);
        let backups = fixture.backups();
        assert_eq!(backups.len(), 1);
        assert_eq!(rowsets(&backups[0].join("backup.sqlite")), before);
    }
}

#[cfg(unix)]
#[test]
fn global_schema_repair_writes_configuration_ledger_only() {
    use repair_support::*;
    let fixture = RepairFixture::new();
    let before = rowsets(&fixture.db);
    assert_eq!(data(&fixture.repair())["outcome"], "repaired");
    let mut after = rowsets(&fixture.db);
    after
        .remove("configuration_schema_versions")
        .expect("configuration ledger was added");
    let receipts = after.get_mut("schema_versions").unwrap();
    let mut rows: Vec<serde_json::Value> = serde_json::from_str(receipts).unwrap();
    assert_eq!(rows.len(), 61);
    rows.retain(|row| row[0].as_i64() != Some(i64::MAX));
    assert_eq!(rows.len(), 60);
    *receipts = serde_json::to_string(&rows).unwrap();
    assert_eq!(
        after, before,
        "all business rows and original receipts must survive"
    );
    assert_eq!(
        integer(
            &fixture.db,
            "SELECT COUNT(*) FROM configuration_schema_versions WHERE version=2026090601 AND name='configuration_base'"
        ),
        1
    );
}

#[tokio::test]
async fn configuration_barrier_is_idempotent_and_atomic() {
    configuration_barrier::atomic_barrier().await;
}

#[test]
fn configuration_barrier_has_single_writer_callsite() {
    configuration_barrier::sole_writer();
}

/// Path helper. Returns `(tempdir, sqlite-url)`. The TempDir is held by the
/// caller for the lifetime of the test.
fn fresh_db_url() -> (TempDir, String, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("test.db");
    // sqlite needs the file to exist before connecting.
    std::fs::File::create(&path).expect("touch sqlite file");
    let url = format!("sqlite://{}", path.display());
    (dir, url, path)
}

async fn connect(url: &str) -> DatabaseConnection {
    let mut opts = ConnectOptions::new(url.to_string());
    opts.sqlx_logging(false);
    Database::connect(opts).await.expect("connect")
}

// The migration tests below exercise historical down/up contracts. OL-02 is
// intentionally forward-only, so keep those fixtures on the pre-v2 registry;
// the dedicated operation_schema_v2 target covers the current tip.
fn builtin_runner() -> Result<MigrationRunner, MigrationError> {
    let mut runner = MigrationRunner::new();
    runner.extend(
        builtin_migrations()
            .into_iter()
            .filter(|migration| migration.version < 2026090101),
    )?;
    Ok(runner)
}

async fn run_builtin_migrations(conn: &DatabaseConnection) -> Result<Vec<i64>, MigrationError> {
    builtin_runner()?.run_pending(conn).await
}

/// Every non-down migration SQL file in `sql/migrations/` must be referenced
/// by the migration registry source. An orphan file (like the earlier
/// `2026090801_change_identity_prefix_index.sql`) silently shadows a
/// registration that the runtime never applies, and invites a future version
/// collision with a real migration of the same number.
#[test]
fn every_migration_sql_file_is_referenced_by_the_registry() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let migrations_dir = PathBuf::from(manifest_dir).join("sql/migrations");
    let db_src_dir = PathBuf::from(manifest_dir).join("crates/libra-core/src/internal/db");

    let mut files = std::fs::read_dir(&migrations_dir)
        .expect("read sql/migrations")
        .map(|entry| entry.expect("migration dir entry").file_name())
        .filter(|name| {
            let name = name.to_string_lossy();
            name.ends_with(".sql") && !name.ends_with("_down.sql")
        })
        .map(|name| name.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    files.sort();

    let mut source = String::new();
    let mut stack = vec![db_src_dir];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read db source dir") {
            let entry = entry.expect("db source entry");
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                source.push_str(&std::fs::read_to_string(&path).expect("read db source file"));
            }
        }
    }

    let unreferenced = files
        .into_iter()
        .filter(|file| !source.contains(file.as_str()))
        .collect::<Vec<_>>();
    assert!(
        unreferenced.is_empty(),
        "migration SQL file(s) are not referenced by the registry source in \
         src/internal/db: {unreferenced:?}"
    );
}

// ---------------------------------------------------------------------------
// Builtin runner contract: current runtime migrations are registered
// ---------------------------------------------------------------------------

#[test]
fn builtin_migrations_register_current_schema_migrations() {
    let migrations = builtin_migrations();
    let versions: Vec<i64> = migrations
        .iter()
        .map(|migration| migration.version)
        .collect();
    assert!(versions.windows(2).all(|pair| pair[0] < pair[1]));
    for (version, name) in [
        (2026090101, "operation_v2"),
        (2026090601, "legacy_config_table"),
    ] {
        let migration = migrations
            .iter()
            .find(|migration| migration.version == version)
            .expect("both shipped branch migrations must remain registered");
        assert_eq!(migration.name, name);
    }
    let runner = all_builtin_runner().expect("builtin registry must build clean");
    assert_eq!(runner.len(), migrations.len());
    assert_eq!(runner.max_registered_version(), versions.last().copied());
}

#[tokio::test]
async fn worktree_layout_capability_upgrade_is_metadata_only_and_idempotent() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026101901)
        .await
        .expect("initialize the prior repository schema");
    conn.execute_unprepared(
        "CREATE TABLE worktree_capability_fixture (value TEXT NOT NULL); \
         INSERT INTO worktree_capability_fixture VALUES ('retain old ownership')",
    )
    .await
    .expect("seed existing repository data");

    assert_eq!(
        runner.run_pending_up_to(&conn, 2026101902).await.unwrap(),
        [2026101902]
    );
    assert!(
        runner
            .run_pending_up_to(&conn, 2026101902)
            .await
            .unwrap()
            .is_empty()
    );
    let versions: Vec<i64> = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT version FROM worktree_registry_capability ORDER BY version",
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.try_get_by_index(0).unwrap())
        .collect();
    assert_eq!(versions, [2, 3, 4]);
    let value: String = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT value FROM worktree_capability_fixture",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(value, "retain old ownership");
    assert!(matches!(
        db::schema::inspect_schema_for_connection(&conn, DatabaseRole::Repository)
            .await
            .unwrap(),
        SchemaCompatibility::UpgradeRequired {
            current_version: Some(2026101902),
            latest_version: 2026120601,
        }
    ));
}

#[tokio::test]
async fn worktree_layout_capability_refuses_rollback_before_any_mutation() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    all_builtin_runner()
        .unwrap()
        .run_pending_up_to(&conn, 2026101902)
        .await
        .unwrap();
    let runner = all_builtin_runner().unwrap();
    let error = runner.rollback_to(&conn, 2026092701).await.unwrap_err();
    assert!(matches!(
        error,
        MigrationError::IrreversibleMigration {
            version: 2026101902,
            name: "worktree_layout_capability",
        }
    ));
    assert_eq!(
        runner.current_version_readonly(&conn).await.unwrap(),
        Some(2026101902)
    );
    assert!(table_exists(&conn, "memory_episode").await);
    assert!(table_exists(&conn, "memory_episode_path").await);
    let marker: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM worktree_registry_capability WHERE version = 4",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(
        marker, 1,
        "rollback must preserve the compatibility barrier"
    );
}

#[tokio::test]
async fn worktree_layout_capability_is_present_in_a_fresh_repository() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repository.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();
    assert_eq!(
        db::schema::current_schema_version_for_role(&conn, DatabaseRole::Repository)
            .await
            .unwrap(),
        Some(2026120601)
    );
    conn.close().await.unwrap();
    let reopened =
        db::establish_connection_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
            .await
            .expect("the current binary must reopen the capability-marked repository");
    assert!(table_exists(&reopened, "worktree_registry_capability").await);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn agent_session_commit_schema_is_repository_only_and_forward_only() {
    let version = 2026102201;
    let repository = db::schema::migrations_for_role(DatabaseRole::Repository);
    let commit = repository
        .iter()
        .find(|migration| migration.version == version)
        .expect("agent_session_commit stays registered");
    assert!(commit.down.is_none(), "CX-11 stays forward-only");
    assert_eq!(
        repository.last().map(|migration| migration.version),
        Some(2026120601),
        "RBT-02 pseudo_reference is the repository tip"
    );
    for role in [
        DatabaseRole::GlobalConfig,
        DatabaseRole::SystemConfig,
        DatabaseRole::Derived,
    ] {
        assert!(
            db::schema::migrations_for_role(role)
                .iter()
                .all(|migration| migration.version != version)
        );
    }

    for role in [DatabaseRole::GlobalConfig, DatabaseRole::SystemConfig] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.db");
        let conn = db::create_database_for_role(path.to_str().unwrap(), role)
            .await
            .unwrap();
        assert!(!table_exists(&conn, "agent_session_commit").await);
        assert!(!table_exists(&conn, "schema_versions").await);
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repository.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();
    assert!(table_exists(&conn, "agent_session_commit").await);
    assert_eq!(
        db::schema::current_schema_version_for_role(&conn, DatabaseRole::Repository)
            .await
            .unwrap(),
        Some(2026120601)
    );
    // Verify 2026102201 itself refuses rollback on a DB migrated up to 2026102201
    // (newer forward-only migrations like 2026120102 would otherwise reject first).
    let (_cx_dir, cx_url, _cx_path) = fresh_db_url();
    let cx_conn = connect(&cx_url).await;
    all_builtin_runner()
        .unwrap()
        .run_pending_up_to(&cx_conn, version)
        .await
        .unwrap();
    let error = all_builtin_runner()
        .unwrap()
        .rollback_to(&cx_conn, 2026101902)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        MigrationError::IrreversibleMigration {
            version: 2026102201,
            name: "agent_session_commit"
        }
    ));
    assert!(table_exists(&cx_conn, "agent_session_commit").await);
}

#[tokio::test]
async fn agent_session_commit_dao_is_idempotent_and_rolls_back_failed_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repository.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();
    conn.execute_unprepared(
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state,
            working_dir, started_at, last_event_at)
         VALUES ('codex__one', 'codex', 'one', 'stopped', '/repo', 1, 1),
                ('codex__two', 'codex', 'two', 'stopped', '/repo', 1, 1)",
    )
    .await
    .unwrap();
    let sha1 = ObjectHash::from_bytes_for_kind(HashKind::Sha1, &[0x11; 20]).unwrap();
    let good = vec!["codex__one".to_string(), "codex__two".to_string()];
    let missing = vec![good[0].clone(), "missing".to_string()];
    assert!(
        link_agent_sessions_to_commit(&conn, &missing, sha1)
            .await
            .is_err()
    );
    assert!(
        agent_sessions_for_commit(&conn, sha1)
            .await
            .unwrap()
            .is_empty()
    );

    link_agent_sessions_to_commit(&conn, &good, sha1)
        .await
        .unwrap();
    link_agent_sessions_to_commit(&conn, &good, sha1)
        .await
        .unwrap();
    assert_eq!(agent_sessions_for_commit(&conn, sha1).await.unwrap(), good);
    assert!(
        conn.execute_unprepared(
            "INSERT INTO agent_session_commit (session_id, hash_kind, commit_oid)
             VALUES ('codex__one', 'sha1', 'ABCDEF')"
        )
        .await
        .is_err()
    );
    assert!(
        conn.execute_unprepared(
            "INSERT INTO agent_session_commit (session_id, hash_kind, commit_oid)
             VALUES ('codex__one', 'sha1', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')"
        )
        .await
        .is_err()
    );
    let blake3 = ObjectHash::from_bytes_for_kind(HashKind::Blake3, &[0x22; 32]).unwrap();
    assert!(
        agent_sessions_for_commit(&conn, blake3)
            .await
            .unwrap()
            .is_empty()
    );
    let sha256 = ObjectHash::from_bytes_for_kind(HashKind::Sha256, &[0x22; 32]).unwrap();
    link_agent_sessions_to_commit(&conn, &good[..1], sha256)
        .await
        .unwrap();
    assert_eq!(
        agent_sessions_for_commit(&conn, sha256).await.unwrap(),
        good[..1]
    );
    assert!(
        agent_sessions_for_commit(&conn, blake3)
            .await
            .unwrap()
            .is_empty()
    );
    link_agent_sessions_to_commit(&conn, &good[..1], blake3)
        .await
        .unwrap();
    assert_eq!(
        agent_sessions_for_commit(&conn, blake3).await.unwrap(),
        good[..1]
    );
    assert!(
        link_agent_sessions_to_commit(&conn, &vec!["codex__one".to_string(); 65], sha1)
            .await
            .is_err()
    );
    let mut additional = Vec::new();
    for index in 0..63 {
        let session_id = format!("codex__extra_{index}");
        conn.execute_unprepared(&format!(
            "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state,
                working_dir, started_at, last_event_at)
             VALUES ('{session_id}', 'codex', 'extra_{index}', 'stopped', '/repo', 1, 1)"
        ))
        .await
        .unwrap();
        additional.push(session_id);
    }
    link_agent_sessions_to_commit(&conn, &additional[..61], sha1)
        .await
        .unwrap();
    assert_eq!(
        agent_sessions_for_commit(&conn, sha1).await.unwrap().len(),
        63
    );
    assert!(
        link_agent_sessions_to_commit(&conn, &additional[61..], sha1)
            .await
            .is_err()
    );
    assert_eq!(
        agent_sessions_for_commit(&conn, sha1).await.unwrap().len(),
        63
    );
    conn.execute_unprepared("DELETE FROM agent_session WHERE session_id = 'codex__two'")
        .await
        .unwrap();
    let remaining = agent_sessions_for_commit(&conn, sha1).await.unwrap();
    assert_eq!(remaining.len(), 62);
    assert!(
        remaining
            .iter()
            .any(|candidate| candidate.as_str() == "codex__one")
    );
    assert!(
        !remaining
            .iter()
            .any(|candidate| candidate.as_str() == "codex__two")
    );
}

// ---------------------------------------------------------------------------
// run_pending on a fresh database: applies every registered migration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_pending_applies_all_registered_migrations_on_fresh_db() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "create_widgets",
            up: "CREATE TABLE IF NOT EXISTS widgets (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
            down: Some("DROP TABLE IF EXISTS widgets"),
        })
        .unwrap();
    runner
        .register(Migration {
            version: 2,
            name: "add_widget_index",
            up: "CREATE INDEX IF NOT EXISTS idx_widgets_name ON widgets(name)",
            down: Some("DROP INDEX IF EXISTS idx_widgets_name"),
        })
        .unwrap();

    let applied = runner.run_pending(&conn).await.expect("run_pending");
    assert_eq!(applied, vec![1, 2]);
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(2));

    // Both DDL bodies actually ran.
    assert!(table_exists(&conn, "widgets").await);
    assert!(index_exists(&conn, "idx_widgets_name").await);
    // The runner created its own bookkeeping table.
    assert!(table_exists(&conn, "schema_versions").await);
}

#[tokio::test]
async fn usage_event_session_scope_rollback_refuses_duplicate_event_ids() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply session-scoped event migration");

    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_usage_stats \
         (id, session_id, event_id, provider, model, created_at) VALUES \
         ('usage-a', 'session-a', 'reused-command-id', 'test', 'test-model', '2026-08-04T00:00:00Z'), \
         ('usage-b', 'session-b', 'reused-command-id', 'test', 'test-model', '2026-08-04T00:00:00Z')"
            .to_string(),
    ))
    .await
    .expect("seed valid session-scoped duplicate event IDs");

    let error = runner
        .rollback_to(&conn, 2026080402)
        .await
        .expect_err("rollback must preserve session-scoped usage event identities");
    assert!(
        format!("{error:#}").contains(
            "cannot roll back session-scoped usage event IDs while duplicate event_id values exist"
        ),
        "rollback error must provide collision remediation: {error:#}"
    );
    // `rollback_to` applies each down in its own claim transaction (see
    // `MigrationRunner::rollback_to` phase 2), so the intervening
    // 2026081301 provenance down (empty provenance, no linked HEADs in
    // this fixture) rolls back cleanly BEFORE 2026080403's guard refuses.
    // The migration under test — the session-scope event migration — must
    // remain applied; the runner's partial-plan semantics leave the
    // version at exactly that refused step.
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("read schema version"),
        Some(2026080403),
        "the refused session-scope down must remain applied"
    );
}

#[tokio::test]
async fn runtime_usage_attribution_rollback_refuses_populated_dimensions() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply runtime attribution migration");

    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_usage_stats \
         (id, repo_id, session_id, turn_id, event_id, provider, model, created_at) VALUES \
         ('attributed-usage', 'repo-123', 'session-a', 'tui-local-123', \
          'runtime-turn:tui-local-123', 'test', 'test-model', '2026-08-04T00:00:00Z')"
            .to_string(),
    ))
    .await
    .expect("seed runtime-attributed usage");

    let error = runner
        .rollback_to(&conn, 2026080401)
        .await
        .expect_err("rollback must preserve runtime usage identities");
    assert!(
        format!("{error:#}").contains(
            "cannot roll back runtime usage attribution while repo_id, turn_id, or event_id values exist"
        ),
        "rollback error must provide attribution remediation: {error:#}"
    );
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("read schema version"),
        Some(2026080402),
        "the 2026080403 rollback succeeds, but the attribution guard preserves 2026080402"
    );
}

// ---------------------------------------------------------------------------
// run_pending is idempotent: second call applies nothing
// ---------------------------------------------------------------------------

/// Codex r3 P2: idempotency must hold across **reopen**, not just within a
/// single connection. A real upgrade scenario closes the DB, restarts the
/// process, and reopens — that round-trip is what `schema_versions`
/// existence guards against.
#[tokio::test]
async fn run_pending_is_idempotent_across_connection_reopen() {
    let (_dir, url, _path) = fresh_db_url();

    // First run on connection A.
    {
        let conn = connect(&url).await;
        let mut runner = MigrationRunner::new();
        runner
            .register(Migration {
                version: 42,
                name: "create_reopen_target",
                up: "CREATE TABLE IF NOT EXISTS reopen_target (id INTEGER PRIMARY KEY)",
                down: Some("DROP TABLE IF EXISTS reopen_target"),
            })
            .unwrap();
        let applied = runner.run_pending(&conn).await.unwrap();
        assert_eq!(applied, vec![42]);
    }

    // Second run on a brand new connection + brand new runner. Even
    // though the runner instance is fresh, the `schema_versions` row
    // must persist on disk and the runner must see version 42 already
    // applied.
    let conn = connect(&url).await;
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 42,
            name: "create_reopen_target",
            up: "CREATE TABLE IF NOT EXISTS reopen_target (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS reopen_target"),
        })
        .unwrap();
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(42));
    let applied = runner.run_pending(&conn).await.unwrap();
    assert!(
        applied.is_empty(),
        "reopen run must report no new applies; got {applied:?}"
    );
}

/// Codex r3 P2: a migration whose `up` body executes some DDL statements
/// successfully and then fails on a later statement must leave the
/// database transactionally clean — the partially-created table must NOT
/// remain, and `schema_versions` must be untouched.
#[tokio::test]
async fn failing_partway_through_up_ddl_rolls_back_completed_statements() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "two_statements_one_broken",
            // First statement is valid; second is intentionally invalid.
            // SQLite executes them in the same transaction, so the
            // failure on the second must roll back the first.
            up: "CREATE TABLE IF NOT EXISTS half_baked (id INTEGER PRIMARY KEY); \
                 CREATE TABLE !!! BROKEN DDL",
            down: None,
        })
        .unwrap();

    let err = runner.run_pending(&conn).await.unwrap_err();
    assert!(matches!(err, MigrationError::Database(_)));

    // The transaction-atomicity contract: NEITHER statement should have
    // persisted. The first table must not exist, and schema_versions
    // must remain empty.
    assert!(
        !table_exists(&conn, "half_baked").await,
        "first DDL statement must roll back when the second fails"
    );
    assert_eq!(runner.current_version(&conn).await.unwrap(), None);
}

/// Codex r3 P2: the `name` and `applied_at` columns are not just storage
/// detail — audit / observability code reads them. Pin that they round-trip
/// correctly: `name` must equal what was registered, and `applied_at`
/// must be a parseable RFC3339 timestamp.
#[tokio::test]
async fn run_pending_persists_name_and_parseable_applied_at() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 7,
            name: "create_audit_widgets",
            up: "CREATE TABLE IF NOT EXISTS audit_widgets (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS audit_widgets"),
        })
        .unwrap();
    runner.run_pending(&conn).await.unwrap();

    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT version, name, applied_at FROM schema_versions WHERE version = 7",
        ))
        .await
        .expect("query")
        .expect("row exists");
    let version: i64 = row.try_get_by_index(0).expect("version");
    let name: String = row.try_get_by_index(1).expect("name");
    let applied_at: String = row.try_get_by_index(2).expect("applied_at");

    assert_eq!(version, 7);
    assert_eq!(name, "create_audit_widgets");
    chrono::DateTime::parse_from_rfc3339(&applied_at)
        .expect("applied_at must be a parseable RFC3339 timestamp");
}

#[tokio::test]
async fn run_pending_is_idempotent_when_already_applied() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 7,
            name: "create_things",
            up: "CREATE TABLE IF NOT EXISTS things (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS things"),
        })
        .unwrap();

    let first = runner.run_pending(&conn).await.unwrap();
    assert_eq!(first, vec![7]);

    let second = runner.run_pending(&conn).await.unwrap();
    assert!(
        second.is_empty(),
        "second run must be a no-op; got {second:?}"
    );
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(7));
}

// ---------------------------------------------------------------------------
// run_pending on a legacy DB (pre-CEX-12.5 tables already exist) is safe
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_pending_tolerates_pre_existing_tables_via_idempotent_ddl() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    // Simulate a legacy database that already contains `legacy_widgets`,
    // pre-dating any version tracking.
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "CREATE TABLE legacy_widgets (id INTEGER PRIMARY KEY, kind TEXT NOT NULL)",
    ))
    .await
    .unwrap();

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "ensure_legacy_widgets",
            up: "CREATE TABLE IF NOT EXISTS legacy_widgets (id INTEGER PRIMARY KEY, kind TEXT NOT NULL)",
            down: Some("DROP TABLE IF EXISTS legacy_widgets"),
        })
        .unwrap();

    let applied = runner.run_pending(&conn).await.expect("run_pending");
    // The migration's up-DDL is a no-op against the existing table, but
    // the runner still records it as applied so future versions chain
    // correctly.
    assert_eq!(applied, vec![1]);
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(1));
    assert!(table_exists(&conn, "legacy_widgets").await);
}

// ---------------------------------------------------------------------------
// register validation: duplicate / non-monotonic / out-of-order
// ---------------------------------------------------------------------------

#[test]
fn register_rejects_duplicate_versions() {
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "first",
            up: "",
            down: None,
        })
        .unwrap();
    let err = runner
        .register(Migration {
            version: 1,
            name: "second",
            up: "",
            down: None,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        MigrationError::DuplicateVersion {
            version: 1,
            existing: "first",
            new: "second"
        }
    ));
}

#[test]
fn register_rejects_non_monotonic_versions() {
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 5,
            name: "later",
            up: "",
            down: None,
        })
        .unwrap();
    let err = runner
        .register(Migration {
            version: 3,
            name: "earlier",
            up: "",
            down: None,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        MigrationError::NonMonotonicRegistration {
            prev_version: 5,
            new_version: 3,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Codex r5 P1#4 fix: extend's "stop at first error, retain accepted prefix"
// contract was previously only exercised with a single-element duplicate. A
// real caller passes a longer iterator and trusts that the prefix it accepted
// before the failure is preserved in the runner.
// ---------------------------------------------------------------------------
#[test]
fn extend_preserves_accepted_prefix_when_failing_partway_through() {
    let mut runner = MigrationRunner::new();
    // [v1 ok, v2 ok, v1-again fails non-monotonic (v1 < v2), v3 never tried].
    let err = runner
        .extend(vec![
            Migration {
                version: 1,
                name: "first",
                up: "",
                down: None,
            },
            Migration {
                version: 2,
                name: "second",
                up: "",
                down: None,
            },
            Migration {
                version: 1,
                name: "out_of_order_dup_v1",
                up: "",
                down: None,
            },
            Migration {
                version: 3,
                name: "never_reached",
                up: "",
                down: None,
            },
        ])
        .unwrap_err();
    // The strict-monotonic guard catches the regression as
    // NonMonotonicRegistration (v1 < v2), not DuplicateVersion. Either
    // is a correct rejection of an invalid registration; both still
    // satisfy the "stop at first error" contract.
    assert!(matches!(
        err,
        MigrationError::NonMonotonicRegistration {
            prev_version: 2,
            new_version: 1,
            ..
        }
    ));
    // The accepted prefix (v1, v2) stays in the runner; the failed item
    // and everything after is dropped.
    assert_eq!(runner.len(), 2);
    assert_eq!(runner.max_registered_version(), Some(2));
}

// ---------------------------------------------------------------------------
// Codex r5 P1#5 fix: current_version on a fresh database (table created via
// ensure_schema_versions_table side-effect, no rows) must return Ok(None) —
// not Some(0) or any sentinel. Prior tests only asserted None after a failed
// migration, never on the explicit "table exists, no rows" baseline.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn current_version_returns_none_on_fresh_database_with_empty_schema_versions() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = MigrationRunner::new();
    let version = runner
        .current_version(&conn)
        .await
        .expect("current_version on fresh DB");
    assert_eq!(version, None);
    // current_version's side-effect created the bookkeeping table even
    // though the runner has no migrations registered.
    assert!(table_exists(&conn, "schema_versions").await);
}

// ---------------------------------------------------------------------------
// Codex r5 P1#2 fix: empty-database rollback returns the dedicated variant
// (RollbackOnEmptyDatabase) so callers — and future migrations that may
// legitimately use negative version numbers — can distinguish "nothing to
// roll back" from "rollback target too high" without colliding on a sentinel
// `current = -1`.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn rollback_to_on_empty_database_returns_dedicated_variant() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "never_applied",
            up: "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS t"),
        })
        .unwrap();
    // No run_pending — schema_versions remains empty.
    let err = runner.rollback_to(&conn, 0).await.unwrap_err();
    assert!(
        matches!(err, MigrationError::RollbackOnEmptyDatabase { target: 0 }),
        "expected RollbackOnEmptyDatabase, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// rollback_to: reverse a contiguous range of applied migrations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rollback_to_reverses_in_descending_version_order() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "a",
            up: "CREATE TABLE IF NOT EXISTS a (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS a"),
        })
        .unwrap();
    runner
        .register(Migration {
            version: 2,
            name: "b",
            up: "CREATE TABLE IF NOT EXISTS b (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS b"),
        })
        .unwrap();
    runner
        .register(Migration {
            version: 3,
            name: "c",
            up: "CREATE TABLE IF NOT EXISTS c (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS c"),
        })
        .unwrap();

    runner.run_pending(&conn).await.unwrap();
    assert!(table_exists(&conn, "a").await);
    assert!(table_exists(&conn, "b").await);
    assert!(table_exists(&conn, "c").await);

    // Roll back to version 1: removes b and c in that order.
    let rolled = runner.rollback_to(&conn, 1).await.expect("rollback");
    assert_eq!(rolled, vec![3, 2]);
    assert!(table_exists(&conn, "a").await);
    assert!(!table_exists(&conn, "b").await);
    assert!(!table_exists(&conn, "c").await);
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(1));
}

#[tokio::test]
async fn rollback_to_errors_when_target_is_not_below_current() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "only",
            up: "CREATE TABLE IF NOT EXISTS only_t (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS only_t"),
        })
        .unwrap();
    runner.run_pending(&conn).await.unwrap();

    let err = runner.rollback_to(&conn, 1).await.unwrap_err();
    assert!(matches!(
        err,
        MigrationError::RollbackTargetNotBelowCurrent {
            target: 1,
            current: 1
        }
    ));
}

#[tokio::test]
async fn rollback_to_refuses_irreversible_migration() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "forward_only",
            up: "CREATE TABLE IF NOT EXISTS forward (id INTEGER PRIMARY KEY)",
            down: None,
        })
        .unwrap();
    runner
        .register(Migration {
            version: 2,
            name: "reversible",
            up: "CREATE TABLE IF NOT EXISTS reversible (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS reversible"),
        })
        .unwrap();
    runner.run_pending(&conn).await.unwrap();

    // Rolling back to 0 must traverse migration 1 (forward-only).
    let err = runner.rollback_to(&conn, 0).await.unwrap_err();
    assert!(matches!(
        err,
        MigrationError::IrreversibleMigration {
            version: 1,
            name: "forward_only",
        }
    ));
}

/// Codex r1 P1#8 fix regression guard: when `rollback_to` finds an
/// irreversible migration in its plan, NO `down` DDL must run. Without
/// the pre-validation phase, the runner would have rolled back v3 → v2
/// (reversible) successfully and then errored on v1 (irreversible),
/// leaving the database in an inconsistent state with v3/v2 dropped but
/// v1 still present and the v2/v3 rows removed from `schema_versions`.
#[tokio::test]
async fn rollback_to_runs_no_down_ddl_when_plan_contains_irreversible_migration() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "forward_only",
            up: "CREATE TABLE IF NOT EXISTS forward_t (id INTEGER PRIMARY KEY)",
            down: None,
        })
        .unwrap();
    runner
        .register(Migration {
            version: 2,
            name: "reversible_a",
            up: "CREATE TABLE IF NOT EXISTS reversible_a (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS reversible_a"),
        })
        .unwrap();
    runner
        .register(Migration {
            version: 3,
            name: "reversible_b",
            up: "CREATE TABLE IF NOT EXISTS reversible_b (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS reversible_b"),
        })
        .unwrap();
    runner.run_pending(&conn).await.unwrap();
    assert!(table_exists(&conn, "forward_t").await);
    assert!(table_exists(&conn, "reversible_a").await);
    assert!(table_exists(&conn, "reversible_b").await);

    // Plan for `rollback_to(0)` is [v3, v2, v1]; v1 is irreversible.
    let err = runner.rollback_to(&conn, 0).await.unwrap_err();
    assert!(matches!(
        err,
        MigrationError::IrreversibleMigration {
            version: 1,
            name: "forward_only"
        }
    ));

    // None of the down DDL ran — every table must still exist and the
    // current version must still be 3.
    assert!(table_exists(&conn, "forward_t").await);
    assert!(table_exists(&conn, "reversible_a").await);
    assert!(table_exists(&conn, "reversible_b").await);
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(3));
}

// ---------------------------------------------------------------------------
// Codex r5 P1#6 fix: rollback_to with a target that lies between registered
// versions (or in a registration gap) must still terminate correctly and
// produce a consistent final state, rather than over-rolling-back or
// erroring. The runner's contract is "no migration with version > target
// remains applied"; the highest remaining version becomes the new current,
// even if it's strictly less than target.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn rollback_to_with_target_in_registration_gap_lands_on_lower_version() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "v1",
            up: "CREATE TABLE IF NOT EXISTS gap_v1 (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS gap_v1"),
        })
        .unwrap();
    // Registration gap: no v2.
    runner
        .register(Migration {
            version: 3,
            name: "v3",
            up: "CREATE TABLE IF NOT EXISTS gap_v3 (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE IF EXISTS gap_v3"),
        })
        .unwrap();
    runner.run_pending(&conn).await.unwrap();
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(3));

    // Target = 2 falls in the gap. Plan should contain only v3 (since
    // 3 > 2 and 1 <= 2 stops the iteration). v1 stays applied.
    let rolled = runner.rollback_to(&conn, 2).await.expect("rollback");
    assert_eq!(rolled, vec![3]);
    assert!(
        !table_exists(&conn, "gap_v3").await,
        "v3 down DDL must have run"
    );
    assert!(
        table_exists(&conn, "gap_v1").await,
        "v1 must still be applied — target=2 only requires versions > 2 to roll back"
    );
    // current is now Some(1), not Some(2): no migration was registered or
    // applied at version 2, so the highest applied version drops to 1.
    assert_eq!(runner.current_version(&conn).await.unwrap(), Some(1));
}

// ---------------------------------------------------------------------------
// Codex r5 P1#3 + P1#7 fix: concurrent rollback_to calls must each report
// only the versions THEY owned (won the DELETE race for), with no version
// owned by both callers and no down DDL ever running twice. The DELETE-first
// reorder in apply_down_migration makes this symmetric to run_pending's
// INSERT OR IGNORE concurrency contract.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_rollback_calls_partition_owned_versions_without_double_ddl() {
    let (_dir, url, _path) = fresh_db_url();

    // Setup: apply v1 + v2 against a single connection so the race
    // surface for rollback is `(0, 2]`.
    {
        let conn = connect_with_busy_timeout(&url).await;
        let mut runner = MigrationRunner::new();
        runner
            .register(Migration {
                version: 1,
                name: "rb_v1",
                up: "CREATE TABLE IF NOT EXISTS rb_v1 (id INTEGER PRIMARY KEY)",
                down: Some("DROP TABLE IF EXISTS rb_v1"),
            })
            .unwrap();
        runner
            .register(Migration {
                version: 2,
                name: "rb_v2",
                up: "CREATE TABLE IF NOT EXISTS rb_v2 (id INTEGER PRIMARY KEY)",
                down: Some("DROP TABLE IF EXISTS rb_v2"),
            })
            .unwrap();
        runner.run_pending(&conn).await.unwrap();
    }

    let conn_a = connect_with_busy_timeout(&url).await;
    let conn_b = connect_with_busy_timeout(&url).await;
    let runner_a = build_rollback_runner();
    let runner_b = build_rollback_runner();

    let task_a = tokio::spawn(async move { runner_a.rollback_to(&conn_a, 0).await });
    let task_b = tokio::spawn(async move { runner_b.rollback_to(&conn_b, 0).await });
    let a = task_a.await.expect("task A");
    let b = task_b.await.expect("task B");

    // Tokio may schedule one task only after the other has completed both
    // down migrations. Such a late observer correctly sees an empty registry
    // and preserves rollback_to's dedicated empty-database error contract;
    // normalize that valid serialized outcome to an empty ownership set.
    let completed_or_serialized_empty = |runner: &str, result| match result {
        Ok(versions) => versions,
        Err(MigrationError::RollbackOnEmptyDatabase { target: 0 }) => Vec::new(),
        Err(err) => panic!("{runner} failed unexpectedly: {err}"),
    };
    let a = completed_or_serialized_empty("runner A", a);
    let b = completed_or_serialized_empty("runner B", b);

    // Union must cover {1, 2} exactly; intersection must be empty. A
    // regression that re-ran down DDL would either show duplicates in
    // the union, or surface as an Err on the loser when its DELETE was
    // a no-op but the down DDL hit a non-idempotent SQL state.
    let mut union: Vec<i64> = a.iter().chain(b.iter()).copied().collect();
    union.sort();
    assert_eq!(
        union,
        vec![1, 2],
        "union of owned versions must be exactly {{1,2}}; got A={a:?} B={b:?}"
    );
    let a_set: std::collections::HashSet<i64> = a.iter().copied().collect();
    let b_set: std::collections::HashSet<i64> = b.iter().copied().collect();
    assert!(
        a_set.is_disjoint(&b_set),
        "no version may be owned by both callers; A={a:?} B={b:?}"
    );

    // Both tables are gone (down DDL ran exactly once each) and
    // schema_versions is empty.
    let conn = connect_with_busy_timeout(&url).await;
    assert!(!table_exists(&conn, "rb_v1").await);
    assert!(!table_exists(&conn, "rb_v2").await);
    assert_eq!(count_schema_versions(&conn).await, 0);
}

/// Rollback runner whose down DDL is **intentionally non-idempotent**
/// (Codex r6 P1 fix): `DROP TABLE` without `IF EXISTS` errors with "no
/// such table" if executed twice. Without this, a regression that ran
/// the down DDL on the loser's path would still pass the union /
/// intersection assertions because `DROP TABLE IF EXISTS` is a no-op on
/// missing tables. With a non-idempotent down, the loser's task panics
/// at `.expect("runner B succeeds")` and the test fails — surfacing the
/// exact regression class P1#3 targets.
fn build_rollback_runner() -> MigrationRunner {
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "rb_v1",
            up: "CREATE TABLE IF NOT EXISTS rb_v1 (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE rb_v1"),
        })
        .unwrap();
    runner
        .register(Migration {
            version: 2,
            name: "rb_v2",
            up: "CREATE TABLE IF NOT EXISTS rb_v2 (id INTEGER PRIMARY KEY)",
            down: Some("DROP TABLE rb_v2"),
        })
        .unwrap();
    runner
}

// ---------------------------------------------------------------------------
// Concurrency: two simultaneous run_pending calls against the same DB file
// must converge to a single applied row, with `INSERT OR IGNORE` letting the
// loser report `applied = []` instead of erroring on a UNIQUE conflict.
// (Codex r2 P1 fix: the prior tests only covered single-connection sequential
// runs; this test pins the actual race that P1#2's fix targets.)
// ---------------------------------------------------------------------------

/// Codex r4 P1#1 fix: the prior round's concurrency test was vacuously
/// passing because either runner's internal `current_version` read could
/// see the winner's commit and short-circuit before reaching the INSERT
/// path. This version pre-populates `schema_versions` with a synthetic
/// baseline (`version = 0`) so both runners' `current_version` returns
/// `Some(0)`. Both then proceed to `apply_one_migration` for `version =
/// 1` — the actual race path. Without `INSERT OR IGNORE`, the loser's
/// `INSERT` would raise a UNIQUE-constraint violation and the runner
/// would error; with the fix, the loser reports `applied = []`. Either
/// regression surface fails this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_run_pending_calls_converge_without_unique_violation() {
    let (_dir, url, _path) = fresh_db_url();

    let conn_a = connect_with_busy_timeout(&url).await;
    let conn_b = connect_with_busy_timeout(&url).await;

    // Bootstrap: create `schema_versions` and seed a synthetic baseline
    // row so both runners' internal `current_version` returns `Some(0)`
    // and neither one can short-circuit before the INSERT race for
    // version 1.
    conn_a
        .execute_raw(Statement::from_string(
            conn_a.get_database_backend(),
            "CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)",
        ))
        .await
        .unwrap();
    conn_a
        .execute_raw(Statement::from_sql_and_values(
            conn_a.get_database_backend(),
            "INSERT INTO schema_versions (version, name, applied_at) VALUES (0, 'baseline', '2026-01-01T00:00:00Z')",
            [],
        ))
        .await
        .unwrap();

    let runner_a = build_runner();
    let runner_b = build_runner();

    // Spawn both `run_pending` calls and let the SQLite busy-timeout
    // arbitrate. Both runners' `current_version` returns `Some(0)`,
    // both loop bodies pass the `1 <= 0` short-circuit check, both
    // reach the INSERT path. The loser sees an existing row and
    // `INSERT OR IGNORE` reports `changes() = 0`.
    let task_a = tokio::spawn(async move { runner_a.run_pending(&conn_a).await });
    let task_b = tokio::spawn(async move { runner_b.run_pending(&conn_b).await });
    let a = task_a.await.expect("task A").expect("runner A succeeds");
    let b = task_b.await.expect("task B").expect("runner B succeeds");

    // Exactly one runner reports having applied; the other returns [].
    // A plain-INSERT regression would surface here as
    // `runner B succeeds` panicking on a UNIQUE-violation Result::Err,
    // OR as both runners returning `[1]` (concat = [1, 1] != [1]).
    let totals: Vec<i64> = a.iter().chain(b.iter()).copied().collect();
    assert_eq!(
        totals,
        vec![1],
        "exactly one runner must report version 1 applied; got A={a:?} B={b:?}"
    );

    // schema_versions now has exactly two rows: synthetic baseline + new.
    let conn = connect_with_busy_timeout(&url).await;
    assert!(table_exists(&conn, "race_target").await);
    let row_count = count_schema_versions(&conn).await;
    assert_eq!(
        row_count, 2,
        "schema_versions must have baseline + version-1 = 2 rows; saw {row_count}"
    );
}

fn build_runner() -> MigrationRunner {
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "create_race_target",
            up: "CREATE TABLE IF NOT EXISTS race_target (id INTEGER PRIMARY KEY, payload TEXT)",
            down: Some("DROP TABLE IF EXISTS race_target"),
        })
        .unwrap();
    runner
}

async fn connect_with_busy_timeout(url: &str) -> DatabaseConnection {
    connect_with_busy_timeout_secs(url, 30).await
}

async fn connect_with_busy_timeout_secs(url: &str, secs: u64) -> DatabaseConnection {
    use std::time::Duration;
    let mut opts = ConnectOptions::new(url.to_string());
    opts.sqlx_logging(false);
    // Match the production busy-timeout path so the test exercises the
    // realistic concurrency model.
    opts.map_sqlx_sqlite_opts(move |sqlx_opts| sqlx_opts.busy_timeout(Duration::from_secs(secs)));
    Database::connect(opts).await.expect("connect")
}

async fn count_schema_versions(conn: &DatabaseConnection) -> i64 {
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) FROM schema_versions",
        ))
        .await
        .expect("count")
        .expect("row");
    row.try_get_by_index(0).expect("decode count")
}

// ---------------------------------------------------------------------------
// run_pending atomicity: a failing up-DDL leaves no schema_versions row
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failing_up_migration_leaves_schema_versions_unchanged() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;

    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "broken",
            // Intentionally invalid SQL.
            up: "CREATE TABLE !!! INVALID DDL",
            down: None,
        })
        .unwrap();

    let err = runner.run_pending(&conn).await.unwrap_err();
    assert!(matches!(err, MigrationError::Database(_)));
    // The version row must NOT have been recorded.
    assert_eq!(runner.current_version(&conn).await.unwrap(), None);
}

// ---------------------------------------------------------------------------
// Fresh-init path (`db::create_database`) must create a database that can be
// reopened by `db::establish_connection` without applying implicit migrations.
// This guards both sides of the explicit-upgrade contract: init creates the
// current schema, while ordinary connections only verify compatibility.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fresh_create_database_runs_migrations_just_like_reopen() {
    use libra::internal::db::{create_database, establish_connection};

    // Fresh path: create_database from scratch.
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh_path = fresh_dir.path().join("fresh.db");
    let fresh_path_str = fresh_path.to_str().unwrap();
    let fresh_conn = create_database(fresh_path_str).await.unwrap();
    assert!(
        table_exists(&fresh_conn, "schema_versions").await,
        "fresh create_database must run migrations and create schema_versions"
    );

    // Reopen path: connect to a different freshly created file via
    // establish_connection. Schema must already be current before the
    // connection check runs.
    let reopen_dir = tempfile::tempdir().unwrap();
    let reopen_path = reopen_dir.path().join("reopen.db");
    let reopen_path_str = reopen_path.to_str().unwrap();
    // establish_connection requires the file to exist; touch it via
    // create_database first, then close and reopen.
    let _ = create_database(reopen_path_str).await.unwrap();
    let reopen_conn = establish_connection(reopen_path_str).await.unwrap();
    assert!(
        table_exists(&reopen_conn, "schema_versions").await,
        "establish_connection path must see schema_versions from create_database"
    );

    // Both paths produce identical `schema_versions` shape.
    let fresh_cols = describe_schema_versions(&fresh_conn).await;
    let reopen_cols = describe_schema_versions(&reopen_conn).await;
    assert_eq!(
        fresh_cols, reopen_cols,
        "fresh and reopen paths must produce identical schema_versions shape"
    );
}

#[tokio::test]
async fn establish_connection_auto_upgrades_stale_schema() {
    use libra::internal::db::establish_connection;

    let (_dir, url, path) = fresh_db_url();
    let path_str = path.to_str().unwrap();
    let conn = connect(&url).await;
    historical_bootstrap::initialize(&conn).await;
    builtin_runner().unwrap().run_pending(&conn).await.unwrap();
    historical_bootstrap::assert_pre_v2_history(&conn).await;
    assert!(column_exists(&conn, "operation", "view_id").await);
    assert!(!column_exists(&conn, "operation", "format_version").await);
    conn.close().await.unwrap();

    // Opening the connection now applies any pending migrations automatically,
    // so an out-of-date repository is upgraded in place simply by being opened.
    establish_connection(path_str)
        .await
        .expect("ordinary connect should auto-upgrade a stale schema");

    let raw = connect(&format!("sqlite://{}", path.display())).await;
    let latest = all_builtin_runner()
        .expect("builtin runner builds clean")
        .max_registered_version();
    let current = all_builtin_runner()
        .expect("builtin runner builds clean")
        .current_version_readonly(&raw)
        .await
        .expect("read current version");
    assert_eq!(
        current, latest,
        "connecting should migrate the schema up to the latest registered version"
    );
    assert!(column_exists(&raw, "operation", "format_version").await);
    for table in [
        "legacy_operation",
        "legacy_operation_parent",
        "legacy_operation_view",
        "legacy_operation_view_ref",
        "legacy_operation_view_workspace",
    ] {
        assert!(
            !table_exists(&raw, table).await,
            "OL-15 retirement must remove {table} from the runtime schema"
        );
    }
    assert!(table_exists(&raw, "operation_journal").await);
    assert_eq!(
        raw.query_one_raw(Statement::from_string(
            raw.get_database_backend(),
            "SELECT name FROM schema_versions WHERE version = 2026090101",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<String>(0)
        .unwrap(),
        "operation_v2"
    );
}

async fn describe_schema_versions(conn: &DatabaseConnection) -> Vec<String> {
    let backend = conn.get_database_backend();
    let mut rows = vec![];
    let stream = conn
        .query_all_raw(Statement::from_string(
            backend,
            "PRAGMA table_info(schema_versions)",
        ))
        .await
        .expect("table_info");
    for row in stream {
        let name: String = row.try_get_by_index(1).expect("col name");
        let typ: String = row.try_get_by_index(2).expect("col type");
        rows.push(format!("{name}:{typ}"));
    }
    rows.sort();
    rows
}

// ---------------------------------------------------------------------------
// Builtin wiring: run_builtin_migrations is callable from production code
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_builtin_migrations_applies_current_builtin_registry() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let applied = run_all_builtin_migrations(&conn)
        .await
        .expect("run_builtin_migrations");
    let expected: Vec<i64> = builtin_migrations()
        .iter()
        .map(|migration| migration.version)
        .collect();
    assert_eq!(applied, expected);
    assert!(applied.contains(&2026090101));
    assert!(applied.contains(&2026090601));
    assert!(table_exists(&conn, "schema_versions").await);
    // AG-20 agent_checkpoint_paging: traces_commit probe index (non-unique
    // by design) + keyset pagination indexes.
    assert!(index_exists(&conn, "idx_agent_checkpoint_traces_commit").await);
    assert!(index_exists(&conn, "idx_agent_session_started_paging").await);
    assert!(index_exists(&conn, "idx_agent_checkpoint_created_paging").await);
    assert!(column_exists(&conn, "reference", "worktree_id").await);
    assert!(column_exists(&conn, "reflog", "worktree_id").await);
    assert!(table_exists(&conn, "sparse_view").await);
    assert!(table_exists(&conn, "object_obliteration").await);
    assert!(table_exists(&conn, "layer").await);
    assert!(table_exists(&conn, "layer_path").await);
    assert!(table_exists(&conn, "metadata_kv").await);
    assert!(table_exists(&conn, "working_dirty").await);
    assert!(table_exists(&conn, "working_dirty_meta").await);
    assert!(table_exists(&conn, "revision_ordinal").await);
    assert!(table_exists(&conn, "revision_ordinal_meta").await);
    assert!(table_exists(&conn, "ai_final_decision").await);
    assert!(table_exists(&conn, "automation_log").await);
    assert!(table_exists(&conn, "agent_usage_stats").await);
    assert!(table_exists(&conn, "agent_session").await);
    assert!(table_exists(&conn, "agent_checkpoint").await);
    assert!(table_exists(&conn, "approved_permission").await);
    assert!(column_exists(&conn, "agent_usage_stats", "agent_name").await);
    assert!(index_exists(&conn, "idx_agent_usage_stats_agent_name_provider_model").await);
    assert!(table_exists(&conn, "source_call_log").await);
    assert!(index_exists(&conn, "idx_source_call_log_session").await);
    assert!(column_exists(&conn, "source_call_log", "agent_run_id").await);
    assert!(index_exists(&conn, "idx_source_call_log_agent_run_id").await);
    // lore.md 2.6: the 2026070401 migration folds cherry-pick into the unified
    // `sequence_state` and drops both the cherry_pick_state table and the
    // never-read revert_sequence orphan.
    assert!(!table_exists(&conn, "cherry_pick_state").await);
    assert!(!table_exists(&conn, "revert_sequence").await);
    assert!(table_exists(&conn, "sequence_state").await);
    assert!(table_exists(&conn, "notes").await);
    assert!(index_exists(&conn, "idx_notes_ref").await);
    // plan-20260713 DR-05c-0: per-turn coverage claim/revision gate.
    assert!(table_exists(&conn, "agent_coverage_claim").await);
    assert!(table_exists(&conn, "agent_coverage_revision").await);
    assert!(table_exists(&conn, "agent_coverage_conflict").await);
    assert!(index_exists(&conn, "idx_agent_coverage_claim_logical_key").await);
    assert!(index_exists(&conn, "idx_agent_coverage_claim_session_state").await);
    assert!(index_exists(&conn, "idx_agent_coverage_claim_checkpoint_id").await);
    assert!(index_exists(&conn, "idx_agent_coverage_revision_checkpoint_id").await);
    assert!(index_exists(&conn, "idx_agent_coverage_conflict_observed_at").await);
    // plan-20260713 DR-04b: OpenCode export-bridge job state.
    assert!(table_exists(&conn, "agent_export_job").await);
    assert!(index_exists(&conn, "idx_agent_export_job_session").await);
    assert!(index_exists(&conn, "idx_agent_export_job_ttl").await);
    assert!(index_exists(&conn, "idx_agent_export_job_capture_provider").await);
    // plan-20260713 M4: historical import identity + local erase barrier.
    assert!(table_exists(&conn, "agent_import_identity").await);
    assert!(index_exists(&conn, "idx_agent_import_identity_key").await);
    assert!(index_exists(&conn, "idx_agent_import_identity_capture_provider").await);
    assert!(index_exists(&conn, "idx_agent_session_capture_provider").await);
    assert!(table_exists(&conn, "agent_import_tombstone").await);
    assert!(index_exists(&conn, "idx_agent_import_tombstone_provider").await);
    assert!(index_exists(&conn, "idx_agent_import_tombstone_erased_session").await);
    // plan-20260713 M5: source-scoped subagent content revisions + links.
    assert!(table_exists(&conn, "agent_subagent_content_claim").await);
    assert!(table_exists(&conn, "agent_subagent_content_revision").await);
    assert!(table_exists(&conn, "agent_subagent_link").await);
    assert!(table_exists(&conn, "agent_capture_incarnation").await);
    assert!(table_exists(&conn, "agent_checkpoint_prune_tombstone").await);
    assert!(column_exists(&conn, "agent_session", "sync_revision").await);
    assert!(column_exists(&conn, "agent_checkpoint", "sync_revision").await);
    assert!(column_exists(&conn, "agent_subagent_content_claim", "revision_cursor").await);
    assert!(column_exists(&conn, "agent_subagent_content_claim", "sync_revision").await);
    assert!(column_exists(&conn, "agent_subagent_link", "sync_revision").await);
    assert!(index_exists(&conn, "idx_agent_subagent_content_claim_current").await);
    assert!(index_exists(&conn, "idx_agent_subagent_link_parent_state").await);
    assert!(index_exists(&conn, "idx_agent_checkpoint_prune_tombstone_session").await);
}

#[tokio::test]
async fn agent_subagent_content_up_down_up_and_nonempty_guard() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner.run_pending(&conn).await.expect("M5 up #1");
    assert!(table_exists(&conn, "agent_subagent_content_claim").await);
    assert!(table_exists(&conn, "agent_subagent_content_revision").await);
    assert!(table_exists(&conn, "agent_subagent_link").await);
    assert!(table_exists(&conn, "agent_capture_incarnation").await);
    assert!(table_exists(&conn, "agent_checkpoint_prune_tombstone").await);
    assert!(column_exists(&conn, "agent_checkpoint", "sync_revision").await);

    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY)".to_string(),
    ))
    .await
    .expect("seed minimal ai_thread FK target");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, schema_version
         ) VALUES ('m5-down-session', 'claude_code', 'm5-down-provider',
                   'active', '/tmp', '{}', '{}', 1, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed M5 parent session");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_subagent_content_claim (
            parent_session_id, provider_kind, source_key, content_schema_version,
            state, attempt_digest, attempt_checkpoint_id, owner, lease_expires_at,
            fence_token, created_at, updated_at
         ) VALUES ('m5-down-session', 'claude_code', 'project/session/subagents/a.jsonl',
                   1, 'reserved', 'digest', 'attempt', 'owner', 999999, 1, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed M5 reservation");
    let error = runner
        .rollback_to(&conn, 2026071405)
        .await
        .expect_err("M5 down must preserve active recovery state");
    assert!(
        format!("{error:#}").contains("cannot roll back subagent replication"),
        "unexpected M5 rollback error: {error:#}"
    );
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current M5 version"),
        Some(2026071407)
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM agent_subagent_content_claim".to_string(),
    ))
    .await
    .expect("clear M5 recovery state");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, scope, tree_oid, metadata_blob_oid,
            traces_commit, created_at
         ) VALUES ('m5-link-only-checkpoint', 'm5-down-session', 'subagent',
                   '1111111111111111111111111111111111111111',
                   '2222222222222222222222222222222222222222',
                   '3333333333333333333333333333333333333333', 1)"
            .to_string(),
    ))
    .await
    .expect("seed link-only M5 checkpoint");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_subagent_link (
            content_checkpoint_id, parent_session_id, link_state,
            boundary_checkpoint_id, stable_subagent_id, created_at, updated_at
         ) VALUES ('m5-link-only-checkpoint', 'm5-down-session', 'unresolved',
                   NULL, NULL, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed link-only M5 attribution");
    let error = runner
        .rollback_to(&conn, 2026071405)
        .await
        .expect_err("M5 down must preserve link-only attribution");
    assert!(
        format!("{error:#}").contains("cannot roll back subagent content attribution"),
        "unexpected link-only rollback error: {error:#}"
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM agent_subagent_link".to_string(),
    ))
    .await
    .expect("clear link-only M5 link");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM agent_checkpoint WHERE checkpoint_id = 'm5-link-only-checkpoint'".to_string(),
    ))
    .await
    .expect("clear link-only M5 checkpoint");
    assert_eq!(
        runner
            .run_pending(&conn)
            .await
            .expect("restore 1407 after the 1406 link-only rollback guard"),
        vec![
            2026071407, 2026071901, 2026072101, 2026072201, 2026072301, 2026072302, 2026072303,
            2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502, 2026072901,
            2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005, 2026073101,
            2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint_prune_tombstone (checkpoint_id, session_id, pruned_at)
         VALUES ('m5-pruned', 'm5-down-session', 1)"
            .to_string(),
    ))
    .await
    .expect("seed ordinary prune tombstone");
    let error = runner
        .rollback_to(&conn, 2026071405)
        .await
        .expect_err("M5 down must preserve cloud prune fences");
    assert!(
        format!("{error:#}").contains("cannot roll back subagent replication"),
        "unexpected prune-fence rollback error: {error:#}"
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM agent_checkpoint_prune_tombstone".to_string(),
    ))
    .await
    .expect("clear ordinary prune tombstone");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "UPDATE agent_session SET sync_revision = 2 WHERE session_id = 'm5-down-session'"
            .to_string(),
    ))
    .await
    .expect("advance session cloud generation");
    let error = runner
        .rollback_to(&conn, 2026071405)
        .await
        .expect_err("M5 down must preserve advanced session generations");
    assert!(
        format!("{error:#}").contains("cannot roll back subagent replication"),
        "unexpected session-generation rollback error: {error:#}"
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "UPDATE agent_session SET sync_revision = 1 WHERE session_id = 'm5-down-session'"
            .to_string(),
    ))
    .await
    .expect("reset session generation for clean down/up exercise");
    assert_eq!(
        runner
            .rollback_to(&conn, 2026071405)
            .await
            .expect("M5 down after clearing state"),
        vec![2026071407, 2026071406]
    );
    assert!(!table_exists(&conn, "agent_subagent_content_claim").await);
    assert!(!table_exists(&conn, "agent_capture_incarnation").await);
    assert!(!table_exists(&conn, "agent_checkpoint_prune_tombstone").await);
    assert!(!column_exists(&conn, "agent_session", "sync_revision").await);
    assert!(!column_exists(&conn, "agent_checkpoint", "sync_revision").await);
    assert_eq!(
        runner.run_pending(&conn).await.expect("M5 up #2"),
        vec![
            2026071406, 2026071407, 2026071901, 2026072101, 2026072201, 2026072301, 2026072302,
            2026072303, 2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502,
            2026072901, 2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005,
            2026073101, 2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    assert!(table_exists(&conn, "agent_subagent_content_claim").await);
    assert!(table_exists(&conn, "agent_capture_incarnation").await);
    assert!(table_exists(&conn, "agent_checkpoint_prune_tombstone").await);
    assert!(column_exists(&conn, "agent_session", "sync_revision").await);
    assert!(column_exists(&conn, "agent_checkpoint", "sync_revision").await);
}

/// Early M5 builds applied the immutable 1406 claim/revision/link schema
/// before revision allocation and cloud generations moved to their own
/// migration.  Those repositories must receive 1407 instead of being left
/// with runtime queries against missing columns.
#[tokio::test]
async fn existing_agent_subagent_1406_schema_upgrades_to_replication() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let mut base_runner = MigrationRunner::new();
    base_runner
        .extend(
            builtin_migrations()
                .into_iter()
                .filter(|migration| migration.version <= 2026071406),
        )
        .expect("build immutable 1406 registry");
    base_runner
        .run_pending(&conn)
        .await
        .expect("construct immutable 1406 schema");

    assert!(!column_exists(&conn, "agent_session", "sync_revision").await);
    assert!(!column_exists(&conn, "agent_checkpoint", "sync_revision").await);
    assert!(!column_exists(&conn, "agent_subagent_content_claim", "revision_cursor").await);
    assert!(!column_exists(&conn, "agent_subagent_content_claim", "sync_revision").await);
    assert!(!column_exists(&conn, "agent_subagent_link", "sync_revision").await);
    assert!(!table_exists(&conn, "agent_capture_incarnation").await);
    assert!(!table_exists(&conn, "agent_capture_cloud_base").await);
    assert!(!table_exists(&conn, "agent_checkpoint_prune_tombstone").await);

    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY)".to_string(),
    ))
    .await
    .expect("seed immutable 1406 ai_thread FK target");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, schema_version
         ) VALUES ('m5-compat-session', 'claude_code', 'm5-compat-provider',
                   'active', '/tmp', '{}', '{}', 1, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed immutable 1406 parent session");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, scope, tree_oid, metadata_blob_oid,
            traces_commit, created_at
         ) VALUES ('m5-compat-checkpoint', 'm5-compat-session', 'subagent',
                   '1111111111111111111111111111111111111111',
                   '2222222222222222222222222222222222222222',
                   '3333333333333333333333333333333333333333', 1)"
            .to_string(),
    ))
    .await
    .expect("seed immutable 1406 checkpoint");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_subagent_content_claim (
            parent_session_id, provider_kind, source_key, content_schema_version,
            current_revision, current_checkpoint_id, current_digest, state,
            fence_token, created_at, updated_at
         ) VALUES ('m5-compat-session', 'claude_code', 'source/sha256/compat', 1,
                   3, 'm5-compat-checkpoint', 'digest-3', 'idle', 3, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed immutable 1406 current claim");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_subagent_content_revision (
            parent_session_id, provider_kind, source_key, content_schema_version,
            revision, checkpoint_id, content_digest, source_channel, partial, created_at
         ) VALUES ('m5-compat-session', 'claude_code', 'source/sha256/compat', 1,
                   3, 'm5-compat-checkpoint', 'digest-3', 'import', 0, 1)"
            .to_string(),
    ))
    .await
    .expect("seed immutable 1406 revision");

    let runner = builtin_runner().expect("current builtin runner");
    assert_eq!(
        runner
            .run_pending(&conn)
            .await
            .expect("upgrade immutable 1406 schema"),
        vec![
            2026071407, 2026071901, 2026072101, 2026072201, 2026072301, 2026072302, 2026072303,
            2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502, 2026072901,
            2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005, 2026073101,
            2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    let claim = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT revision_cursor, sync_revision
             FROM agent_subagent_content_claim
             WHERE parent_session_id = 'm5-compat-session'"
                .to_string(),
        ))
        .await
        .expect("read upgraded M5 claim")
        .expect("upgraded M5 claim exists");
    assert_eq!(
        claim
            .try_get_by::<i64, _>("revision_cursor")
            .expect("revision cursor"),
        3
    );
    assert_eq!(
        claim
            .try_get_by::<i64, _>("sync_revision")
            .expect("claim sync revision"),
        1
    );
    assert!(column_exists(&conn, "agent_session", "sync_revision").await);
    assert!(column_exists(&conn, "agent_checkpoint", "sync_revision").await);
    assert!(column_exists(&conn, "agent_subagent_link", "sync_revision").await);
    assert!(table_exists(&conn, "agent_capture_incarnation").await);
    assert!(table_exists(&conn, "agent_capture_cloud_base").await);
    assert!(table_exists(&conn, "agent_checkpoint_prune_tombstone").await);
    assert!(trigger_exists(&conn, "trg_agent_subagent_boundary_delete").await);
}

/// Later M5 development builds had already folded the replication columns
/// into 1406.  The 1407 compatibility migration must probe them instead of
/// issuing duplicate ALTER statements (the shape used by long-lived global
/// config databases during the live gate).
#[tokio::test]
async fn evolved_agent_subagent_1406_columns_upgrade_idempotently() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let mut base_runner = MigrationRunner::new();
    base_runner
        .extend(
            builtin_migrations()
                .into_iter()
                .filter(|migration| migration.version <= 2026071406),
        )
        .expect("build immutable 1406 registry");
    base_runner
        .run_pending(&conn)
        .await
        .expect("construct immutable 1406 schema");
    for alter in [
        "ALTER TABLE agent_session ADD COLUMN sync_revision INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE agent_checkpoint ADD COLUMN sync_revision INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE agent_subagent_content_claim ADD COLUMN revision_cursor INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE agent_subagent_content_claim ADD COLUMN sync_revision INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE agent_subagent_link ADD COLUMN sync_revision INTEGER NOT NULL DEFAULT 1",
    ] {
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            alter.to_string(),
        ))
        .await
        .expect("construct evolved 1406 column shape");
    }
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY)".to_string(),
    ))
    .await
    .expect("seed evolved 1406 ai_thread FK target");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at,
            schema_version, sync_revision
         ) VALUES ('m5-evolved-session', 'claude_code', 'm5-evolved-provider',
                   'active', '/tmp', '{}', '{}', 1, 1, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed evolved 1406 parent session");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, scope, tree_oid, metadata_blob_oid,
            traces_commit, created_at, sync_revision
         ) VALUES ('m5-evolved-checkpoint', 'm5-evolved-session', 'subagent',
                   '1111111111111111111111111111111111111111',
                   '2222222222222222222222222222222222222222',
                   '3333333333333333333333333333333333333333', 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed evolved 1406 checkpoint");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_subagent_content_claim (
            parent_session_id, provider_kind, source_key, content_schema_version,
            current_revision, current_checkpoint_id, current_digest, state,
            fence_token, created_at, updated_at, revision_cursor, sync_revision
         ) VALUES ('m5-evolved-session', 'claude_code', 'source/sha256/evolved', 1,
                   3, 'm5-evolved-checkpoint', 'digest-3', 'idle', 3, 1, 1, 0, 1)"
            .to_string(),
    ))
    .await
    .expect("seed evolved 1406 stale cursor");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_subagent_content_revision (
            parent_session_id, provider_kind, source_key, content_schema_version,
            revision, checkpoint_id, content_digest, source_channel, partial, created_at
         ) VALUES ('m5-evolved-session', 'claude_code', 'source/sha256/evolved', 1,
                   3, 'm5-evolved-checkpoint', 'digest-3', 'import', 0, 1)"
            .to_string(),
    ))
    .await
    .expect("seed evolved 1406 revision");

    let runner = builtin_runner().expect("current builtin runner");
    assert_eq!(
        runner
            .run_pending(&conn)
            .await
            .expect("upgrade evolved 1406 schema"),
        vec![
            2026071407, 2026071901, 2026072101, 2026072201, 2026072301, 2026072302, 2026072303,
            2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502, 2026072901,
            2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005, 2026073101,
            2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    let cursor = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT revision_cursor FROM agent_subagent_content_claim
             WHERE parent_session_id = 'm5-evolved-session'"
                .to_string(),
        ))
        .await
        .expect("read evolved 1406 upgraded cursor")
        .expect("evolved 1406 claim exists")
        .try_get_by::<i64, _>("revision_cursor")
        .expect("decode evolved 1406 upgraded cursor");
    assert_eq!(cursor, 3);
    assert!(table_exists(&conn, "agent_capture_incarnation").await);
    assert!(table_exists(&conn, "agent_capture_cloud_base").await);
    assert!(table_exists(&conn, "agent_checkpoint_prune_tombstone").await);
    assert!(trigger_exists(&conn, "trg_agent_subagent_boundary_delete").await);
}

/// M4 migration gate: both import tables roll back in reverse order and
/// reapply cleanly, while the older export-job schema remains intact.
#[tokio::test]
async fn agent_import_identity_tombstone_up_down_up_round_trip() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");

    runner.run_pending(&conn).await.expect("M4 up #1");
    assert!(table_exists(&conn, "agent_import_identity").await);
    assert!(table_exists(&conn, "agent_import_tombstone").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_session_insert").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_session_update").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_checkpoint_insert").await);

    let rolled = runner
        .rollback_to(&conn, 2026071401)
        .await
        .expect("rollback M4 import migrations");
    assert_eq!(
        rolled,
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401, 2026072304, 2026072303,
            2026072302, 2026072301, 2026072201, 2026072101, 2026071901, 2026071407, 2026071406,
            2026071405, 2026071404, 2026071403, 2026071402
        ]
    );
    assert!(!table_exists(&conn, "agent_import_identity").await);
    assert!(!table_exists(&conn, "agent_import_tombstone").await);
    assert!(!table_exists(&conn, "agent_coverage_conflict").await);
    assert!(!trigger_exists(&conn, "agent_tombstone_block_session_insert").await);
    assert!(!trigger_exists(&conn, "agent_tombstone_block_session_update").await);
    assert!(!trigger_exists(&conn, "agent_tombstone_block_checkpoint_insert").await);
    assert!(table_exists(&conn, "agent_export_job").await);

    let reapplied = runner.run_pending(&conn).await.expect("M4 up #2");
    assert_eq!(
        reapplied,
        vec![
            2026071402, 2026071403, 2026071404, 2026071405, 2026071406, 2026071407, 2026071901,
            2026072101, 2026072201, 2026072301, 2026072302, 2026072303, 2026072304, 2026072401,
            2026072402, 2026072403, 2026072501, 2026072502, 2026072901, 2026072902, 2026073001,
            2026073002, 2026073003, 2026073004, 2026073005, 2026073101, 2026080401, 2026080402,
            2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    assert!(table_exists(&conn, "agent_import_identity").await);
    assert!(table_exists(&conn, "agent_import_tombstone").await);
    assert!(table_exists(&conn, "agent_coverage_conflict").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_session_insert").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_session_update").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_checkpoint_insert").await);
}

/// Repositories that shipped at 2026071403 already have the tombstone table
/// but not the old-writer compatibility triggers. The monotonic follow-up
/// migration must install those triggers instead of relying on edited 1403
/// DDL that MigrationRunner will correctly skip.
#[tokio::test]
async fn existing_agent_tombstone_1403_schema_upgrades_to_compat_barrier() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply current migration registry");
    let rolled = runner
        .rollback_to(&conn, 2026071403)
        .await
        .expect("construct released 1403 schema shape");
    assert_eq!(
        rolled,
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401, 2026072304, 2026072303,
            2026072302, 2026072301, 2026072201, 2026072101, 2026071901, 2026071407, 2026071406,
            2026071405, 2026071404
        ]
    );
    assert!(table_exists(&conn, "agent_import_tombstone").await);
    assert!(!trigger_exists(&conn, "agent_tombstone_block_session_insert").await);
    assert!(!trigger_exists(&conn, "agent_tombstone_block_session_update").await);
    assert!(!trigger_exists(&conn, "agent_tombstone_block_checkpoint_insert").await);

    let applied = runner
        .run_pending(&conn)
        .await
        .expect("upgrade existing 1403 schema");
    assert_eq!(
        applied,
        vec![
            2026071404, 2026071405, 2026071406, 2026071407, 2026071901, 2026072101, 2026072201,
            2026072301, 2026072302, 2026072303, 2026072304, 2026072401, 2026072402, 2026072403,
            2026072501, 2026072502, 2026072901, 2026072902, 2026073001, 2026073002, 2026073003,
            2026073004, 2026073005, 2026073101, 2026080401, 2026080402, 2026080403, 2026081301,
            2026081801, 2026082401
        ]
    );
    assert!(trigger_exists(&conn, "agent_tombstone_block_session_insert").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_session_update").await);
    assert!(trigger_exists(&conn, "agent_tombstone_block_checkpoint_insert").await);
}

#[tokio::test]
async fn agent_import_tombstone_rollback_refuses_nonempty_barrier() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply M4 migrations");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_import_tombstone (
            tombstone_id, agent_kind, provider_session_id, erased_session_id, erased_at
         ) VALUES ('t1', 'claude_code', 'provider-erased', 'claude__provider-erased', 1)"
            .to_string(),
    ))
    .await
    .expect("seed anti-resurrection barrier");

    let error = runner
        .rollback_to(&conn, 2026071402)
        .await
        .expect_err("non-empty tombstone rollback must be irreversible in practice");
    assert!(
        format!("{error:#}").contains("cannot roll back agent tombstones"),
        "unexpected rollback error: {error:#}"
    );
    assert!(table_exists(&conn, "agent_import_tombstone").await);
    let count: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS n FROM agent_import_tombstone".to_string(),
        ))
        .await
        .expect("query tombstone")
        .expect("count row")
        .try_get_by("n")
        .expect("decode count");
    assert_eq!(count, 1, "rollback failure lost tombstone data");
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026071404),
        "failed down migration removed its schema registry row"
    );
}

#[tokio::test]
async fn agent_coverage_conflict_rollback_refuses_nonempty_evidence() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply M4 migrations");
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY)".to_string(),
    ))
    .await
    .expect("seed minimal ai_thread FK target");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, schema_version
         ) VALUES ('conflict-down-session', 'claude_code', 'conflict-down-provider',
                   'active', '/tmp', '{}', '{}', 1, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed conflict session");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO agent_coverage_claim (
            session_id, logical_turn_key, coverage_schema_version,
            coverage_digest, completeness, revision, state, source_channel,
            created_at, updated_at
         ) VALUES ('conflict-down-session', 'turn-1', 1, 'incumbent',
                   'complete', 1, 'conflicted', 'live', 1, 2)"
            .to_string(),
    ))
    .await
    .expect("seed conflicted claim");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO agent_coverage_conflict (
            session_id, logical_turn_key, coverage_schema_version,
            incumbent_revision, incumbent_digest, incumbent_checkpoint_id,
            incoming_digest, incoming_source_channel, incoming_observed_at,
            incoming_canonical_json, incoming_redaction_report_json
         ) VALUES ('conflict-down-session', 'turn-1', 1, 1, 'incumbent', NULL,
                   'challenger', 'live', 2, '[]',
                   '{\"matches\":[],\"bytes_scanned\":0,\"bytes_redacted\":0}')"
            .to_string(),
    ))
    .await
    .expect("seed durable challenger evidence");

    let error = runner
        .rollback_to(&conn, 2026071404)
        .await
        .expect_err("non-empty conflict rollback must refuse evidence loss");
    assert!(
        format!("{error:#}").contains("cannot roll back agent coverage conflicts"),
        "unexpected rollback error: {error:#}"
    );
    assert!(table_exists(&conn, "agent_coverage_conflict").await);
    let count: i64 = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) AS n FROM agent_coverage_conflict".to_string(),
        ))
        .await
        .expect("query conflict evidence")
        .expect("count row")
        .try_get_by("n")
        .expect("decode count");
    assert_eq!(count, 1, "rollback failure lost challenger evidence");
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026071405),
        "failed conflict down migration removed its schema registry row"
    );
}

#[tokio::test]
async fn agent_import_identity_rollback_refuses_nonempty_recovery_state() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply M4 migrations");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_import_identity (
            identity_id, agent_kind, provider_session_id, source_kind, source_id,
            schema_version, next_ordinal, state, created_at, updated_at
         ) VALUES ('identity-down-guard', 'claude_code', 'provider-down-guard',
                   'file', 'relative/source', 1, 0, 'failed', 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed import recovery identity");

    let error = runner
        .rollback_to(&conn, 2026071401)
        .await
        .expect_err("non-empty import identity rollback must refuse data loss");
    assert!(
        format!("{error:#}").contains("cannot roll back agent import identities"),
        "unexpected rollback error: {error:#}"
    );
    assert!(table_exists(&conn, "agent_import_identity").await);
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026071402),
        "failed identity down migration removed its schema registry row"
    );
}

/// M4 schema failure matrix: stable identity, state machine, provider
/// tombstone key, and erased-session lookup key all fail closed.
#[tokio::test]
async fn agent_import_schema_constraints_fail_closed() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_builtin_migrations(&conn)
        .await
        .expect("apply builtin migrations");
    let backend = conn.get_database_backend();
    // This registry-only fixture intentionally does not replay the bootstrap
    // schema, while `agent_session.thread_id` carries a soft FK to ai_thread.
    // Supply the minimal FK target so the rollback-barrier assertions exercise
    // normal foreign-key enforcement instead of disabling it.
    conn.execute_raw(Statement::from_string(
        backend,
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY)".to_string(),
    ))
    .await
    .expect("seed minimal ai_thread FK target");

    let identity_sql = "INSERT INTO agent_import_identity (
        identity_id, agent_kind, provider_session_id, source_kind, source_id,
        schema_version, next_ordinal, state, created_at, updated_at
     ) VALUES (?, 'claude_code', 'provider-1', 'file', 'relative/source', 1, 0, ?, 1, 1)";
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        identity_sql,
        ["identity-1".into(), "discovered".into()],
    ))
    .await
    .expect("seed valid identity");
    assert!(
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            identity_sql,
            ["identity-2".into(), "discovered".into()],
        ))
        .await
        .is_err(),
        "stable import identity key must be unique"
    );
    assert!(
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_import_identity (
                identity_id, agent_kind, provider_session_id, source_kind, source_id,
                schema_version, next_ordinal, state, created_at, updated_at
             ) VALUES ('identity-bad', 'codex', 'provider-2', 'file', 'x', 1, 0,
                       'resurrecting', 1, 1)",
            Vec::<sea_orm::Value>::new(),
        ))
        .await
        .is_err(),
        "unknown import state must violate CHECK"
    );

    let tombstone_sql = "INSERT INTO agent_import_tombstone (
        tombstone_id, agent_kind, provider_session_id, erased_session_id, erased_at
     ) VALUES (?, 'claude_code', ?, ?, 1)";
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, schema_version
         ) VALUES ('session-a', 'claude_code', 'provider-a', 'active', '/tmp',
                   '{}', '{}', 1, 1, 1)"
            .to_string(),
    ))
    .await
    .expect("seed session that will be tombstoned");
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        tombstone_sql,
        ["tomb-1".into(), "provider-a".into(), "session-a".into()],
    ))
    .await
    .expect("seed tombstone");
    assert!(
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            tombstone_sql,
            ["tomb-2".into(), "provider-a".into(), "session-b".into()],
        ))
        .await
        .is_err(),
        "provider tombstone key must be unique"
    );
    assert!(
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            tombstone_sql,
            ["tomb-3".into(), "provider-b".into(), "session-a".into()],
        ))
        .await
        .is_err(),
        "erased session id must remain uniquely classifiable"
    );
    assert!(
        conn.execute_raw(Statement::from_string(
            backend,
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, redaction_report, started_at, last_event_at, schema_version
             ) VALUES ('session-recreated', 'claude_code', 'provider-a', 'active', '/tmp',
                       '{}', '{}', 2, 2, 1)"
                .to_string(),
        ))
        .await
        .is_err(),
        "an older writer must not recreate a tombstoned provider session"
    );
    assert!(
        conn.execute_raw(Statement::from_string(
            backend,
            "UPDATE agent_session SET last_event_at = 2 WHERE session_id = 'session-a'".to_string(),
        ))
        .await
        .is_err(),
        "an older writer must not advance a session after its tombstone"
    );
    assert!(
        conn.execute_raw(Statement::from_string(
            backend,
            "INSERT INTO agent_checkpoint (
                checkpoint_id, session_id, scope, tree_oid, metadata_blob_oid,
                traces_commit, created_at
             ) VALUES ('checkpoint-after-erase', 'session-a', 'committed',
                       'tree', 'metadata', 'commit', 2)"
                .to_string(),
        ))
        .await
        .is_err(),
        "an older writer must not publish a checkpoint after erasure"
    );
}

/// OC-Phase 2 P2.5 regression guard: `approved_permission` survives an
/// up → down → up round-trip cleanly. The down migration drops the table
/// and the index destructively, so a subsequent up must re-create both
/// without colliding on a stale `IF NOT EXISTS`.
#[tokio::test]
async fn approved_permission_up_down_up_round_trip() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner builds clean");

    // Up: full registry applied.
    runner
        .run_pending(&conn)
        .await
        .expect("first up applies cleanly");
    assert!(table_exists(&conn, "approved_permission").await);
    assert!(index_exists(&conn, "idx_approved_permission_project").await);

    // Down: roll approved_permission off again. Newer migrations stacked above
    // it must roll back first, while the older migrations stay applied.
    let rolled = runner
        .rollback_to(&conn, 2026050501)
        .await
        .expect("rollback past approved_permission");
    assert_eq!(
        rolled,
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401, 2026072304, 2026072303,
            2026072302, 2026072301, 2026072201, 2026072101, 2026071901, 2026071407, 2026071406,
            2026071405, 2026071404, 2026071403, 2026071402, 2026071401, 2026071301, 2026070803,
            2026070802, 2026070801, 2026070701, 2026070601, 2026070501, 2026070401, 2026070301,
            2026070202, 2026070201, 2026062301, 2026061401, 2026060801, 2026060401, 2026060201,
            2026053101, 2026052301, 2026050801, 2026050601
        ]
    );
    assert!(
        !table_exists(&conn, "approved_permission").await,
        "down migration must drop the table"
    );
    assert!(
        !index_exists(&conn, "idx_approved_permission_project").await,
        "down migration must drop the index"
    );
    assert!(
        !column_exists(&conn, "agent_usage_stats", "agent_name").await,
        "newer migration down must remove the agent_name column"
    );

    // Up again: re-create the table + indexes with no `IF NOT EXISTS` collision.
    let reapplied = runner
        .run_pending(&conn)
        .await
        .expect("second up reapplies cleanly");
    assert_eq!(
        reapplied,
        vec![
            2026050601, 2026050801, 2026052301, 2026053101, 2026060201, 2026060401, 2026060801,
            2026061401, 2026062301, 2026070201, 2026070202, 2026070301, 2026070401, 2026070501,
            2026070601, 2026070701, 2026070801, 2026070802, 2026070803, 2026071301, 2026071401,
            2026071402, 2026071403, 2026071404, 2026071405, 2026071406, 2026071407, 2026071901,
            2026072101, 2026072201, 2026072301, 2026072302, 2026072303, 2026072304, 2026072401,
            2026072402, 2026072403, 2026072501, 2026072502, 2026072901, 2026072902, 2026073001,
            2026073002, 2026073003, 2026073004, 2026073005, 2026073101, 2026080401, 2026080402,
            2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    assert!(table_exists(&conn, "approved_permission").await);
    assert!(index_exists(&conn, "idx_approved_permission_project").await);
    assert!(column_exists(&conn, "agent_usage_stats", "agent_name").await);
    assert!(index_exists(&conn, "idx_agent_usage_stats_agent_name_provider_model").await);
}

// ---------------------------------------------------------------------------
// 2026072101 rebase_state worktree scope (plan-20260714 Part C W1 §C.4.2)
// ---------------------------------------------------------------------------

/// A database whose `rebase_state` still has a lazy-DDL-era column subset
/// (here the 8-column bootstrap shape: no autosquash / todo_actions /
/// empty_mode) upgrades through `run_builtin_migrations` — the normalize hook
/// fills the missing columns, then the 2026072101 static rebuild re-keys the
/// table by `worktree_id` — with the in-progress row preserved at the MAIN
/// scope (`worktree_id = ''`) and lazy-column defaults applied.
#[tokio::test]
async fn rebase_state_migration_preserves_active_row_from_lazy_shape() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `rebase_state` (
            `id`           INTEGER PRIMARY KEY AUTOINCREMENT,
            `head_name`    TEXT NOT NULL,
            `onto`         TEXT NOT NULL,
            `orig_head`    TEXT NOT NULL,
            `current_head` TEXT NOT NULL,
            `todo`         TEXT NOT NULL,
            `done`         TEXT NOT NULL,
            `stopped_sha`  TEXT
        );"#
        .to_string(),
    ))
    .await
    .expect("legacy 8-column table");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO rebase_state \
         (head_name, onto, orig_head, current_head, todo, done, stopped_sha) \
         VALUES ('refs/heads/main', 'aa11', 'bb22', 'cc33', 'dd44', '', NULL);"
            .to_string(),
    ))
    .await
    .expect("legacy in-progress row");

    run_all_builtin_migrations(&conn).await.expect("migrations");

    assert!(column_exists(&conn, "rebase_state", "worktree_id").await);
    assert!(
        !column_exists(&conn, "rebase_state", "id").await,
        "the AUTOINCREMENT id is retired by the worktree_id re-key"
    );
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, head_name, todo_actions, autosquash, empty_mode \
             FROM rebase_state"
                .to_string(),
        ))
        .await
        .expect("query migrated row")
        .expect("row survives the rebuild");
    let worktree_id: String = row.try_get_by_index(0).expect("worktree_id");
    let head_name: String = row.try_get_by_index(1).expect("head_name");
    let todo_actions: String = row.try_get_by_index(2).expect("todo_actions");
    let autosquash: i64 = row.try_get_by_index(3).expect("autosquash");
    let empty_mode: String = row.try_get_by_index(4).expect("empty_mode");
    assert_eq!(
        worktree_id, "",
        "pre-existing row belongs to the main scope"
    );
    assert_eq!(head_name, "refs/heads/main");
    assert_eq!(todo_actions, "", "lazy-column default filled in");
    assert_eq!(autosquash, 0, "lazy-column default filled in");
    assert_eq!(empty_mode, "keep", "lazy-column default filled in");
}

/// The 2026072101 down migration FAILS CLOSED while a linked worktree's
/// rebase row exists (the legacy single-row schema cannot represent it, so
/// rolling back would silently discard that worktree's rebase). After the
/// linked row is gone, the same rollback succeeds and restores the legacy
/// shape with the main row intact.
#[tokio::test]
async fn rebase_down_migration_rejects_linked_rows() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO rebase_state \
         (worktree_id, head_name, onto, orig_head, current_head, todo, done) \
         VALUES ('', 'refs/heads/main', 'aa', 'bb', 'cc', 'dd', ''), \
                ('wt1234', 'refs/heads/feature', 'ee', 'ff', 'aa', 'bb', '');"
            .to_string(),
    ))
    .await
    .expect("main + linked rows");

    let runner = builtin_runner().expect("builtin runner");
    let err = runner
        .rollback_to(&conn, 2026071901)
        .await
        .expect_err("rollback with a linked rebase row must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the down-guard CHECK: {rendered}"
    );
    // The scoped table survives the refused rollback (txn rolled back).
    assert!(column_exists(&conn, "rebase_state", "worktree_id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM rebase_state WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("finish the linked rebase");
    let rolled = runner
        .rollback_to(&conn, 2026071901)
        .await
        .expect("rollback succeeds once only the main row remains");
    assert_eq!(
        rolled,
        vec![
            2026072402, 2026072401, 2026072304, 2026072303, 2026072302, 2026072301, 2026072201,
            2026072101
        ]
    );
    assert!(column_exists(&conn, "rebase_state", "id").await);
    assert!(!column_exists(&conn, "rebase_state", "worktree_id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT head_name FROM rebase_state".to_string(),
        ))
        .await
        .expect("query restored row")
        .expect("main row survives the rollback");
    let head_name: String = row.try_get_by_index(0).expect("head_name");
    assert_eq!(head_name, "refs/heads/main");
}

/// §C.12 named regression `sequence_migration_preserves_main_active_state`:
/// the UPGRADE direction. A repository that was mid-cherry-pick when it was
/// upgraded must find its sequence exactly where it left it, under the main
/// scope — losing it would mean an interrupted sequence silently becomes "no
/// sequence in progress", with a conflicted tree and nothing to continue.
///
/// The existing `sequence_down_migration_rejects_linked_rows` exercises the
/// DOWN direction from an already-scoped table, which cannot catch this.
#[tokio::test]
async fn sequence_migration_preserves_main_active_state() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");

    // Stop one migration BEFORE the scope rewrite, so the legacy single-row
    // shape (`id INTEGER PRIMARY KEY CHECK (id = 1)`) is what exists.
    runner
        .run_pending_up_to(&conn, 2026071407)
        .await
        .expect("apply up to the pre-scope schema");
    assert!(!column_exists(&conn, "sequence_state", "worktree_id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sequence_state (id, kind, head_name, head_orig, current_oid, todo, payload) \
         VALUES (1, 'cherry_pick', 'refs/heads/main', \
                 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', \
                 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', \
                 'cccccccccccccccccccccccccccccccccccccccc', '{\"signoff\":true}');"
            .to_string(),
    ))
    .await
    .expect("an in-progress cherry-pick in the legacy shape");

    runner.run_pending(&conn).await.expect("upgrade");

    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, kind, head_name, head_orig, current_oid, todo, payload \
             FROM sequence_state"
                .to_string(),
        ))
        .await
        .expect("query the migrated row")
        .expect("the active sequence survives the upgrade");
    let worktree_id: String = row.try_get_by_index(0).expect("worktree_id");
    let kind: String = row.try_get_by_index(1).expect("kind");
    let head_name: String = row.try_get_by_index(2).expect("head_name");
    let head_orig: String = row.try_get_by_index(3).expect("head_orig");
    let current_oid: String = row.try_get_by_index(4).expect("current_oid");
    let todo: String = row.try_get_by_index(5).expect("todo");
    let payload: String = row.try_get_by_index(6).expect("payload");
    assert_eq!(worktree_id, "", "a pre-scope row belongs to main");
    assert_eq!(kind, "cherry_pick");
    assert_eq!(head_name, "refs/heads/main");
    assert_eq!(head_orig, "a".repeat(40));
    assert_eq!(current_oid, "b".repeat(40), "the position is not reset");
    assert_eq!(todo, "c".repeat(40), "the remaining todo is not dropped");
    assert_eq!(payload, "{\"signoff\":true}", "options survive verbatim");
}

/// The 2026071901 down migration FAILS CLOSED while a linked worktree's
/// sequence row exists (the legacy `CHECK(id = 1)` single-row schema cannot
/// represent it, so rolling back would silently discard that worktree's
/// cherry-pick/am/revert sequence). After the linked row is gone, the same
/// rollback succeeds and restores the legacy shape with the main row intact.
#[tokio::test]
async fn sequence_down_migration_rejects_linked_rows() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sequence_state \
         (worktree_id, kind, head_name, head_orig, current_oid, todo) \
         VALUES ('', 'cherry_pick', 'refs/heads/main', 'aa', 'bb', '[]'), \
                ('wt1234', 'revert', 'refs/heads/feature', 'cc', 'dd', '[]');"
            .to_string(),
    ))
    .await
    .expect("main + linked sequence rows");

    let runner = builtin_runner().expect("builtin runner");
    let err = runner
        .rollback_to(&conn, 2026071407)
        .await
        .expect_err("rollback with a linked sequence row must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the down-guard CHECK: {rendered}"
    );
    // The scoped table survives the refused rollback (txn rolled back).
    assert!(column_exists(&conn, "sequence_state", "worktree_id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM sequence_state WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("finish the linked sequence");
    // The runner commits each down migration separately, so the refused
    // attempt already rolled back 2026072301/2026072201/2026072101 before
    // failing closed at 2026071901 — only the guarded one remains.
    let rolled = runner
        .rollback_to(&conn, 2026071407)
        .await
        .expect("rollback succeeds once only the main row remains");
    assert_eq!(
        rolled,
        vec![
            2026072402, 2026072401, 2026072304, 2026072303, 2026072302, 2026072301, 2026072201,
            2026072101, 2026071901
        ]
    );
    assert!(!column_exists(&conn, "sequence_state", "worktree_id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT kind, head_name FROM sequence_state".to_string(),
        ))
        .await
        .expect("query restored row")
        .expect("main row survives the rollback");
    let kind: String = row.try_get_by_index(0).expect("kind");
    let head_name: String = row.try_get_by_index(1).expect("head_name");
    assert_eq!(kind, "cherry_pick");
    assert_eq!(head_name, "refs/heads/main");
}

/// A database whose `bisect_state` still carries the OLDEST lazy shape
/// (before `completed`/`first_parent`/`worktree_id` were ADD COLUMNed) is
/// normalized on connection open and re-keyed by 2026072301: the newest row
/// wins, lands in the main scope, and the lazy defaults are filled in.
#[tokio::test]
async fn bisect_state_migration_preserves_active_row_from_lazy_shape() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `bisect_state` (
            `id`             INTEGER PRIMARY KEY AUTOINCREMENT,
            `orig_head`      TEXT NOT NULL,
            `orig_head_name` TEXT,
            `bad`            TEXT,
            `good`           TEXT NOT NULL,
            `current`        TEXT,
            `skipped`        TEXT,
            `steps`          INTEGER
        );"#
        .to_string(),
    ))
    .await
    .expect("oldest lazy 8-column table");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO bisect_state \
         (orig_head, orig_head_name, bad, good, current, skipped, steps) \
         VALUES ('aa11', 'refs/heads/main', 'bb22', '[\"cc33\"]', 'dd44', '[]', 3), \
                ('ee55', NULL, 'ff66', '[\"aa77\"]', 'bb88', '[]', 2);"
            .to_string(),
    ))
    .await
    .expect("stale + newest lazy rows");

    run_all_builtin_migrations(&conn).await.expect("migrations");

    assert!(column_exists(&conn, "bisect_state", "worktree_id").await);
    assert!(
        !column_exists(&conn, "bisect_state", "id").await,
        "the AUTOINCREMENT id is retired by the worktree_id re-key"
    );
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, orig_head, completed, first_parent FROM bisect_state".to_string(),
        ))
        .await
        .expect("query migrated rows");
    assert_eq!(rows.len(), 1, "newest id wins per scope");
    let worktree_id: String = rows[0].try_get_by_index(0).expect("worktree_id");
    let orig_head: String = rows[0].try_get_by_index(1).expect("orig_head");
    let completed: i64 = rows[0].try_get_by_index(2).expect("completed");
    let first_parent: i64 = rows[0].try_get_by_index(3).expect("first_parent");
    assert_eq!(
        worktree_id, "",
        "pre-existing rows belong to the main scope"
    );
    assert_eq!(orig_head, "ee55", "newest lazy row survives");
    assert_eq!(completed, 0, "lazy-column default filled in");
    assert_eq!(first_parent, 0, "lazy-column default filled in");
}

/// A v0.19.34-era lazy shape (worktree_id already ADD COLUMNed, AUTOINCREMENT
/// id, stale + newest rows in SEVERAL scopes) is re-keyed to exactly one row
/// per scope — the newest id in each scope wins, linked rows included.
#[tokio::test]
async fn bisect_state_migration_keeps_newest_row_per_scope() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `bisect_state` (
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
        );"#
        .to_string(),
    ))
    .await
    .expect("v0.19.34-era lazy full shape");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO bisect_state \
         (orig_head, good, completed, first_parent, worktree_id) \
         VALUES ('main-old', '[]', 1, 0, ''), \
                ('main-new', '[]', 0, 0, ''), \
                ('wt1-old', '[]', 0, 1, 'wt1'), \
                ('wt1-new', '[]', 0, 1, 'wt1'), \
                ('wt2-only', '[]', 0, 0, 'wt2');"
            .to_string(),
    ))
    .await
    .expect("stale + newest rows across three scopes");

    run_builtin_migrations(&conn).await.expect("migrations");

    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, orig_head FROM bisect_state ORDER BY worktree_id".to_string(),
        ))
        .await
        .expect("query migrated rows");
    let survivors: Vec<(String, String)> = rows
        .iter()
        .map(|row| {
            (
                row.try_get_by_index(0).expect("worktree_id"),
                row.try_get_by_index(1).expect("orig_head"),
            )
        })
        .collect();
    assert_eq!(
        survivors,
        vec![
            ("".to_string(), "main-new".to_string()),
            ("wt1".to_string(), "wt1-new".to_string()),
            ("wt2".to_string(), "wt2-only".to_string()),
        ],
        "newest id per scope wins; no scope is dropped"
    );
}

/// Two runners racing `run_pending` on the same fresh database: the version
/// claim happens before the up DDL inside each migration's transaction, so
/// every migration is applied exactly once (RENAME-based rebuilds like
/// 2026072101/2026072301 are not idempotent and must never run twice) and
/// both callers finish without error.
///
/// The race is FORCED deterministically: both racers rendezvous in the
/// runner's post-read gate (`run_pending_with_post_read_gate`), i.e. AFTER
/// each has read the same empty current-version and computed the full
/// pending list, but BEFORE either has claimed anything. Every subsequent
/// version claim is therefore contended by construction — under the old
/// DDL-before-claim order the claim loser re-ran the RENAME rebuilds
/// against already-rebuilt tables and errored deterministically. The
/// path intentionally skips the normalize hooks (raw `builtin_runner` on a
/// fresh database — the rebuild migrations self-provision their input
/// shape), so nothing outside the gate can serialize the racers.
/// Three rounds vary the interleaving of the claims themselves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_run_pending_applies_each_migration_exactly_once() {
    for round in 0..3 {
        let (_dir, url, _path) = fresh_db_url();
        // Contended claims need a long busy-timeout: under full-suite load a
        // winning racer can hold the write lock for >>5s while applying the
        // full registry. Plain `connect` (and a short busy) surfaces
        // SQLITE_BUSY (code 5) before the loser can wait out the winner.
        let conn_a = connect_with_busy_timeout_secs(&url, 60).await;
        let conn_b = connect_with_busy_timeout_secs(&url, 60).await;
        let runner_a = builtin_runner().expect("builtin runner A");
        let runner_b = builtin_runner().expect("builtin runner B");

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let barrier_a = barrier.clone();
        let barrier_b = barrier;
        let race_a = runner_a.run_pending_with_post_read_gate(&conn_a, || async move {
            barrier_a.wait().await;
        });
        let race_b = runner_b.run_pending_with_post_read_gate(&conn_b, || async move {
            barrier_b.wait().await;
        });
        let (applied_a, applied_b) = tokio::join!(race_a, race_b);
        let applied_a = applied_a.expect("racer A succeeds");
        let applied_b = applied_b.expect("racer B succeeds");

        // Each version is owned by exactly one racer.
        let mut all: Vec<i64> = applied_a.iter().chain(applied_b.iter()).copied().collect();
        all.sort_unstable();
        let mut deduped = all.clone();
        deduped.dedup();
        assert_eq!(all, deduped, "round {round}: no version applied twice");

        // The union covers every registered migration, and the rebuilt
        // table is in the re-keyed shape exactly once.
        let runner = builtin_runner().expect("builtin runner");
        assert_eq!(
            all.len(),
            runner.len(),
            "round {round}: union covers the full registry"
        );
        assert!(column_exists(&conn_a, "bisect_state", "worktree_id").await);
        assert!(!column_exists(&conn_a, "bisect_state", "id").await);
        assert!(column_exists(&conn_a, "rebase_state", "worktree_id").await);
    }
}

/// The 2026072301 down migration FAILS CLOSED while a linked worktree's
/// bisect row exists; after the linked session is reset, the rollback
/// succeeds and restores the lazy shape with the main row intact.
#[tokio::test]
async fn bisect_down_migration_rejects_linked_rows() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO bisect_state \
         (worktree_id, orig_head, good, completed, first_parent) \
         VALUES ('', 'aa11', '[\"bb22\"]', 0, 0), \
                ('wt1234', 'cc33', '[\"dd44\"]', 0, 1);"
            .to_string(),
    ))
    .await
    .expect("main + linked bisect rows");

    let runner = builtin_runner().expect("builtin runner");
    let err = runner
        .rollback_to(&conn, 2026072201)
        .await
        .expect_err("rollback with a linked bisect row must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the down-guard CHECK: {rendered}"
    );
    // The re-keyed table survives the refused rollback (txn rolled back).
    assert!(!column_exists(&conn, "bisect_state", "id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM bisect_state WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("reset the linked bisect");
    let rolled = runner
        .rollback_to(&conn, 2026072201)
        .await
        .expect("rollback succeeds once only the main row remains");
    assert_eq!(
        rolled,
        vec![
            2026072402, 2026072401, 2026072304, 2026072303, 2026072302, 2026072301
        ]
    );
    assert!(column_exists(&conn, "bisect_state", "id").await);
    assert!(column_exists(&conn, "bisect_state", "worktree_id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT orig_head, worktree_id FROM bisect_state".to_string(),
        ))
        .await
        .expect("query restored row")
        .expect("main row survives the rollback");
    let orig_head: String = row.try_get_by_index(0).expect("orig_head");
    let worktree_id: String = row.try_get_by_index(1).expect("worktree_id");
    assert_eq!(orig_head, "aa11");
    assert_eq!(worktree_id, "");
}

/// 2026072302 clears legacy dirty-cache rows (rebuildable advisory state —
/// §C.4.1.1 "clear and rescan, never guess the owner") and re-keys the meta
/// singleton to worktree_id.
#[tokio::test]
async fn dirty_migration_clears_advisory_rows_and_rekeys_meta() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `working_dirty` (
            `id`          INTEGER PRIMARY KEY AUTOINCREMENT,
            `path`        TEXT NOT NULL,
            `kind`        TEXT NOT NULL DEFAULT 'unknown',
            `source`      TEXT NOT NULL,
            `marked_at`   TEXT NOT NULL,
            `verified_at` TEXT,
            UNIQUE(`path`, `kind`)
        );"#
        .to_string(),
    ))
    .await
    .expect("legacy rows table");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO working_dirty (path, kind, source, marked_at) \
         VALUES ('f.txt', 'modified', 'scan', '2026-07-01T00:00:00Z');"
            .to_string(),
    ))
    .await
    .expect("legacy row");

    run_builtin_migrations(&conn).await.expect("migrations");

    assert!(column_exists(&conn, "working_dirty", "worktree_id").await);
    assert!(column_exists(&conn, "working_dirty_meta", "worktree_id").await);
    assert!(!column_exists(&conn, "working_dirty_meta", "id").await);
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT path FROM working_dirty".to_string(),
        ))
        .await
        .expect("query");
    assert!(rows.is_empty(), "advisory rows are cleared, not adopted");
}

/// §C.12 named regression. The sibling test above proves the CLEARING rule
/// on a plain legacy database; this one adds the dimension the plan actually
/// names: a repository that HAD a linked worktree. §C.4.1.1's migration rule
/// for rebuildable advisory state is "mark the whole group stale and clear —
/// never guess the owner", so the legacy rows must NOT be attributed to main
/// (the tempting default) just because main is the only scope that can be
/// named. The clearing must also be TARGETED: another worktree-scoped table's
/// linked row is untouched.
#[tokio::test]
async fn legacy_dirty_cache_with_linked_is_invalidated_not_adopted() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");

    // Rewind to just BEFORE the dirty-cache scope migration, so
    // `working_dirty` is back in its legacy repository-global shape while
    // `sequence_state` (an earlier migration) is already scoped.
    let runner = builtin_runner().expect("builtin runner");
    runner
        .rollback_to(&conn, 2026072301)
        .await
        .expect("rollback to the pre-dirty-scope schema");
    assert!(!column_exists(&conn, "working_dirty", "worktree_id").await);

    // Legacy advisory rows + a meta row claiming the cache is authoritative.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO working_dirty (path, kind, source, marked_at) \
         VALUES ('legacy.txt', 'modified', 'scan', '2026-07-01T00:00:00Z');"
            .to_string(),
    ))
    .await
    .expect("legacy dirty row");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO working_dirty_meta (id, state) VALUES (1, 'fresh');".to_string(),
    ))
    .await
    .expect("legacy meta row");
    // LINKED EVIDENCE: a linked-scope row in another advisory table proves
    // this repository had a linked worktree when the legacy cache was
    // written — so main is NOT the only possible owner.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sequence_state \
         (worktree_id, kind, head_name, head_orig, current_oid, todo) \
         VALUES ('wt-linked', 'cherry-pick', 'main', 'aa11', 'bb22', '[]');"
            .to_string(),
    ))
    .await
    .expect("linked evidence row");

    run_builtin_migrations(&conn)
        .await
        .expect("re-apply forward");

    // The whole advisory group is gone — attributed to NO scope, not main.
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, path FROM working_dirty".to_string(),
        ))
        .await
        .expect("query rows");
    assert!(
        rows.is_empty(),
        "legacy rows must be invalidated, never adopted into main scope"
    );
    let meta = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, state FROM working_dirty_meta".to_string(),
        ))
        .await
        .expect("query meta");
    assert!(
        meta.is_empty(),
        "the 'fresh' claim must not survive either — every worktree rescans"
    );

    // ...and the clearing was TARGETED: the linked row in the sibling
    // advisory table is untouched.
    let survivors = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT worktree_id FROM sequence_state WHERE worktree_id = 'wt-linked'".to_string(),
        ))
        .await
        .expect("query sequence_state");
    assert_eq!(
        survivors.len(),
        1,
        "clearing the dirty cache must not touch another scoped table's rows"
    );
}

/// The 2026072302 down migration FAILS CLOSED while linked-scope dirty rows
/// or meta exist; after clearing them the rollback restores the legacy
/// single-row shapes with the main rows intact.
#[tokio::test]
async fn dirty_down_migration_rejects_linked_rows() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO working_dirty (worktree_id, path, kind, source, marked_at) \
         VALUES ('', 'main.txt', 'modified', 'scan', '2026-07-01T00:00:00Z'), \
                ('wt1', 'linked.txt', 'modified', 'scan', '2026-07-01T00:00:00Z');"
            .to_string(),
    ))
    .await
    .expect("main + linked rows");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO working_dirty_meta (worktree_id, state) VALUES ('', 'fresh');".to_string(),
    ))
    .await
    .expect("main meta");

    let runner = builtin_runner().expect("builtin runner");
    let err = runner
        .rollback_to(&conn, 2026072301)
        .await
        .expect_err("rollback with a linked dirty row must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the down-guard CHECK: {rendered}"
    );
    assert!(column_exists(&conn, "working_dirty", "worktree_id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM working_dirty WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("clear linked rows");

    // Second guard branch: a linked META row alone must also fail closed.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO working_dirty_meta (worktree_id, state) VALUES ('wt1', 'fresh');".to_string(),
    ))
    .await
    .expect("linked meta");
    let err = runner
        .rollback_to(&conn, 2026072301)
        .await
        .expect_err("rollback with a linked META row must fail closed");
    assert!(
        format!("{err:?}").contains("CHECK")
            || format!("{err:?}").to_lowercase().contains("constraint"),
        "meta guard CHECK fires"
    );
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM working_dirty_meta WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("clear linked meta");
    let rolled = runner
        .rollback_to(&conn, 2026072301)
        .await
        .expect("rollback succeeds once only main rows remain");
    assert_eq!(rolled, vec![2026072302]);
    assert!(!column_exists(&conn, "working_dirty", "worktree_id").await);
    assert!(column_exists(&conn, "working_dirty_meta", "id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT path FROM working_dirty".to_string(),
        ))
        .await
        .expect("query")
        .expect("main row survives");
    let path: String = row.try_get_by_index(0).expect("path");
    assert_eq!(path, "main.txt");
}

/// 2026072303 re-keys `layer`/`layer_path` per worktree. Layer ownership is
/// NOT rebuildable (§C.4.1.1), so legacy global rows are ADOPTED to the main
/// scope ('') — permitted because the guard proved no linked worktree exists.
#[tokio::test]
async fn layer_migration_adopts_main_rows_without_linked_evidence() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    // Pre-create the legacy shapes with rows: 2026070501's CREATE IF NOT
    // EXISTS skips them, and 2026072303 must rebuild + adopt.
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `layer` (
            `id`         INTEGER PRIMARY KEY AUTOINCREMENT,
            `name`       TEXT NOT NULL UNIQUE,
            `source`     TEXT NOT NULL,
            `priority`   INTEGER NOT NULL DEFAULT 0,
            `enabled`    INTEGER NOT NULL DEFAULT 1,
            `created_at` TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            `updated_at` TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );"#
        .to_string(),
    ))
    .await
    .expect("legacy layer table");
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `layer_path` (
            `id`              INTEGER PRIMARY KEY AUTOINCREMENT,
            `layer_name`      TEXT NOT NULL,
            `path`            TEXT NOT NULL UNIQUE,
            `content_hash`    TEXT NOT NULL,
            `materialized_at` TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );"#
        .to_string(),
    ))
    .await
    .expect("legacy layer_path table");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO layer (name, source, priority, enabled) VALUES ('ov', '/src/ov', 3, 1);"
            .to_string(),
    ))
    .await
    .expect("legacy layer row");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO layer_path (layer_name, path, content_hash) \
         VALUES ('ov', 'dir/f.txt', 'hash1');"
            .to_string(),
    ))
    .await
    .expect("legacy path row");

    run_builtin_migrations(&conn).await.expect("migrations");

    assert!(column_exists(&conn, "layer", "worktree_id").await);
    assert!(column_exists(&conn, "layer_path", "worktree_id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, name, source, priority FROM layer".to_string(),
        ))
        .await
        .expect("query")
        .expect("adopted layer row");
    let scope: String = row.try_get_by_index(0).expect("worktree_id");
    let name: String = row.try_get_by_index(1).expect("name");
    let source: String = row.try_get_by_index(2).expect("source");
    let priority: i64 = row.try_get_by_index(3).expect("priority");
    assert_eq!((scope.as_str(), name.as_str()), ("", "ov"));
    assert_eq!((source.as_str(), priority), ("/src/ov", 3));
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, path, content_hash FROM layer_path".to_string(),
        ))
        .await
        .expect("query")
        .expect("adopted path row");
    let scope: String = row.try_get_by_index(0).expect("worktree_id");
    let path: String = row.try_get_by_index(1).expect("path");
    assert_eq!((scope.as_str(), path.as_str()), ("", "dir/f.txt"));
}

/// 2026072303 FAILS CLOSED when legacy global layer rows coexist with linked
/// worktree evidence (a linked HEAD row): ownership must not be guessed —
/// the user unapplies/removes from the owning worktree first (§C.4.1.1).
#[tokio::test]
async fn legacy_layer_rows_with_linked_fail_migration() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");
    run_builtin_migrations(&conn).await.expect("migrations");
    // Re-open the legacy window: roll back ONLY 2026072303 (its empty tables
    // pass the down guard), then plant legacy rows + linked HEAD evidence.
    assert_eq!(
        runner
            .rollback_to(&conn, 2026072302)
            .await
            .expect("rollback layer scope"),
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401, 2026072304, 2026072303
        ]
    );
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO layer (name, source) VALUES ('ov', '/src/ov');".to_string(),
    ))
    .await
    .expect("legacy layer row");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO reference (name, kind, `commit`, worktree_id) \
         VALUES (NULL, 'Head', 'aa11', 'wt1');"
            .to_string(),
    ))
    .await
    .expect("linked HEAD evidence");

    let err = runner
        .run_pending(&conn)
        .await
        .expect_err("legacy rows + linked evidence must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the adopt guard CHECK: {rendered}"
    );
    // Nothing was claimed or rebuilt: the legacy shape and row survive.
    assert!(!column_exists(&conn, "layer", "worktree_id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT name FROM layer".to_string(),
        ))
        .await
        .expect("query")
        .expect("legacy row untouched");
    let name: String = row.try_get_by_index(0).expect("name");
    assert_eq!(name, "ov");

    // After the user clears the ambiguity (here: the linked evidence goes
    // away), the migration applies and adopts to main.
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM reference WHERE worktree_id = 'wt1';".to_string(),
    ))
    .await
    .expect("clear linked evidence");
    assert_eq!(
        runner.run_pending(&conn).await.expect("retry succeeds"),
        vec![
            2026072303, 2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502,
            2026072901, 2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005,
            2026073101, 2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT worktree_id FROM layer WHERE name = 'ov'".to_string(),
        ))
        .await
        .expect("query")
        .expect("adopted row");
    let scope: String = row.try_get_by_index(0).expect("worktree_id");
    assert_eq!(scope, "");
}

/// The 2026072303 down migration FAILS CLOSED while linked-scope layer rows
/// exist (dropping them would make overlay files committable); after the
/// linked scopes are explicitly cleared it restores the legacy shapes with
/// the main rows intact.
#[tokio::test]
async fn layer_down_migration_rejects_linked_rows() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO layer (worktree_id, name, source) \
         VALUES ('', 'ov', '/src/main'), ('wt1', 'ov', '/src/linked');"
            .to_string(),
    ))
    .await
    .expect("main + linked rows");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO layer_path (worktree_id, layer_name, path, content_hash) \
         VALUES ('', 'ov', 'main.txt', 'h1');"
            .to_string(),
    ))
    .await
    .expect("main path row");

    let runner = builtin_runner().expect("builtin runner");
    let err = runner
        .rollback_to(&conn, 2026072302)
        .await
        .expect_err("rollback with a linked layer row must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the down-guard CHECK: {rendered}"
    );
    assert!(column_exists(&conn, "layer", "worktree_id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM layer WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("clear linked layer row");

    // Second guard branch: a linked PATH row alone must also fail closed.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO layer_path (worktree_id, layer_name, path, content_hash) \
         VALUES ('wt1', 'ov', 'linked.txt', 'h2');"
            .to_string(),
    ))
    .await
    .expect("linked path row");
    let err = runner
        .rollback_to(&conn, 2026072302)
        .await
        .expect_err("rollback with a linked layer_path row must fail closed");
    assert!(
        format!("{err:?}").contains("CHECK")
            || format!("{err:?}").to_lowercase().contains("constraint"),
        "path guard CHECK fires"
    );
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM layer_path WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("clear linked path row");

    let rolled = runner
        .rollback_to(&conn, 2026072302)
        .await
        .expect("rollback succeeds once only main rows remain");
    assert_eq!(rolled, vec![2026072303]);
    assert!(!column_exists(&conn, "layer", "worktree_id").await);
    assert!(!column_exists(&conn, "layer_path", "worktree_id").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT name, source FROM layer".to_string(),
        ))
        .await
        .expect("query")
        .expect("main row survives");
    let name: String = row.try_get_by_index(0).expect("name");
    let source: String = row.try_get_by_index(1).expect("source");
    assert_eq!((name.as_str(), source.as_str()), ("ov", "/src/main"));
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn table_exists(conn: &DatabaseConnection, name: &str) -> bool {
    let backend = conn.get_database_backend();
    conn.query_one_raw(Statement::from_sql_and_values(
        backend,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
        [name.into()],
    ))
    .await
    .expect("query")
    .is_some()
}

async fn index_exists(conn: &DatabaseConnection, name: &str) -> bool {
    let backend = conn.get_database_backend();
    conn.query_one_raw(Statement::from_sql_and_values(
        backend,
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ? LIMIT 1",
        [name.into()],
    ))
    .await
    .expect("query")
    .is_some()
}

async fn trigger_exists(conn: &DatabaseConnection, name: &str) -> bool {
    conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT 1 AS one FROM sqlite_master WHERE type = 'trigger' AND name = ?",
        [name.into()],
    ))
    .await
    .expect("query sqlite_master trigger")
    .is_some()
}

async fn column_exists(conn: &DatabaseConnection, table: &str, column: &str) -> bool {
    let backend = conn.get_database_backend();
    let escaped_table = table.replace('`', "``");
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            format!("PRAGMA table_info(`{escaped_table}`)"),
        ))
        .await
        .expect("table_info");
    rows.iter().any(|row| {
        let name: String = row.try_get_by_index(1).expect("column name");
        name == column
    })
}

/// 2026072304 re-keys `sparse_view` per worktree and projects the legacy
/// `sparse.enabled` `config_kv` key into `sparse_view_meta` — legacy
/// patterns/toggle adopt to the main scope ('') when no linked worktree
/// exists, and the retired config key is removed.
#[tokio::test]
async fn sparse_migration_adopts_main_state_without_linked_evidence() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    // Pre-create the legacy shape with rows + the legacy config toggle:
    // 2026070701's CREATE IF NOT EXISTS skips the table, and 2026072304
    // must rebuild + adopt + project.
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `sparse_view` (
            `id`      INTEGER PRIMARY KEY AUTOINCREMENT,
            `pattern` TEXT NOT NULL,
            `ordinal` INTEGER NOT NULL
        );"#
        .to_string(),
    ))
    .await
    .expect("legacy sparse table");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sparse_view (pattern, ordinal) VALUES ('src/**', 0), ('!src/gen/**', 1);"
            .to_string(),
    ))
    .await
    .expect("legacy patterns");
    conn.execute_raw(Statement::from_string(
        backend,
        r#"CREATE TABLE `config_kv` (
            `id` INTEGER PRIMARY KEY AUTOINCREMENT,
            `key` TEXT NOT NULL,
            `value` TEXT NOT NULL,
            `encrypted` INTEGER NOT NULL DEFAULT 0
        );"#
        .to_string(),
    ))
    .await
    .expect("config_kv table");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO config_kv (key, value) VALUES ('sparse.enabled', 'true');".to_string(),
    ))
    .await
    .expect("legacy toggle");

    run_builtin_migrations(&conn).await.expect("migrations");

    assert!(column_exists(&conn, "sparse_view", "worktree_id").await);
    assert!(table_exists(&conn, "sparse_view_meta").await);
    let rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT worktree_id, pattern FROM sparse_view ORDER BY ordinal".to_string(),
        ))
        .await
        .expect("query");
    let adopted: Vec<(String, String)> = rows
        .iter()
        .map(|row| {
            (
                row.try_get_by_index(0).expect("scope"),
                row.try_get_by_index(1).expect("pattern"),
            )
        })
        .collect();
    assert_eq!(
        adopted,
        vec![
            ("".to_string(), "src/**".to_string()),
            ("".to_string(), "!src/gen/**".to_string())
        ]
    );
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT enabled FROM sparse_view_meta WHERE worktree_id = ''".to_string(),
        ))
        .await
        .expect("query")
        .expect("projected toggle");
    let enabled: i32 = row.try_get_by_index(0).expect("enabled");
    assert_eq!(enabled, 1, "truthy legacy toggle projected as enabled");
    let leftover = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) FROM config_kv WHERE key = 'sparse.enabled'".to_string(),
        ))
        .await
        .expect("query")
        .expect("row");
    let count: i64 = leftover.try_get_by_index(0).expect("count");
    assert_eq!(count, 0, "the legacy config key is retired");
}

/// 2026072304 follows `ConfigKv::get` last-wins semantics for the legacy
/// toggle: with duplicate `sparse.enabled` rows, only the HIGHEST-id value
/// counts — a stale earlier `true` under a later `false` projects as
/// DISABLED and does not count as legacy-enabled state for the guard, so
/// the migration proceeds even alongside linked worktree evidence.
#[tokio::test]
async fn sparse_migration_projects_last_wins_toggle() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");
    run_builtin_migrations(&conn).await.expect("migrations");
    assert_eq!(
        runner
            .rollback_to(&conn, 2026072303)
            .await
            .expect("rollback sparse scope"),
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401, 2026072304
        ]
    );
    // Duplicate legacy rows: stale `true` (lower id) then effective `false`
    // (higher id) — `ConfigKv::get` reads the LAST one. Plus linked HEAD
    // evidence: since the effective toggle is falsy and there are no
    // patterns, there is NO legacy-enabled state and the guard must pass.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO config_kv (key, value) VALUES ('sparse.enabled', 'true');".to_string(),
    ))
    .await
    .expect("stale truthy row");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO config_kv (key, value) VALUES ('sparse.enabled', 'false');".to_string(),
    ))
    .await
    .expect("effective falsy row");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO reference (name, kind, `commit`, worktree_id) \
         VALUES (NULL, 'Head', 'aa11', 'wt1');"
            .to_string(),
    ))
    .await
    .expect("linked HEAD evidence");

    assert_eq!(
        runner
            .run_pending(&conn)
            .await
            .expect("falsy effective toggle does not trip the guard"),
        vec![
            2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502, 2026072901,
            2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005, 2026073101,
            2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT enabled FROM sparse_view_meta WHERE worktree_id = ''".to_string(),
        ))
        .await
        .expect("query")
        .expect("projected toggle");
    let enabled: i32 = row.try_get_by_index(0).expect("enabled");
    assert_eq!(enabled, 0, "last-wins falsy value projects as disabled");
}

/// 2026072304 FAILS CLOSED when legacy sparse state (patterns OR a truthy
/// toggle) coexists with linked worktree evidence — ownership must not be
/// guessed, and patterns are never copied to every worktree (§C.4.1.1).
#[tokio::test]
async fn legacy_sparse_state_with_linked_requires_adopt_or_clear() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");
    run_builtin_migrations(&conn).await.expect("migrations");
    // Re-open the legacy window: roll back ONLY 2026072304 (its empty
    // tables pass the down guard), then plant a truthy legacy toggle plus
    // linked HEAD evidence — the toggle ALONE (no patterns) must trip the
    // guard too.
    assert_eq!(
        runner
            .rollback_to(&conn, 2026072303)
            .await
            .expect("rollback sparse scope"),
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401, 2026072304
        ]
    );
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO config_kv (key, value) VALUES ('sparse.enabled', 'true');".to_string(),
    ))
    .await
    .expect("legacy toggle");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO reference (name, kind, `commit`, worktree_id) \
         VALUES (NULL, 'Head', 'aa11', 'wt1');"
            .to_string(),
    ))
    .await
    .expect("linked HEAD evidence");

    let err = runner
        .run_pending(&conn)
        .await
        .expect_err("legacy toggle + linked evidence must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the adopt guard CHECK: {rendered}"
    );
    assert!(!column_exists(&conn, "sparse_view", "worktree_id").await);

    // Clearing the ambiguity (dropping the legacy toggle) lets the retry
    // apply; no meta row is projected for a state-less repo... except the
    // config row existed, so the main row records disabled-after-clear.
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM config_kv WHERE key = 'sparse.enabled';".to_string(),
    ))
    .await
    .expect("clear legacy toggle");
    assert_eq!(
        runner.run_pending(&conn).await.expect("retry succeeds"),
        vec![
            2026072304, 2026072401, 2026072402, 2026072403, 2026072501, 2026072502, 2026072901,
            2026072902, 2026073001, 2026073002, 2026073003, 2026073004, 2026073005, 2026073101,
            2026080401, 2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    assert!(column_exists(&conn, "sparse_view", "worktree_id").await);
}

/// The 2026072304 down migration FAILS CLOSED while linked-scope rows exist
/// (patterns or a meta row); after clearing them it restores the legacy
/// shape and re-projects the main toggle back into `config_kv`.
#[tokio::test]
async fn sparse_down_migration_rejects_linked_rows() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sparse_view (worktree_id, pattern, ordinal) \
         VALUES ('', 'main/**', 0), ('wt1', 'linked/**', 0);"
            .to_string(),
    ))
    .await
    .expect("main + linked patterns");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sparse_view_meta (worktree_id, enabled) VALUES ('', 1);".to_string(),
    ))
    .await
    .expect("main toggle");

    let runner = builtin_runner().expect("builtin runner");
    let err = runner
        .rollback_to(&conn, 2026072303)
        .await
        .expect_err("rollback with a linked pattern row must fail closed");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "failure comes from the down-guard CHECK: {rendered}"
    );
    assert!(column_exists(&conn, "sparse_view", "worktree_id").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM sparse_view WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("clear linked pattern");

    // Second guard branch: a linked META row alone must also fail closed.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sparse_view_meta (worktree_id, enabled) VALUES ('wt1', 0);".to_string(),
    ))
    .await
    .expect("linked meta row");
    let err = runner
        .rollback_to(&conn, 2026072303)
        .await
        .expect_err("rollback with a linked meta row must fail closed");
    assert!(
        format!("{err:?}").contains("CHECK")
            || format!("{err:?}").to_lowercase().contains("constraint"),
        "meta guard CHECK fires"
    );
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM sparse_view_meta WHERE worktree_id <> '';".to_string(),
    ))
    .await
    .expect("clear linked meta");

    let rolled = runner
        .rollback_to(&conn, 2026072303)
        .await
        .expect("rollback succeeds once only main rows remain");
    assert_eq!(rolled, vec![2026072304]);
    assert!(!column_exists(&conn, "sparse_view", "worktree_id").await);
    assert!(!table_exists(&conn, "sparse_view_meta").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT value FROM config_kv WHERE key = 'sparse.enabled'".to_string(),
        ))
        .await
        .expect("query")
        .expect("re-projected toggle");
    let value: String = row.try_get_by_index(0).expect("value");
    assert_eq!(value, "true", "main toggle re-projected into config_kv");
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT pattern FROM sparse_view".to_string(),
        ))
        .await
        .expect("query")
        .expect("main pattern survives");
    let pattern: String = row.try_get_by_index(0).expect("pattern");
    assert_eq!(pattern, "main/**");
}

/// W2 §C.4.3 inventory guard: every OID-shaped column in the LIVE schema
/// must be accounted for in `GC_OBJECT_SOURCE_INVENTORY` — either as a
/// traced reachability root or as a documented non-root. A new store that
/// adds an OID column without updating the inventory (and, when a root, the
/// collector) fails here instead of silently shipping un-traced.
#[tokio::test]
async fn gc_object_source_inventory_covers_every_oid_column() {
    use libra::command::maintenance::GC_OBJECT_SOURCE_INVENTORY;

    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    run_builtin_migrations(&conn).await.expect("migrations");

    let oid_keywords = ["oid", "commit", "blob", "tree", "sha", "hash"];
    // Table-level exemptions: stores whose OID-shaped columns are not
    // object-store OIDs at all (AI capture bookkeeping uses provider ids and
    // sync hashes; `agent_checkpoint` itself IS inventoried).
    let exempt_tables: [&str; 0] = [];

    let tables = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%'"
                .to_string(),
        ))
        .await
        .expect("list tables");
    let mut uncovered: Vec<String> = Vec::new();
    for table_row in tables {
        let table: String = table_row.try_get_by_index(0).expect("table name");
        if exempt_tables.contains(&table.as_str()) {
            continue;
        }
        let columns = conn
            .query_all_raw(Statement::from_string(
                backend,
                format!("PRAGMA table_info({table})"),
            ))
            .await
            .expect("table info");
        for column_row in columns {
            let column: String = column_row.try_get_by_index(1).expect("column name");
            let is_oid_shaped = column
                .split('_')
                .any(|segment| oid_keywords.contains(&segment));
            if !is_oid_shaped {
                continue;
            }
            let inventoried = GC_OBJECT_SOURCE_INVENTORY
                .iter()
                .any(|source| source.location == table && source.column == column);
            if !inventoried {
                uncovered.push(format!("{table}.{column}"));
            }
        }
    }
    // Semantic OID columns the name heuristic cannot flag — pinned by hand;
    // each must be inventoried too.
    for (table, column) in [("object_index", "o_id"), ("metadata_kv", "value")] {
        let inventoried = GC_OBJECT_SOURCE_INVENTORY
            .iter()
            .any(|source| source.location == table && source.column == column);
        if !inventoried {
            uncovered.push(format!("{table}.{column} (semantic)"));
        }
    }
    assert!(
        uncovered.is_empty(),
        "OID-shaped columns missing from GC_OBJECT_SOURCE_INVENTORY (add each as a traced \
         root in collect_reachable_objects or a documented non-root): {uncovered:?}"
    );
}

/// 2026072401 (plan-20260714 §C.7, registry v2): the capability marker makes
/// OLD binaries refuse the repository at connect time (future-schema
/// fail-closed) before they can parse or recreate `worktrees.json`. Its down
/// drops only the marker — the v2 JSON layout itself still fails a v1 parser
/// closed — and re-applying is idempotent.
///
/// §C.12 roster: together with
/// `worktree_commands_apply_capability_marker_before_registry_io` (the
/// marker precedes registry IO on every worktree command path) this
/// discharges `registry_v2_old_binary_refuses_before_rewrite`: the refusal
/// happens at schema-preflight time, BEFORE an old binary could parse or
/// rewrite the registry, and the renamed v2 top-level key is the second
/// belt for any reader that never connects.
#[tokio::test]
async fn worktree_registry_v2_capability_marker_round_trip() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");
    run_builtin_migrations(&conn).await.expect("migrations");

    assert!(table_exists(&conn, "worktree_registry_capability").await);
    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT version FROM worktree_registry_capability".to_string(),
        ))
        .await
        .expect("query")
        .expect("capability row");
    let version: i32 = row.try_get_by_index(0).expect("version");
    assert_eq!(version, 2, "marker records registry schema v2");

    // Down drops only the marker.
    assert_eq!(
        runner
            .rollback_to(&conn, 2026072304)
            .await
            .expect("rollback capability marker"),
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005, 2026073004, 2026073003, 2026073002, 2026073001, 2026072902, 2026072901,
            2026072502, 2026072501, 2026072403, 2026072402, 2026072401
        ]
    );
    assert!(!table_exists(&conn, "worktree_registry_capability").await);

    // Re-apply, then a second full pass is a no-op (idempotent DDL).
    assert_eq!(
        runner.run_pending(&conn).await.expect("re-apply"),
        vec![
            2026072401, 2026072402, 2026072403, 2026072501, 2026072502, 2026072901, 2026072902,
            2026073001, 2026073002, 2026073003, 2026073004, 2026073005, 2026073101, 2026080401,
            2026080402, 2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
    assert!(table_exists(&conn, "worktree_registry_capability").await);
    assert_eq!(
        runner.run_pending(&conn).await.expect("idempotent"),
        Vec::<i64>::new()
    );
}

/// 2026072402 (§C.7 W3-s1b): the down migration REFUSES while any lifecycle
/// (detached_from_registry / tombstone) or in-flight journal row exists —
/// v2 lifecycle must never be folded into a v1 active entry or dropped.
/// After the pending state is resolved, the rollback proceeds and re-apply
/// is idempotent.
#[tokio::test]
async fn registry_v2_down_migration_rejects_nonterminal_state() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");
    run_builtin_migrations(&conn).await.expect("migrations");

    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO worktree_lifecycle (worktree_id, state, path, created_at, updated_at) \
         VALUES ('wt1', 'detached_from_registry', '/wt1', 0, 0);"
            .to_string(),
    ))
    .await
    .expect("lifecycle row");
    let err = runner
        .rollback_to(&conn, 2026072401)
        .await
        .expect_err("down must refuse while a detached row exists");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "refusal comes from the down-guard CHECK: {rendered}"
    );
    assert!(table_exists(&conn, "worktree_lifecycle").await);

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM worktree_lifecycle;".to_string(),
    ))
    .await
    .expect("clear lifecycle");

    // A pending journal row alone must refuse too.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO worktree_intent_journal (op, worktree_id, payload, created_at) \
         VALUES ('remove', 'wt1', '{}', 0);"
            .to_string(),
    ))
    .await
    .expect("journal row");
    let err = runner
        .rollback_to(&conn, 2026072401)
        .await
        .expect_err("down must refuse while a journal row exists");
    assert!(
        format!("{err:?}").contains("CHECK")
            || format!("{err:?}").to_lowercase().contains("constraint"),
        "journal guard CHECK fires"
    );

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM worktree_intent_journal;".to_string(),
    ))
    .await
    .expect("clear journal");

    // Linked-scope sequencer state alone must refuse too (§C.7 line 1261);
    // main-scope rows (empty worktree_id) do not block.
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO rebase_state (worktree_id, head_name, onto, orig_head, current_head, \
         todo, done) VALUES ('wt1', 'refs/heads/f', 'aa', 'bb', 'cc', '', '');"
            .to_string(),
    ))
    .await
    .expect("linked rebase row");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO sequence_state (worktree_id, kind, head_name, head_orig, current_oid, \
         todo) VALUES ('', 'CherryPick', 'refs/heads/m', 'dd', 'ee', '');"
            .to_string(),
    ))
    .await
    .expect("main sequencer row (must not block)");
    let err = runner
        .rollback_to(&conn, 2026072401)
        .await
        .expect_err("down must refuse while linked sequencer state exists");
    assert!(
        format!("{err:?}").contains("CHECK")
            || format!("{err:?}").to_lowercase().contains("constraint"),
        "sequencer guard CHECK fires"
    );
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM rebase_state WHERE worktree_id = 'wt1';".to_string(),
    ))
    .await
    .expect("clear linked rebase row");

    assert_eq!(
        runner
            .rollback_to(&conn, 2026072401)
            .await
            .expect("rollback proceeds once terminal"),
        vec![2026072402]
    );
    assert!(!table_exists(&conn, "worktree_lifecycle").await);
    assert!(!table_exists(&conn, "worktree_intent_journal").await);
    assert_eq!(
        runner.run_pending(&conn).await.expect("re-apply"),
        vec![
            2026072402, 2026072403, 2026072501, 2026072502, 2026072901, 2026072902, 2026073001,
            2026073002, 2026073003, 2026073004, 2026073005, 2026073101, 2026080401, 2026080402,
            2026080403, 2026081301, 2026081801, 2026082401
        ]
    );
}

/// §C.8 W4-s1: the workspace-lease rollback guard. `2026072501`'s down must
/// refuse while ANY non-terminal workspace record exists — a live lease
/// (provisioning/active/releasing) or an orphan still awaiting the
/// scavenger/doctor. Dropping the table under either would strand the lease
/// and destroy the only record of what has to be cleaned up.
///
/// The same guard is what protects every DEEPER rollback: a rollback that
/// wants to reach the W3 lifecycle tables must pass through this migration
/// first, so a live lease blocks it without `2026072402`'s own down having to
/// know that `workspace_record` exists.
#[tokio::test]
async fn workspace_record_down_migration_rejects_nonterminal_state() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let backend = conn.get_database_backend();
    let runner = builtin_runner().expect("builtin runner");
    run_builtin_migrations(&conn).await.expect("migrations");

    let insert = |state: &str| {
        Statement::from_sql_and_values(
            backend,
            "INSERT INTO workspace_record (workspace_id, repo_id, kind, worktree_id, path, \
             owner_kind, state, lease_owner, lease_fence, lease_expires_at, created_at, \
             updated_at) VALUES ('ws1', 'repo1', 'linked', 'wt1', '/wt1', 'agent', ?, \
             'agent-a', 1, 100, 0, 0)",
            [state.into()],
        )
    };
    let set_state = |state: &str| {
        Statement::from_sql_and_values(
            backend,
            "UPDATE workspace_record SET state = ? WHERE workspace_id = 'ws1'",
            [state.into()],
        )
    };

    conn.execute_raw(insert("active"))
        .await
        .expect("live workspace");
    for state in ["active", "provisioning", "releasing", "orphaned"] {
        conn.execute_raw(set_state(state)).await.expect("set state");
        let err = runner
            .rollback_to(&conn, 2026072403)
            .await
            .expect_err("down must refuse while a non-terminal workspace exists");
        let rendered = format!("{err:?}");
        assert!(
            rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
            "the {state} refusal must come from the down-guard CHECK: {rendered}"
        );
        assert!(
            table_exists(&conn, "workspace_record").await,
            "a refused rollback must leave the {state} record in place"
        );
    }

    // A settled record no longer blocks the rollback.
    conn.execute_raw(set_state("released"))
        .await
        .expect("settle");
    assert_eq!(
        runner
            .rollback_to(&conn, 2026072403)
            .await
            .expect("rollback proceeds once every record is terminal"),
        // 2026072901 (head_scope_unique) has no guard of its own, so each
        // REFUSED attempt above already rolled it back before 2026072501's
        // guard fired; only 2026072501 is left to undo here.
        vec![2026072501]
    );
    assert!(!table_exists(&conn, "workspace_record").await);
    assert!(!index_exists(&conn, "idx_workspace_linked_live").await);
    assert!(!index_exists(&conn, "idx_workspace_active_path").await);
    assert_eq!(
        runner.run_pending(&conn).await.expect("re-apply"),
        vec![
            2026072501, 2026072502, 2026072901, 2026072902, 2026073001, 2026073002, 2026073003,
            2026073004, 2026073005, 2026073101, 2026080401, 2026080402, 2026080403, 2026081301,
            2026081801, 2026082401
        ]
    );

    // Transitivity: a live lease blocks a DEEPER rollback too, and nothing
    // below this migration is touched when it refuses.
    conn.execute_raw(insert("active"))
        .await
        .expect("live workspace");
    runner
        .rollback_to(&conn, 2026072401)
        .await
        .expect_err("a live lease blocks the deeper W3 rollback as well");
    assert!(table_exists(&conn, "workspace_record").await);
    assert!(table_exists(&conn, "worktree_intent_journal").await);
    assert!(table_exists(&conn, "worktree_lifecycle").await);
}

/// plan-20260714 W0 (§C.11 "HEAD schema hardening", ADR-0714-08): the
/// single-HEAD-per-scope invariant is enforced by the DATABASE, and a
/// repository that already violates it fails the migration CLOSED.
///
/// 2026070801 left the invariant to `Head`'s find-then-update, which two
/// concurrent detached-HEAD updates in one scope can both miss. The reader
/// then resolved the duplicate with `.one()` — an arbitrary row — so the
/// worktree silently operated on whichever HEAD SQLite returned. Guessing
/// which of two HEADs a worktree is on destroys the evidence needed to tell,
/// so the migration refuses and leaves the rows for the operator.
#[tokio::test]
async fn head_scope_unique_migration_fails_closed_on_preexisting_duplicates() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply current migration registry");

    // Both indexes exist on a clean database.
    assert!(index_exists(&conn, "idx_reference_head_scope_unique").await);
    assert!(index_exists(&conn, "idx_reference_head_main_unique").await);

    // With them in place a duplicate is REJECTED rather than accepted.
    let insert_head = |name: &str, worktree: Option<&str>| {
        let (sql, values): (String, Vec<sea_orm::Value>) = match worktree {
            Some(id) => (
                "INSERT INTO `reference` (`name`, `kind`, `commit`, `worktree_id`) \
                 VALUES (?, 'Head', NULL, ?)"
                    .to_string(),
                vec![name.into(), id.into()],
            ),
            None => (
                "INSERT INTO `reference` (`name`, `kind`, `commit`, `worktree_id`) \
                 VALUES (?, 'Head', NULL, NULL)"
                    .to_string(),
                vec![name.into()],
            ),
        };
        Statement::from_sql_and_values(conn.get_database_backend(), &sql, values)
    };

    conn.execute_raw(insert_head("main", None))
        .await
        .expect("first main HEAD row");
    conn.execute_raw(insert_head("other", None))
        .await
        .expect_err("a SECOND main HEAD row must be rejected by the unique index");

    conn.execute_raw(insert_head("feature", Some("wt1")))
        .await
        .expect("first linked HEAD row");
    conn.execute_raw(insert_head("feature2", Some("wt1")))
        .await
        .expect_err("a SECOND HEAD row for the same worktree must be rejected");
    // A DIFFERENT worktree is unaffected.
    conn.execute_raw(insert_head("feature3", Some("wt2")))
        .await
        .expect("a different worktree gets its own HEAD row");

    // Now construct the pre-existing-duplicate case: roll the migration back,
    // seed the duplicate the old schema permitted, and re-apply. The linked
    // HEAD rows seeded above must go first: the intervening 2026081301
    // provenance down migration fails closed on linked-worktree HEAD
    // evidence (by design, W4-07), and this test's subject is the MAIN-scope
    // duplicate guard, not that refusal.
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM `reference` WHERE `worktree_id` IS NOT NULL".to_string(),
    ))
    .await
    .expect("clear linked-worktree HEAD fixtures before the rollback");
    runner
        .rollback_to(&conn, 2026072501)
        .await
        .expect("roll back the uniqueness constraints");
    conn.execute_raw(insert_head("other", None))
        .await
        .expect("the pre-2026072901 schema accepted a duplicate main HEAD");

    let error = runner
        .run_pending(&conn)
        .await
        .expect_err("the migration must refuse a repository that already has duplicates");
    let rendered = format!("{error:?}");
    assert!(
        rendered.contains("CHECK") || rendered.to_lowercase().contains("constraint"),
        "the refusal must come from the guard, not a later failure: {rendered}"
    );
    // And the evidence is untouched: both rows are still there to inspect.
    assert!(!index_exists(&conn, "idx_reference_head_main_unique").await);
}

/// plan-20260714 W0 (§C.11): `2026072902` records HOW an operation's worktree
/// scope came to hold its value, and the value is a closed domain.
///
/// The narrow backfill matters in both directions. Marking too little leaves
/// `op restore` rewriting a worktree from an operation that may never have run
/// in it; marking too much strands operations that were correctly scoped all
/// along, with no repair route yet. So the rule is tested on both sides of its
/// boundary: an operation from before the scope column existed becomes
/// `unknown` in a repository with linked-worktree evidence, and one recorded
/// after it does not.
#[tokio::test]
async fn operation_scope_provenance_backfills_narrowly_and_enforces_its_domain() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending(&conn)
        .await
        .expect("apply current migration registry");
    let backend = conn.get_database_backend();

    // The domain is enforced by the database, not only by readers: a reader
    // that tests for the literal "unknown" fails OPEN on a corrupted value.
    let insert_op = |op_id: &str, start_ts: i64, provenance: &str| {
        Statement::from_sql_and_values(
            backend,
            "INSERT INTO `operation` (op_id, repo_id, view_id, command_name, description, \
             actor, args_digest, start_ts, end_ts, status, worktree_id, scope_provenance) \
             VALUES (?, 'repo1', 'view1', 'commit', 'd', 'a', NULL, ?, ?, 'succeeded', '', ?)",
            [
                op_id.into(),
                start_ts.into(),
                start_ts.into(),
                provenance.into(),
            ],
        )
    };
    conn.execute_raw(insert_op("op-bogus", 100, "declraed"))
        .await
        .expect_err("a value outside the domain must be rejected by the database");
    conn.execute_raw(insert_op("op-ok", 100, "declared"))
        .await
        .expect("the positive value is accepted");
    conn.execute_raw(insert_op("op-unknown", 100, "unknown"))
        .await
        .expect("the unattributable value is accepted");

    // The down migration refuses while an `unknown` row exists: dropping the
    // column would promote it back to "main scope, trustworthy".
    runner
        .rollback_to(&conn, 2026072901)
        .await
        .expect_err("rollback must refuse while an unknown-provenance row exists");
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM `operation` WHERE op_id = 'op-unknown'".to_string(),
    ))
    .await
    .expect("resolve the unknown row");
    assert_eq!(
        runner
            .rollback_to(&conn, 2026072901)
            .await
            .expect("rollback proceeds once nothing is unattributable"),
        vec![2026072902]
    );

    // Now the backfill rule. Seed one operation from BEFORE 2026072201 was
    // applied and one from after, plus linked-worktree evidence, then
    // re-apply.
    let applied_at: String = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT applied_at FROM schema_versions WHERE version = 2026072201".to_string(),
        ))
        .await
        .expect("query applied_at")
        .expect("2026072201 is applied")
        .try_get_by_index(0)
        .expect("applied_at column");
    let boundary = chrono::DateTime::parse_from_rfc3339(&applied_at)
        .expect("applied_at is rfc3339")
        .timestamp();

    let seed = |op_id: &str, start_ts: i64| {
        Statement::from_sql_and_values(
            backend,
            "INSERT INTO `operation` (op_id, repo_id, view_id, command_name, description, \
             actor, args_digest, start_ts, end_ts, status, worktree_id) \
             VALUES (?, 'repo1', 'view1', 'commit', 'd', 'a', NULL, ?, ?, 'succeeded', '')",
            [op_id.into(), start_ts.into(), start_ts.into()],
        )
    };
    conn.execute_raw(seed("op-before", boundary - 60))
        .await
        .expect("seed a pre-scope operation");
    conn.execute_raw(seed("op-after", boundary + 60))
        .await
        .expect("seed a post-scope operation");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO `reference` (`name`, `kind`, `commit`, `worktree_id`) \
         VALUES ('feature', 'Head', NULL, 'wt-linked')"
            .to_string(),
    ))
    .await
    .expect("seed linked-worktree evidence");

    runner
        .run_pending(&conn)
        .await
        .expect("re-apply the provenance migration");

    let provenance_of = |op_id: &'static str| {
        let conn = &conn;
        async move {
            conn.query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT scope_provenance FROM `operation` WHERE op_id = ?",
                [op_id.into()],
            ))
            .await
            .expect("query provenance")
            .expect("row exists")
            .try_get_by_index::<String>(0)
            .expect("column")
        }
    };
    assert_eq!(
        provenance_of("op-before").await,
        "unknown",
        "an operation predating the scope column, in a repo with linked evidence, is not \
         attributable to main"
    );
    assert_eq!(
        provenance_of("op-after").await,
        "declared",
        "an operation recorded AFTER the scope column carries a scope its process declared, \
         and must not be stranded by the backfill"
    );
}

/// plan-20260714 §C.4.3: the GC source inventory is TYPED, and all four
/// semantic kinds are represented — not just "root / not a root".
///
/// The kinds are not decoration. `AntiRoot` means an absent payload is the
/// intended state, so heal and hydrate must refuse to restore it. `Boundary`
/// means the traversal stops rather than reporting the missing parent as
/// corruption. `IndexOnly` means the entry keeps nothing alive and must be
/// invalidated in step with the deletion it describes. Collapsing them into
/// `NonRoot` loses exactly the distinctions the collectors act on.
#[test]
fn gc_object_source_inventory_is_typed_across_all_four_kinds() {
    use libra::command::maintenance::{
        GC_OBJECT_FILE_SOURCE_INVENTORY, GC_OBJECT_SOURCE_INVENTORY, GcSourceStatus,
    };

    let db_kinds: Vec<GcSourceStatus> = GC_OBJECT_SOURCE_INVENTORY
        .iter()
        .map(|source| source.status)
        .collect();
    let file_kinds: Vec<GcSourceStatus> = GC_OBJECT_FILE_SOURCE_INVENTORY
        .iter()
        .map(|source| source.status)
        .collect();
    let has = |kind: GcSourceStatus| db_kinds.contains(&kind) || file_kinds.contains(&kind);

    for kind in [
        GcSourceStatus::TracedRoot,
        GcSourceStatus::AntiRoot,
        GcSourceStatus::Boundary,
        GcSourceStatus::IndexOnly,
        GcSourceStatus::NonRoot,
    ] {
        assert!(has(kind), "no inventory entry is classified {kind:?}");
    }

    // The classifications §C.4.3 names explicitly.
    let db_entry = |table: &str, column: &str| {
        GC_OBJECT_SOURCE_INVENTORY
            .iter()
            .find(|source| source.location == table && source.column == column)
            .map(|source| source.status)
    };
    assert_eq!(
        db_entry("object_obliteration", "oid"),
        Some(GcSourceStatus::AntiRoot),
        "an obliteration tombstone is the OPPOSITE of a root"
    );
    assert_eq!(
        db_entry("object_index", "o_id"),
        Some(GcSourceStatus::IndexOnly),
        "the object catalogue keeps nothing alive"
    );

    let file_entry = |needle: &str| {
        GC_OBJECT_FILE_SOURCE_INVENTORY
            .iter()
            .find(|source| source.location.contains(needle))
            .map(|source| source.status)
    };
    assert_eq!(
        file_entry(".libra/shallow"),
        Some(GcSourceStatus::Boundary),
        "shallow grafts are traversal boundaries"
    );
    // §C.4.3 item 13 pins this one by name: fetch records already-up-to-date
    // tips with no local destination, so rooting FETCH_HEAD would pin
    // objects nothing references.
    assert_eq!(
        file_entry("FETCH_HEAD"),
        Some(GcSourceStatus::NonRoot),
        "FETCH_HEAD is explicitly NOT a reachability root"
    );
    assert_eq!(
        file_entry("agent-runs"),
        Some(GcSourceStatus::TracedRoot),
        "agent-run findings manifests are mandatory roots"
    );

    // Every file source documents WHY, naming the collector or gate that
    // implements its classification — an unexplained entry is unverifiable.
    for source in GC_OBJECT_FILE_SOURCE_INVENTORY {
        assert!(
            source.note.len() > 40,
            "{} has no substantive note",
            source.location
        );
    }

    // §C.4.3: every source declares storage kind, schema/version, read
    // bound and corruption policy — and the policy must be CONSISTENT with
    // the root type, or the declarations are decoration. A root that keeps
    // objects alive (TracedRoot/AntiRoot/Boundary) must fail closed (or
    // defer on undecidable liveness); an IndexOnly source keeps nothing
    // alive so lenient is the only honest answer; a NonRoot contributes
    // nothing so no policy applies.
    use libra::command::maintenance::GcCorruptionPolicy;
    for source in GC_OBJECT_SOURCE_INVENTORY
        .iter()
        .chain(GC_OBJECT_FILE_SOURCE_INVENTORY.iter())
    {
        assert!(
            !source.schema.trim().is_empty() && !source.read_bound.trim().is_empty(),
            "{}.{} declares no schema/read bound",
            source.location,
            source.column
        );
        let policy_fits = match source.status {
            GcSourceStatus::TracedRoot | GcSourceStatus::AntiRoot | GcSourceStatus::Boundary => {
                matches!(
                    source.corruption,
                    GcCorruptionPolicy::FailClosed | GcCorruptionPolicy::DeferLive
                )
            }
            GcSourceStatus::IndexOnly => source.corruption == GcCorruptionPolicy::LenientSkip,
            GcSourceStatus::NonRoot => source.corruption == GcCorruptionPolicy::NotApplicable,
        };
        assert!(
            policy_fits,
            "{}.{} declares {:?} with corruption policy {:?} — inconsistent \
             (a keep-alive root must fail closed or defer; IndexOnly must be \
             lenient; NonRoot has no policy)",
            source.location, source.column, source.status, source.corruption
        );
    }
}

/// plan-20260714 §C.9: the scoped duplicate point query USES its index.
///
/// The predicate was moved into SQL so a busy repository cannot hide a
/// duplicate — but without a matching index that same query scans every
/// operation the repository recorded inside the window, on the hot path of
/// every logged command. `EXPLAIN QUERY PLAN` is the only assertion that can
/// tell the two apart.
#[tokio::test]
async fn operation_dedup_query_uses_its_index() {
    use sea_orm::{ConnectionTrait, Statement};

    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_builtin_migrations(&conn).await.expect("migrations");

    let plan = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "EXPLAIN QUERY PLAN SELECT op_id FROM operation \
             WHERE repo_id = 'r' AND worktree_id = '' AND command_name = 'commit' \
               AND args_digest = 'd' AND status = 'succeeded' AND end_ts >= 0"
                .to_string(),
        ))
        .await
        .expect("explain");
    let detail: String = plan
        .iter()
        .filter_map(|row| row.try_get_by::<String, _>("detail").ok())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        detail.contains("idx_operation_dedup_scope"),
        "the duplicate query must use its composite index, not scan: {detail}"
    );
    assert!(
        !detail.contains("SCAN operation"),
        "and must not scan the operation table: {detail}"
    );
}

/// The v2 operation boundary uses repository scope and v2 status values. The
/// OL-15 retirement must leave that hot-path query indexed after the v1 index
/// disappears with the retired operation table.
#[tokio::test]
async fn operation_v2_dedup_query_uses_its_index() {
    use sea_orm::{ConnectionTrait, Statement};

    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_all_builtin_migrations(&conn).await.expect("migrations");

    let plan = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "EXPLAIN QUERY PLAN SELECT op_id FROM operation \
             WHERE repo_id = 'r' AND scope_kind = 'repository' \
               AND command_name = 'branch' AND args_digest = 'd' \
               AND status = 'success' AND end_ts >= 0 \
             ORDER BY end_ts DESC, op_id DESC LIMIT 1"
                .to_string(),
        ))
        .await
        .expect("explain");
    let detail: String = plan
        .iter()
        .filter_map(|row| row.try_get_by::<String, _>("detail").ok())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        detail.contains("idx_operation_v2_dedup_scope"),
        "the v2 duplicate query must use its composite index, not scan: {detail}"
    );
    assert!(
        !detail.contains("SCAN operation"),
        "the v2 duplicate query must not scan the operation table: {detail}"
    );
}

// ---------------------------------------------------------------------------
// Registry v3 rollback guard (plan-20260714 W1 §C.4.1.1).
//
// The capability marker is what keeps a v2-era binary from rewriting
// `worktrees.json` and dropping the service-fence generations. Rolling it away
// while generations are live re-opens exactly that hole, and nothing can detect
// it afterwards — the evidence is what gets dropped. The guard cannot be SQL
// (the registry is a file), so it lives in `rollback_to`'s pre-validation
// phase, and these tests are its coverage: a refusal must run NO down DDL.
// ---------------------------------------------------------------------------

/// Write a `worktrees.json` into a repository's storage and return its path.
fn seed_registry(storage: &std::path::Path, body: serde_json::Value) {
    std::fs::create_dir_all(storage).expect("storage dir");
    std::fs::write(
        storage.join("worktrees.json"),
        serde_json::to_vec_pretty(&body).expect("serialize registry"),
    )
    .expect("write registry");
}

/// A repository whose registry carries a LIVE generation: the rollback is
/// refused, and the v3 marker is still there afterwards — proving no down DDL
/// ran rather than merely that the call returned an error.
#[tokio::test]
async fn registry_v3_rollback_refuses_live_generations() {
    let repo = tempfile::tempdir().expect("repo");
    let storage = repo.path().join(".libra");
    seed_registry(
        &storage,
        serde_json::json!({
            "schema_version": 3,
            "epoch_counter": 7,
            "entries": [
                {"path": repo.path().to_string_lossy(), "is_main": true, "locked": false},
                {
                    "path": repo.path().join("wt").to_string_lossy(),
                    "is_main": false,
                    "locked": false,
                    "worktree_id": "wt-live",
                    "epoch": 7,
                },
            ],
        }),
    );
    let db_path = storage.join("libra.db");
    std::fs::File::create(&db_path).expect("touch sqlite file");
    let conn = connect(&format!("sqlite://{}", db_path.display())).await;
    run_builtin_migrations(&conn).await.expect("migrations");
    let runner = builtin_runner().expect("builtin runner");

    let err = runner
        .rollback_to(&conn, 2026073004)
        .await
        .expect_err("a live generation must refuse the rollback");
    let rendered = format!("{err:?}");
    assert!(
        rendered.contains("live registration generations"),
        "the refusal must say why: {rendered}"
    );
    // The runner applies its rollback plan atomically. Although the empty W4
    // capture catalog would permit 2026080401's down SQL, the later v3 guard
    // refusal rolls that attempt back too: no part of the schema may change.
    assert!(
        marker_has_version(&conn, 3).await,
        "the v3 capability marker survives a refused rollback"
    );
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026082401),
        "and the schema is untouched"
    );
}

/// The converse, so the refusal above is not vacuous: a registry with NO
/// generations (every worktree registered before v3) rolls back, as do a
/// missing registry and an unparseable one — a rollback is not the place to
/// adjudicate an unrelated corruption.
#[tokio::test]
async fn registry_v3_rollback_allows_absent_generations() {
    for (label, registry) in [
        (
            "no generations",
            Some(serde_json::json!({
                "schema_version": 3,
                "entries": [
                    {"path": "/tmp/main", "is_main": true, "locked": false},
                    {
                        "path": "/tmp/wt",
                        "is_main": false,
                        "locked": false,
                        "worktree_id": "wt-old",
                    },
                ],
            })),
        ),
        ("no registry at all", None),
    ] {
        let repo = tempfile::tempdir().expect("repo");
        let storage = repo.path().join(".libra");
        std::fs::create_dir_all(&storage).expect("storage dir");
        if let Some(body) = registry {
            seed_registry(&storage, body);
        }
        let db_path = storage.join("libra.db");
        std::fs::File::create(&db_path).expect("touch sqlite file");
        let conn = connect(&format!("sqlite://{}", db_path.display())).await;
        run_builtin_migrations(&conn).await.expect("migrations");
        let runner = builtin_runner().expect("builtin runner");
        let rolled = runner
            .rollback_to(&conn, 2026073004)
            .await
            .unwrap_or_else(|error| panic!("{label} must roll back: {error:?}"));
        assert_eq!(
            rolled,
            vec![
                2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
                2026073005
            ],
            "{label}: exactly v3 rolled back"
        );
        assert!(
            !marker_has_version(&conn, 3).await,
            "{label}: the marker is gone after a successful rollback"
        );
    }
}

/// An unparseable registry rolls back too, for the same reason.
#[tokio::test]
async fn registry_v3_rollback_allows_unreadable_registry() {
    let repo = tempfile::tempdir().expect("repo");
    let storage = repo.path().join(".libra");
    std::fs::create_dir_all(&storage).expect("storage dir");
    std::fs::write(storage.join("worktrees.json"), b"{ not json").expect("write");
    let db_path = storage.join("libra.db");
    std::fs::File::create(&db_path).expect("touch sqlite file");
    let conn = connect(&format!("sqlite://{}", db_path.display())).await;
    run_builtin_migrations(&conn).await.expect("migrations");
    let runner = builtin_runner().expect("builtin runner");
    assert_eq!(
        runner
            .rollback_to(&conn, 2026073004)
            .await
            .expect("an unparseable registry does not block the rollback"),
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101,
            2026073005
        ]
    );
}

async fn marker_has_version(conn: &DatabaseConnection, version: i64) -> bool {
    use sea_orm::{ConnectionTrait, Statement};

    conn.query_one_raw(Statement::from_string(
        conn.get_database_backend(),
        format!("SELECT version FROM worktree_registry_capability WHERE version = {version}"),
    ))
    .await
    .expect("query the capability marker")
    .is_some()
}

/// Write a `worktrees.json` into a repository's storage.
fn seed_registry_v2(storage: &std::path::Path, body: serde_json::Value) {
    std::fs::create_dir_all(storage).expect("storage dir");
    std::fs::write(
        storage.join("worktrees.json"),
        serde_json::to_vec_pretty(&body).expect("serialize registry"),
    )
    .expect("write registry");
}

/// §C.4.1.1/§C.4.3: a linked worktree REMOVED before the scope migration leaves
/// no `reference` row, so the migration's own SQL guard sees a main-only
/// repository and adopts its legacy layer state into main. The registry is the
/// durable witness, and it is a file — so the guard is a Rust preflight whose
/// row half runs inside the claim transaction.
///
/// Refusal must leave the migration UNAPPLIED: nothing adopted, nothing
/// half-done.
#[tokio::test]
async fn layer_scope_migration_refuses_when_registry_shows_removed_linked_worktree() {
    use sea_orm::{ConnectionTrait, Statement};

    let repo = tempfile::tempdir().expect("repo");
    let storage = repo.path().join(".libra");
    // v1 SHAPE: no history field at all, which the validated parser promotes to
    // `Unknown` — a worktree removed before v3 left nothing else to read.
    seed_registry_v2(
        &storage,
        serde_json::json!({
            "worktrees": [
                {"path": repo.path().to_string_lossy(), "is_main": true, "locked": false},
            ],
        }),
    );
    let db_path = storage.join("libra.db");
    std::fs::File::create(&db_path).expect("touch sqlite file");
    let conn = connect(&format!("sqlite://{}", db_path.display())).await;

    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026072302)
        .await
        .expect("apply up to the pre-layer-scope schema");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO layer (name, source, priority, enabled) \
         VALUES ('legacy', '/src/legacy', 0, 1)"
            .to_string(),
    ))
    .await
    .expect("plant a legacy global layer row");

    let err = runner
        .run_pending(&conn)
        .await
        .expect_err("a pre-v3 registry cannot rule out a removed linked worktree");
    assert!(
        format!("{err:?}").contains("cannot be read or parsed")
            || format!("{err:?}").contains("linked worktree has existed"),
        "the refusal must name the registry as the reason: {err:?}"
    );
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026072302),
        "unapplied: nothing was adopted"
    );
}

/// The converse: a v3 registry that PROVES no linked worktree ever existed
/// migrates the same legacy rows into main. Without this the refusal above could
/// be passing for the wrong reason.
#[tokio::test]
async fn layer_scope_migration_adopts_when_registry_proves_main_only() {
    use sea_orm::{ConnectionTrait, Statement};

    let repo = tempfile::tempdir().expect("repo");
    let storage = repo.path().join(".libra");
    seed_registry_v2(
        &storage,
        serde_json::json!({
            "schema_version": 3,
            "entries": [
                {"path": repo.path().to_string_lossy(), "is_main": true, "locked": false},
            ],
        }),
    );
    let db_path = storage.join("libra.db");
    std::fs::File::create(&db_path).expect("touch sqlite file");
    let conn = connect(&format!("sqlite://{}", db_path.display())).await;

    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026072302)
        .await
        .expect("apply up to the pre-layer-scope schema");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO layer (name, source, priority, enabled) \
         VALUES ('legacy', '/src/legacy', 0, 1)"
            .to_string(),
    ))
    .await
    .expect("plant a legacy global layer row");

    runner
        .run_pending(&conn)
        .await
        .expect("a proven main-only history adopts the legacy rows");
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT worktree_id FROM layer WHERE name = 'legacy'".to_string(),
        ))
        .await
        .expect("query the migrated row")
        .expect("the legacy row survives");
    let scope: String = row.try_get_by_index(0).expect("worktree_id");
    assert_eq!(scope, "", "and lands in the main scope");
}

/// §C.9: the operation provenance migration does NOT block — operations are
/// history. With registry evidence of a linked worktree it marks every unscoped
/// row `unknown` instead of trusting it as `main`, which is what makes
/// `op restore` refuse to replay it.
#[tokio::test]
async fn operation_provenance_marks_unknown_on_removed_linked_worktree() {
    use sea_orm::{ConnectionTrait, Statement};

    let repo = tempfile::tempdir().expect("repo");
    let storage = repo.path().join(".libra");
    seed_registry_v2(
        &storage,
        serde_json::json!({
            "schema_version": 3,
            "linked_history": "existed",
            "entries": [
                {"path": repo.path().to_string_lossy(), "is_main": true, "locked": false},
            ],
        }),
    );
    let db_path = storage.join("libra.db");
    std::fs::File::create(&db_path).expect("touch sqlite file");
    let conn = connect(&format!("sqlite://{}", db_path.display())).await;

    let runner = builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026072901)
        .await
        .expect("apply up to the pre-provenance schema");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO operation (op_id, repo_id, view_id, command_name, description, actor, \
         args_digest, start_ts, end_ts, status, worktree_id) \
         VALUES ('op-old', 'repo_1', 'view-old', 'commit', 'old', 'alice', NULL, 1, 1, \
         'succeeded', '')"
            .to_string(),
    ))
    .await
    .expect("plant an unscoped historic operation");

    runner
        .run_pending(&conn)
        .await
        .expect("provenance marking must not block the upgrade");
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT scope_provenance FROM operation WHERE op_id = 'op-old'".to_string(),
        ))
        .await
        .expect("query the marked row")
        .expect("the operation survives");
    let provenance: String = row.try_get_by_index(0).expect("scope_provenance");
    assert_eq!(
        provenance, "unknown",
        "an unscoped historic operation in a repository with linked history is UNKNOWN, \
         not trusted main"
    );
}

/// The guard's predicate must agree with the MIGRATION's, character for
/// character. Migration 2026072304 trims but does not case-fold, so `TRUE` is
/// not truthy there — and a guard that case-folded would refuse an upgrade over
/// a value the migration itself projects as disabled.
///
/// Both directions, under identical registry history, so the difference is the
/// value and nothing else.
#[tokio::test]
async fn sparse_guard_matches_the_migration_case_sensitivity() {
    use sea_orm::{ConnectionTrait, Statement};

    for (value, should_refuse) in [(" TRUE ", false), (" true ", true)] {
        let repo = tempfile::tempdir().expect("repo");
        let storage = repo.path().join(".libra");
        seed_registry_v2(
            &storage,
            serde_json::json!({
                "schema_version": 3,
                "linked_history": "existed",
                "entries": [
                    {"path": repo.path().to_string_lossy(), "is_main": true, "locked": false},
                ],
            }),
        );
        let db_path = storage.join("libra.db");
        std::fs::File::create(&db_path).expect("touch sqlite file");
        let conn = connect(&format!("sqlite://{}", db_path.display())).await;

        let runner = builtin_runner().expect("builtin runner");
        runner
            .run_pending_up_to(&conn, 2026072303)
            .await
            .expect("apply up to the pre-sparse-scope schema");
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            "CREATE TABLE IF NOT EXISTS config_kv (id INTEGER PRIMARY KEY AUTOINCREMENT, \
             configuration TEXT, name TEXT, key TEXT NOT NULL, value TEXT NOT NULL)"
                .to_string(),
        ))
        .await
        .expect("create config_kv");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO config_kv (key, value) VALUES ('sparse.enabled', ?)",
            [value.into()],
        ))
        .await
        .expect("plant the toggle");

        let outcome = runner.run_pending(&conn).await;
        if should_refuse {
            assert!(
                outcome.is_err(),
                "'{value}' is truthy to the migration, so linked history must refuse it"
            );
        } else {
            outcome.unwrap_or_else(|error| {
                panic!(
                    "'{value}' is NOT truthy to the migration (it does not case-fold), so the \
                     guard must not refuse: {error:?}"
                )
            });
        }
    }
}

// ---------------------------------------------------------------------------
// W2 §C.10: the stash-generation fence's lifecycle (2026073101)
// ---------------------------------------------------------------------------

/// The marker is present after up, gone after down, and back after re-up —
/// and its down migration removes ONLY the marker row.
#[tokio::test]
async fn stash_generation_fence_up_down_up_round_trip() {
    async fn fence_marker_present(conn: &DatabaseConnection) -> bool {
        use sea_orm::{ConnectionTrait, Statement};
        conn.query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT value FROM metadata_kv WHERE scope = 'repository' AND target = '' \
             AND key = 'stash.reflog.generation'"
                .to_string(),
        ))
        .await
        .expect("query the fence marker")
        .is_some()
    }

    let conn = connect("sqlite::memory:").await;
    let runner = builtin_runner().expect("builtin runner");
    runner.run_pending(&conn).await.expect("up");
    assert!(
        fence_marker_present(&conn).await,
        "up writes the fence marker"
    );
    assert_eq!(
        runner.current_version(&conn).await.expect("version"),
        Some(2026082401),
        "the historical runner stops before the forward-only operation v2 migration"
    );

    let rolled = runner
        .rollback_to(&conn, 2026073005)
        .await
        .expect("down to the previous version");
    assert_eq!(
        rolled,
        vec![
            2026082401, 2026081801, 2026081301, 2026080403, 2026080402, 2026080401, 2026073101
        ],
        "the runtime attribution, scope, and fence migrations roll back in order"
    );
    assert!(
        !fence_marker_present(&conn).await,
        "down removes the marker"
    );

    runner.run_pending(&conn).await.expect("re-up");
    assert!(
        fence_marker_present(&conn).await,
        "re-up restores the marker"
    );
}

/// The MECHANISM the fence rides on: a database whose recorded schema version
/// exceeds what this binary registers is refused at open, with the
/// install-a-newer-binary hint — that refusal is what keeps an old (ABA-prone
/// generation-less) stash writer out of the repository entirely.
#[tokio::test]
async fn a_future_schema_version_refuses_the_connection() {
    use sea_orm::ConnectionTrait;

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("libra.db");
    let conn = libra::internal::db::create_database(db_path.to_str().expect("utf-8"))
        .await
        .expect("create the database");
    conn.execute_unprepared(
        "INSERT INTO schema_versions (version, name, applied_at) \
         VALUES (2126010101, 'from-the-future', datetime('now'))",
    )
    .await
    .expect("plant a future version");
    drop(conn);

    let error = libra::internal::db::establish_connection(db_path.to_str().expect("utf-8"))
        .await
        .expect_err("a future schema must refuse the connection");
    let rendered = error.to_string();
    assert!(
        rendered.contains("newer than this Libra binary supports"),
        "the refusal says WHY and implies the fix: {rendered}"
    );
}

/// plan-20260715 W4-07: provenance columns round-trip with empty backfill,
/// legacy project_id is not rewritten, down refuses with provenance or
/// linked HEAD evidence, and up→down→up keeps approval rows intact.
#[tokio::test]
async fn approved_permission_provenance_migration() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = builtin_runner().expect("builtin runner");
    let backend = conn.get_database_backend();

    // Stop just before W4-07 so we can seed a pre-provenance row.
    runner
        .run_pending(&conn)
        .await
        .expect("apply current tip first");
    runner
        .rollback_to(&conn, 2026080403)
        .await
        .expect("roll back W4-07 only");
    assert!(
        !column_exists(&conn, "approved_permission", "source_worktree_id").await,
        "pre-W4-07 schema has no provenance columns"
    );

    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO approved_permission (project_id, permission, pattern, created_at) \
         VALUES (?, 'edit', 'src/**', 1)",
        ["opaque-legacy".into()],
    ))
    .await
    .expect("seed pre-provenance approval");

    // Up: empty provenance backfill; project_id unchanged.
    assert_eq!(
        runner.run_pending(&conn).await.expect("apply W4-07"),
        vec![2026081301, 2026081801, 2026082401]
    );
    assert!(column_exists(&conn, "approved_permission", "source_worktree_id").await);
    assert!(column_exists(&conn, "approved_permission", "source_session_id").await);
    assert!(column_exists(&conn, "approved_permission", "source_workspace_id").await);

    let row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT project_id, source_worktree_id, source_session_id, source_workspace_id \
             FROM approved_permission"
                .to_string(),
        ))
        .await
        .expect("query")
        .expect("row");
    let project_id: String = row.try_get_by_index(0).expect("project_id");
    let wt: String = row.try_get_by_index(1).expect("wt");
    let sess: String = row.try_get_by_index(2).expect("sess");
    let ws: String = row.try_get_by_index(3).expect("ws");
    assert_eq!(
        project_id, "opaque-legacy",
        "migration must not rewrite project_id onto libra.repoid"
    );
    assert_eq!(wt, "");
    assert_eq!(sess, "");
    assert_eq!(ws, "");

    // Down refuses while non-empty provenance exists.
    conn.execute_raw(Statement::from_string(
        backend,
        "UPDATE approved_permission SET source_worktree_id = 'wt-1'".to_string(),
    ))
    .await
    .expect("stamp provenance");
    runner
        .rollback_to(&conn, 2026080403)
        .await
        .expect_err("down must refuse while provenance is non-empty");

    // Down also refuses while linked HEAD evidence exists (even with empty
    // provenance).
    conn.execute_raw(Statement::from_string(
        backend,
        "UPDATE approved_permission SET source_worktree_id = ''".to_string(),
    ))
    .await
    .expect("clear provenance");
    conn.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO `reference` (`name`, `kind`, `commit`, `worktree_id`) \
         VALUES ('feature', 'Head', NULL, 'wt-linked')"
            .to_string(),
    ))
    .await
    .expect("seed linked HEAD");
    runner
        .rollback_to(&conn, 2026080403)
        .await
        .expect_err("down must refuse while linked HEAD evidence exists");

    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM `reference` WHERE worktree_id = 'wt-linked'".to_string(),
    ))
    .await
    .expect("clear linked evidence");

    // Clean down → up keeps the approval row.
    assert_eq!(
        runner
            .rollback_to(&conn, 2026080403)
            .await
            .expect("clean down"),
        vec![2026081301]
    );
    assert!(!column_exists(&conn, "approved_permission", "source_worktree_id").await);
    let kept: i64 = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) FROM approved_permission WHERE project_id = 'opaque-legacy'"
                .to_string(),
        ))
        .await
        .expect("count")
        .expect("row")
        .try_get_by_index(0)
        .expect("count col");
    assert_eq!(kept, 1, "down must not drop approval rows");

    assert_eq!(
        runner.run_pending(&conn).await.expect("re-up"),
        vec![2026081301, 2026081801, 2026082401]
    );
    let kept_after: i64 = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) FROM approved_permission WHERE project_id = 'opaque-legacy' \
             AND source_worktree_id = ''"
                .to_string(),
        ))
        .await
        .expect("count")
        .expect("row")
        .try_get_by_index(0)
        .expect("count col");
    assert_eq!(kept_after, 1, "up→down→up must preserve existing approvals");
}

/// plan-20260715 W4-07 / Codex R13: a repository DB that already applied
/// the provenance migration is refused by a reader whose tip stops earlier
/// — the same UnsupportedFuture path as a planted future schema version.
#[tokio::test]
async fn approved_permission_old_reader_rejects_migrated_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("libra.db");
    let conn = libra::internal::db::create_database(db_path.to_str().expect("utf-8"))
        .await
        .expect("create the database");
    assert!(
        column_exists(&conn, "approved_permission", "source_worktree_id").await,
        "tip schema includes W4-07 provenance columns"
    );
    let current = libra::internal::db::migration::current_builtin_schema_version_readonly(&conn)
        .await
        .expect("read tip")
        .expect("applied tip");
    assert_eq!(
        Some(current),
        all_builtin_runner().unwrap().max_registered_version()
    );
    // An old binary whose registry tip is still 2026080403 would see this
    // repository as UnsupportedFuture. Prove the refuse path on repository
    // DBs (not global config.db) by planting a version above this binary.
    conn.execute_unprepared(
        "INSERT INTO schema_versions (version, name, applied_at) \
         VALUES (2126081301, 'post_w4_07_future', datetime('now'))",
    )
    .await
    .expect("plant a version an older tip cannot read");
    drop(conn);

    let error = libra::internal::db::establish_connection(db_path.to_str().expect("utf-8"))
        .await
        .expect_err("old/future tip mismatch must refuse the repository DB");
    let rendered = error.to_string();
    assert!(
        rendered.contains("newer than this Libra binary supports"),
        "repository DB refusal must match the future-schema contract: {rendered}"
    );
    assert!(
        rendered.contains("2126081301"),
        "refusal must name the unsupported version: {rendered}"
    );
}

// ---------------------------------------------------------------------------
// plan-20260926 DM-01: `2026092901_memory_core` core Episode projection schema
// ---------------------------------------------------------------------------

/// Stored `CREATE TABLE` body from `sqlite_master`. SQLite records the exact
/// text of the original `CREATE TABLE` statement, so the frozen CHECK / UNIQUE /
/// PK / FK vocabulary from the plan's "Schema 规范" must appear verbatim.
async fn table_sql(conn: &DatabaseConnection, name: &str) -> String {
    conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
        [name.into()],
    ))
    .await
    .expect("query sqlite_master")
    .expect("table exists in schema")
    .try_get_by_index(0)
    .expect("CREATE TABLE text")
}

#[derive(Debug, PartialEq)]
struct ColumnInfo {
    name: String,
    ty: String,
    notnull: bool,
    pk: i64,
}

async fn columns_of(conn: &DatabaseConnection, table: &str) -> Vec<ColumnInfo> {
    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            format!("PRAGMA table_info(`{table}`)"),
        ))
        .await
        .expect("PRAGMA table_info");
    rows.into_iter()
        .map(|row| ColumnInfo {
            name: row.try_get_by_index(1).expect("column name"),
            ty: row.try_get_by_index(2).expect("column type"),
            notnull: row.try_get_by_index(3).expect("notnull flag"),
            pk: row.try_get_by_index(5).expect("pk ordinal"),
        })
        .collect()
}

/// DM-01 up must create exactly the three zero-authority projection tables
/// listed in the plan's "Schema 规范" (DM-01 rows only). `memory_episode_path`
/// and `memory_episode_search_doc` belong to DM-10 and must NOT appear at this
/// point, so this test applies the registry only up to the DM-01 tip.
#[tokio::test]
async fn memory_core_creates_three_tables() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    all_builtin_runner()
        .expect("builtin registry must build clean")
        .run_pending_up_to(&conn, 2026092901)
        .await
        .expect("apply up to DM-01");

    assert!(table_exists(&conn, "memory_episode").await);
    assert!(table_exists(&conn, "memory_episode_evidence").await);
    assert!(table_exists(&conn, "memory_projection_state").await);
    assert!(
        !table_exists(&conn, "memory_episode_path").await,
        "DM-10 tables must not be created by DM-01"
    );
    assert!(
        !table_exists(&conn, "memory_episode_search_doc").await,
        "DM-10 tables must not be created by DM-01"
    );
}

/// Every column, type, nullability, CHECK vocabulary and UNIQUE/PK/FK
/// constraint must match the plan's frozen "Schema 规范" (DM-01 rows) exactly.
#[tokio::test]
async fn memory_core_check_vocabularies() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_all_builtin_migrations(&conn).await.expect("migrations");

    let episode = columns_of(&conn, "memory_episode").await;
    assert_eq!(
        episode
            .iter()
            .map(|col| col.name.as_str())
            .collect::<Vec<_>>(),
        [
            "episode_id",
            "repo_id",
            "source_kind",
            "source_key",
            "outcome",
            "actor",
            "started_at",
            "ended_at",
            "anchor_commit",
            "change_id",
            "title",
            "body",
            "content_digest",
            "producer",
            "rules_version",
        ]
    );
    assert_eq!(episode.iter().filter(|col| col.pk > 0).count(), 1);
    assert_eq!(
        episode[0].pk, 1,
        "episode_id is the single-column primary key"
    );
    assert_eq!(episode[0].ty, "TEXT");
    assert_eq!(episode[5].ty, "TEXT");
    assert!(!episode[5].notnull, "actor is nullable");
    assert_eq!(episode[6].ty, "INTEGER");
    assert!(episode[6].notnull, "started_at is NOT NULL");
    let episode_sql = table_sql(&conn, "memory_episode").await;
    assert!(
        episode_sql.contains("'commit','agent_session','agent_run','bridge_operation'"),
        "source_kind CHECK vocabulary is frozen: {episode_sql}"
    );
    assert!(
        episode_sql.contains("'succeeded','failed','aborted','partial','unknown'"),
        "outcome CHECK vocabulary is frozen: {episode_sql}"
    );
    assert!(
        episode_sql.contains("UNIQUE(`repo_id`, `source_kind`, `source_key`)"),
        "episode UNIQUE(repo_id, source_kind, source_key) is frozen: {episode_sql}"
    );
    assert!(
        episode_sql.contains("DEFAULT 'derived-v1'"),
        "producer default is frozen: {episode_sql}"
    );

    let evidence = columns_of(&conn, "memory_episode_evidence").await;
    assert_eq!(
        evidence
            .iter()
            .map(|col| col.name.as_str())
            .collect::<Vec<_>>(),
        [
            "episode_id",
            "ordinal",
            "kind",
            "ref_id",
            "link_confidence",
            "resolution_status"
        ]
    );
    assert_eq!(
        evidence.iter().filter(|col| col.pk > 0).count(),
        2,
        "composite PK"
    );
    let evidence_sql = table_sql(&conn, "memory_episode_evidence").await;
    assert!(
        evidence_sql.contains("'commit','checkpoint','review_run','operation'"),
        "kind CHECK vocabulary is frozen: {evidence_sql}"
    );
    assert!(
        evidence_sql.contains("'identity','operation','temporal'"),
        "link_confidence CHECK vocabulary is frozen: {evidence_sql}"
    );
    assert!(
        evidence_sql.contains("'resolved','unresolved'"),
        "resolution_status CHECK vocabulary is frozen: {evidence_sql}"
    );
    assert!(
        evidence_sql.contains("PRIMARY KEY (`episode_id`, `ordinal`)"),
        "evidence composite primary key is frozen: {evidence_sql}"
    );
    assert!(
        evidence_sql.contains(
            "FOREIGN KEY (`episode_id`) REFERENCES `memory_episode`(`episode_id`) ON DELETE CASCADE"
        ),
        "evidence FK CASCADE to memory_episode is frozen: {evidence_sql}"
    );

    let state = columns_of(&conn, "memory_projection_state").await;
    assert_eq!(
        state
            .iter()
            .map(|col| col.name.as_str())
            .collect::<Vec<_>>(),
        [
            "repo_id",
            "source_kind",
            "cursor_json",
            "fingerprint",
            "rules_version",
            "schema_version",
            "horizon_truncated",
            "revoked_count",
            "aged_out_count",
            "rebuilt_at",
        ]
    );
    assert_eq!(
        state.iter().filter(|col| col.pk > 0).count(),
        2,
        "composite PK"
    );
    let state_sql = table_sql(&conn, "memory_projection_state").await;
    assert!(
        state_sql.contains("PRIMARY KEY (`repo_id`, `source_kind`)"),
        "projection_state composite primary key is frozen: {state_sql}"
    );
    assert!(
        state_sql.contains("'commit','agent_session','agent_run','bridge_operation'"),
        "projection_state source_kind CHECK vocabulary is frozen: {state_sql}"
    );
    assert!(
        state_sql.contains("IN (0,1)"),
        "projection_state horizon_truncated CHECK (0,1) is frozen: {state_sql}"
    );
    assert!(
        state_sql.contains("`revoked_count`      INTEGER NOT NULL DEFAULT 0")
            && state_sql.contains("`aged_out_count`     INTEGER NOT NULL DEFAULT 0"),
        "revoked_count / aged_out_count persisted defaults are frozen: {state_sql}"
    );
}

/// Re-running the migration on a database that already has it applied is a
/// no-op: no error, no new `schema_versions` receipt, no schema change.
#[tokio::test]
async fn memory_core_second_run_is_noop() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_all_builtin_migrations(&conn).await.expect("first run");

    let receipts_before: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM schema_versions",
        ))
        .await
        .expect("count receipts")
        .expect("count row")
        .try_get_by_index(0)
        .expect("count value");

    let second = run_all_builtin_migrations(&conn)
        .await
        .expect("second run must not error");
    assert!(
        second.is_empty(),
        "second run must apply nothing: {second:?}"
    );

    let receipts_after: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM schema_versions",
        ))
        .await
        .expect("count receipts")
        .expect("count row")
        .try_get_by_index(0)
        .expect("count value");
    assert_eq!(
        receipts_before, receipts_after,
        "schema_versions must be unchanged"
    );
    assert!(table_exists(&conn, "memory_episode").await);
    assert!(table_exists(&conn, "memory_episode_evidence").await);
    assert!(table_exists(&conn, "memory_projection_state").await);
}

/// `_down.sql` drops the three tables in FK-reverse order (evidence before
/// episode, projection_state last) and leaves no memory table behind.
#[tokio::test]
async fn memory_core_down_drops_all() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().expect("builtin registry must build clean");
    runner
        .run_pending_up_to(&conn, 2026092902)
        .await
        .expect("migrations through the memory schema window");
    assert!(table_exists(&conn, "memory_episode").await);
    assert!(table_exists(&conn, "memory_episode_evidence").await);
    assert!(table_exists(&conn, "memory_projection_state").await);

    // Rolling back to the pre-memory tip (2026092701) applies the DM-10 down
    // first (2026092902) then the DM-01 down (2026092901), both above the tip.
    let rolled = runner
        .rollback_to(&conn, 2026092701)
        .await
        .expect("rollback to pre-memory tip");
    assert_eq!(
        rolled,
        vec![2026092902, 2026092901],
        "only the memory migrations were applied above the target tip"
    );

    assert!(!table_exists(&conn, "memory_episode").await);
    assert!(!table_exists(&conn, "memory_episode_evidence").await);
    assert!(!table_exists(&conn, "memory_projection_state").await);
    assert!(!table_exists(&conn, "memory_episode_path").await);
    assert!(!table_exists(&conn, "memory_episode_search_doc").await);
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026092701)
    );
}

/// DM-01 registers to the Repository role only. Creating (and upgrading) the
/// repository database must never write a receipt into (or add memory tables
/// to) the global / system configuration databases.
#[tokio::test]
#[serial(env)]
async fn memory_core_is_repository_role_only() {
    let fixture = ConfigDbFixture::new().expect("create config DB fixture");
    for (role, path) in [
        (
            DatabaseRole::GlobalConfig,
            fixture.global_db().to_path_buf(),
        ),
        (
            DatabaseRole::SystemConfig,
            fixture.system_db().to_path_buf(),
        ),
    ] {
        let conn = db::create_database_for_role(path.to_str().unwrap(), role)
            .await
            .expect("create config database");
        assert_eq!(
            columns_of(&conn, "configuration_schema_versions")
                .await
                .iter()
                .map(|col| col.name.as_str())
                .collect::<Vec<_>>(),
            ["version", "name", "applied_at"],
            "configuration ledger shape must be unchanged by DM-01"
        );
        assert!(
            !table_exists(&conn, "memory_episode").await,
            "config database must not contain repository memory tables"
        );
        assert!(
            !table_exists(&conn, "memory_projection_state").await,
            "config database must not contain repository memory tables"
        );
        conn.close().await.expect("close config database");
    }

    let repo_path = fixture.root().join("repo.db");
    let conn = db::create_database(repo_path.to_str().unwrap())
        .await
        .expect("create repository database");
    assert!(table_exists(&conn, "memory_episode").await);
    assert!(table_exists(&conn, "memory_episode_evidence").await);
    assert!(table_exists(&conn, "memory_projection_state").await);
    let current = db::migration::current_builtin_schema_version_readonly(&conn)
        .await
        .expect("read repository tip")
        .expect("repository applied tip");
    assert_eq!(
        Some(current),
        all_builtin_runner().unwrap().max_registered_version(),
        "repository tip must be the DM-01 migration"
    );
    conn.close().await.expect("close repository database");
}

// ---------------------------------------------------------------------------
// plan-20260926 DM-10: `2026092902_memory_path_search` path + search-doc schema
// ---------------------------------------------------------------------------

/// DM-10 up must create exactly the two path/search-document projection tables
/// listed in the plan's "Schema 规范" (DM-10 rows only), alongside the DM-01
/// core tables (which are the FK targets). The FTS5 virtual table is DM-08.
#[tokio::test]
async fn memory_path_search_creates_two_tables() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_all_builtin_migrations(&conn).await.expect("migrations");

    assert!(table_exists(&conn, "memory_episode_path").await);
    assert!(table_exists(&conn, "memory_episode_search_doc").await);
    // DM-01 core tables are the FK targets and must still be present.
    assert!(table_exists(&conn, "memory_episode").await);
    // DM-08 owns the FTS5 virtual table, not this migration.
    assert!(
        !table_exists(&conn, "memory_episode_fts").await,
        "the FTS5 virtual table is created by DM-08, not DM-10"
    );
}

/// The `(code_path, ended_at DESC)` index must serve the DM-04 recall query
/// rather than triggering a full table scan.
#[tokio::test]
async fn memory_path_index_is_used_by_recall_query() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_all_builtin_migrations(&conn).await.expect("migrations");

    let plan = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "EXPLAIN QUERY PLAN \
             SELECT episode_id FROM memory_episode_path \
             WHERE code_path = X'2F737263' \
             ORDER BY ended_at DESC LIMIT 1",
        ))
        .await
        .expect("explain");
    let detail: String = plan
        .iter()
        .filter_map(|row| row.try_get_by::<String, _>("detail").ok())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        detail.contains("idx_memory_episode_path_code_path_ended_at"),
        "the path recall query must use its composite index: {detail}"
    );
    assert!(
        !detail.contains("SCAN memory_episode_path"),
        "the path recall query must not scan the path table: {detail}"
    );
}

/// Re-running the migration on an already-applied database is a no-op.
#[tokio::test]
async fn memory_path_search_second_run_is_noop() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    run_all_builtin_migrations(&conn).await.expect("first run");

    let receipts_before: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM schema_versions",
        ))
        .await
        .expect("count receipts")
        .expect("count row")
        .try_get_by_index(0)
        .expect("count value");

    let second = run_all_builtin_migrations(&conn)
        .await
        .expect("second run must not error");
    assert!(
        second.is_empty(),
        "second run must apply nothing: {second:?}"
    );

    let receipts_after: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM schema_versions",
        ))
        .await
        .expect("count receipts")
        .expect("count row")
        .try_get_by_index(0)
        .expect("count value");
    assert_eq!(
        receipts_before, receipts_after,
        "schema_versions must be unchanged"
    );
    assert!(table_exists(&conn, "memory_episode_path").await);
    assert!(table_exists(&conn, "memory_episode_search_doc").await);
}

/// `_down.sql` drops the two path/search-document tables in FK-reverse order,
/// leaving the DM-01 core tables intact.
#[tokio::test]
async fn memory_path_search_down_drops_all() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().expect("builtin registry must build clean");
    runner
        .run_pending_up_to(&conn, 2026092902)
        .await
        .expect("migrations through the memory schema window");
    assert!(table_exists(&conn, "memory_episode_path").await);
    assert!(table_exists(&conn, "memory_episode_search_doc").await);

    // The DM-10 migration is registered immediately above the DM-01 tip
    // (2026092901); rolling back to that tip applies only the DM-10 down.
    let rolled = runner
        .rollback_to(&conn, 2026092901)
        .await
        .expect("rollback to the DM-01 tip");
    assert_eq!(
        rolled,
        vec![2026092902],
        "only DM-10 was applied above the DM-01 tip"
    );

    assert!(!table_exists(&conn, "memory_episode_path").await);
    assert!(!table_exists(&conn, "memory_episode_search_doc").await);
    // DM-01 core tables survive the DM-10 down.
    assert!(table_exists(&conn, "memory_episode").await);
    assert!(table_exists(&conn, "memory_projection_state").await);
    assert_eq!(
        runner
            .current_version(&conn)
            .await
            .expect("current version"),
        Some(2026092901)
    );
}

/// A binary whose registry is truncated at the pre-memory tip (2026092701) must
/// treat a repository already at the DM-10 tip (2026092902) as a future schema
/// (UnsupportedFuture), while the full-resolved binary can still open it.
#[tokio::test]
async fn memory_path_search_simulated_old_runner_rejects_future_schema() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    all_builtin_runner()
        .expect("full runner")
        .run_pending_up_to(&conn, 2026092902)
        .await
        .expect("migrations through the memory schema window");
    assert_eq!(
        all_builtin_runner()
            .expect("full runner")
            .current_version_readonly(&conn)
            .await
            .expect("read current"),
        Some(2026092902),
        "the full-resolved binary sees the repository at the DM-10 tip"
    );

    // The pretend old binary: registry truncated to the pre-memory tip.
    let mut old = MigrationRunner::new();
    old.extend(
        builtin_migrations()
            .into_iter()
            .filter(|migration| migration.version <= 2026092701),
    )
    .expect("truncated registry must be strictly monotonic");
    let current = old
        .current_version_readonly(&conn)
        .await
        .expect("old runner reads the DB version")
        .expect("an applied version is recorded");
    let latest = old
        .max_registered_version()
        .expect("old binary registry tip");
    assert_eq!(current, 2026092902);
    assert_eq!(latest, 2026092701);

    // The old binary's future-schema predicate (current > latest) is exactly
    // the UnsupportedFuture branch used by `schema::inspect_schema_for_connection`.
    let compatibility = if current > latest {
        SchemaCompatibility::UnsupportedFuture {
            current_version: current,
            latest_version: Some(latest),
        }
    } else {
        SchemaCompatibility::Compatible {
            current_version: Some(current),
            latest_version: Some(latest),
        }
    };
    assert!(
        matches!(
            compatibility,
            SchemaCompatibility::UnsupportedFuture {
                current_version: 2026092902,
                latest_version: Some(2026092701)
            }
        ),
        "the old binary must refuse the DM-10-schema repository as UnsupportedFuture"
    );
}

/// DM-10 registers to the Repository role only; config databases stay untouched.
#[tokio::test]
#[serial(env)]
async fn memory_path_search_is_repository_role_only() {
    let fixture = ConfigDbFixture::new().expect("create config DB fixture");
    for (role, path) in [
        (
            DatabaseRole::GlobalConfig,
            fixture.global_db().to_path_buf(),
        ),
        (
            DatabaseRole::SystemConfig,
            fixture.system_db().to_path_buf(),
        ),
    ] {
        let conn = db::create_database_for_role(path.to_str().unwrap(), role)
            .await
            .expect("create config database");
        assert!(
            !table_exists(&conn, "memory_episode_path").await,
            "config database must not contain repository memory tables"
        );
        assert!(
            !table_exists(&conn, "memory_episode_search_doc").await,
            "config database must not contain repository memory tables"
        );
        conn.close().await.expect("close config database");
    }

    let repo_path = fixture.root().join("repo.db");
    let conn = db::create_database(repo_path.to_str().unwrap())
        .await
        .expect("create repository database");
    assert!(table_exists(&conn, "memory_episode_path").await);
    assert!(table_exists(&conn, "memory_episode_search_doc").await);
    let current = db::migration::current_builtin_schema_version_readonly(&conn)
        .await
        .expect("read repository tip")
        .expect("repository applied tip");
    assert_eq!(
        Some(current),
        all_builtin_runner().unwrap().max_registered_version(),
        "repository tip must be the DM-10 migration"
    );
    conn.close().await.expect("close repository database");
}

/// DM-08 AC7: Rolling back `2026092902_memory_path_search` after the FTS5
/// virtual table has been topped up must drop `memory_episode_fts` BEFORE its
/// external-content table, leaving zero `memory_episode_fts*` shadow tables in
/// `sqlite_master`.
#[tokio::test]
async fn memory_projection_down_leaves_no_fts_shadow_tables() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().expect("builtin registry must build clean");
    runner
        .run_pending_up_to(&conn, 2026092902)
        .await
        .expect("migrations through DM-10");

    conn.execute_unprepared(
        "INSERT INTO memory_episode VALUES
            ('ep', 'repo', 'commit', 'src', 'succeeded', NULL, 1, 2, NULL, NULL,
             'legacy', 'body', 'digest', 'derived-v1', 1);
         INSERT INTO memory_episode_search_doc VALUES (1, 'ep', 'legacy', 'body', 'a');
         CREATE VIRTUAL TABLE memory_episode_fts USING fts5(
             title, body, paths_text, content='memory_episode_search_doc', content_rowid='rowid',
             tokenize='unicode61 remove_diacritics 2');
         INSERT INTO memory_episode_fts(memory_episode_fts) VALUES('rebuild');",
    )
    .await
    .expect("populate the legacy external-content FTS5 index");
    let hits = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT rowid FROM memory_episode_fts WHERE memory_episode_fts MATCH 'legacy'",
        ))
        .await
        .expect("search the populated index");
    assert_eq!(hits.len(), 1);

    let before_fts = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT name FROM sqlite_master WHERE name GLOB 'memory_episode_fts*'",
        ))
        .await
        .expect("inspect sqlite_master before down");
    assert!(
        before_fts.len() > 1,
        "FTS5 virtual table and shadow tables must exist before down, found {}",
        before_fts.len()
    );

    let rolled = runner
        .rollback_to(&conn, 2026092901)
        .await
        .expect("rollback DM-10 with FTS5 active");
    assert_eq!(rolled, vec![2026092902]);

    let after_fts = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT name FROM sqlite_master WHERE name GLOB 'memory_episode_fts*'",
        ))
        .await
        .expect("inspect sqlite_master after down");
    assert!(
        after_fts.is_empty(),
        "down must leave zero memory_episode_fts* virtual or shadow tables, found {}",
        after_fts.len()
    );
    assert!(!table_exists(&conn, "memory_episode_search_doc").await);
    assert!(!table_exists(&conn, "memory_episode_path").await);
}

// ---- PI-07: the Repository agent_kind CHECK rebuild on its dedicated connection ----

/// The schema tip just below the `hermes` CHECK expansion.
const PRE_HERMES_TIP: i64 = 2026102201;
const HERMES_CHECK_VERSION: i64 = 2026103001;
/// The `pi` CHECK expansion (PI-01) above it. Taking a repository below the
/// hermes CHECK rolls it back first; opening it re-applies both.
const PI_CHECK_VERSION: i64 = 2026103101;
/// In-transaction failpoint stages of the rebuild, in order.
const CHECK_REBUILD_STAGES: [&str; 7] = [
    "claimed", "created", "copied", "dropped", "renamed", "restored", "verified",
];
const KINDS_BEFORE_HERMES: [&str; 8] = [
    "claude_code",
    "cursor",
    "codex",
    "gemini",
    "opencode",
    "copilot",
    "factory_ai",
    "grok",
];

/// A real repository (made by `libra init`) taken back to the schema below
/// the `hermes` CHECK expansion, with a session of every earlier kind, every
/// table that references `agent_session` populated, and a view naming it.
struct CheckRebuildRepo {
    root: TempDir,
    home: TempDir,
}

impl CheckRebuildRepo {
    fn db(&self) -> PathBuf {
        self.root.path().join(".libra").join("libra.db")
    }

    fn url(&self) -> String {
        format!("sqlite://{}", self.db().display())
    }

    /// `libra status` in the repository: opening it runs the pending
    /// migrations through the production path.
    fn open_with(&self, envs: &[(&str, &str)]) -> std::process::Command {
        let mut command = check_rebuild_libra(self.home.path());
        command.arg("status").current_dir(self.root.path());
        for (key, value) in envs {
            command.env(key, value);
        }
        command
    }

    fn open(&self, envs: &[(&str, &str)]) -> std::process::Output {
        self.open_with(envs).output().expect("run libra status")
    }
}

/// The `libra` binary with an environment of its own under `home`: other
/// tests of this binary change configuration and failpoint variables of the
/// shared process while it runs, so nothing the child reads is inherited.
fn check_rebuild_libra(home: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .env("LIBRA_TEST", "1")
        .env("LIBRA_TEST_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system-config.db"))
        .env("LIBRA_NO_HOOKS", "1");
    for key in [
        "LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT",
        "LIBRA_TEST_AGENT_KIND_CHECK_ABORT_AT",
        "LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT",
        "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
        "LIBRA_TEST_AGENT_KIND_CHECK_SIGNAL_AT",
        "LIBRA_TEST_AGENT_KIND_CHECK_SIGNAL_FILE",
    ] {
        command.env_remove(key);
    }
    command
}

async fn check_rebuild_exec(conn: &DatabaseConnection, sql: &str) {
    conn.execute_unprepared(sql)
        .await
        .unwrap_or_else(|error| panic!("exec {sql}: {error}"));
}

async fn pre_hermes_repository() -> CheckRebuildRepo {
    let repo = CheckRebuildRepo {
        root: tempfile::tempdir().expect("repo dir"),
        home: tempfile::tempdir().expect("home dir"),
    };
    let init = check_rebuild_libra(repo.home.path())
        .arg("init")
        .current_dir(repo.root.path())
        .output()
        .expect("run libra init");
    assert!(
        init.status.success(),
        "libra init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let conn = connect(&repo.url()).await;
    // Roll back SY-14, SY-09, and MC-03 above the forward-only I1048-05 barrier
    // first, then strip `2026120102_namespace_reference` from this synthetic
    // pre-hermes test fixture so `rollback_to` can rewind the remaining
    // reversible migrations down to `PRE_HERMES_TIP`.
    let runner = all_builtin_runner().expect("builtin registry");
    let rolled_back_above_barrier = runner
        .rollback_to(&conn, 2026120102)
        .await
        .expect("roll back reversible migrations above namespace_reference");
    assert_eq!(
        rolled_back_above_barrier,
        vec![2026120601, 2026120302, 2026120301, 2026120201]
    );
    check_rebuild_exec(&conn, "DROP TABLE IF EXISTS namespace_reference").await;
    check_rebuild_exec(
        &conn,
        "DELETE FROM schema_versions WHERE version = 2026120102",
    )
    .await;
    let rolled_back = runner
        .rollback_to(&conn, PRE_HERMES_TIP)
        .await
        .expect("take the repository below the hermes CHECK");
    // SY-01 (`symbolic_reference`) and PM-01 (`symbolic_ref`) are newer than
    // the hermes CHECK, so rolling back below hermes removes them first.
    assert_eq!(
        rolled_back,
        vec![
            2026120101,
            2026111702,
            PI_CHECK_VERSION,
            HERMES_CHECK_VERSION
        ]
    );
    for kind in KINDS_BEFORE_HERMES {
        check_rebuild_exec(
            &conn,
            &format!(
                "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, working_dir, metadata_json, redaction_report, started_at, last_event_at) VALUES ('sess-{kind}', '{kind}', 'provider-{kind}', 'stopped', '/work', '{{}}', '{{}}', 1, 1)"
            ),
        )
        .await;
    }
    for sql in [
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES ('cp-1', 'sess-claude_code', 'temporary', 'parent', 'tree', 'meta', 'traces', 1)",
        "INSERT INTO agent_session_commit (session_id, hash_kind, commit_oid) VALUES ('sess-claude_code', 'sha1', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')",
        "INSERT INTO agent_coverage_claim (session_id, logical_turn_key, coverage_schema_version, coverage_digest, completeness, revision, state, source_channel, created_at, updated_at) VALUES ('sess-claude_code', 'turn-1', 1, 'digest', 'incomplete', 0, 'reserved_live', 'live', 1, 1)",
        "INSERT INTO agent_coverage_revision (session_id, logical_turn_key, coverage_schema_version, revision, checkpoint_id, coverage_digest, completeness, source_channel, created_at) VALUES ('sess-claude_code', 'turn-1', 1, 1, 'cp-1', 'digest', 'incomplete', 'live', 1)",
        "INSERT INTO agent_coverage_conflict (session_id, logical_turn_key, coverage_schema_version, incumbent_revision, incumbent_digest, incumbent_checkpoint_id, incoming_digest, incoming_source_channel, incoming_observed_at, incoming_canonical_json, incoming_redaction_report_json) VALUES ('sess-claude_code', 'turn-1', 1, 0, 'digest', 'cp-1', 'incoming', 'live', 1, '{}', '{}')",
        "INSERT INTO agent_subagent_content_claim (parent_session_id, provider_kind, source_key, content_schema_version, current_revision, state, fence_token, created_at, updated_at) VALUES ('sess-claude_code', 'claude_code', 'key', 1, 0, 'idle', 0, 1, 1)",
        "INSERT INTO agent_subagent_content_revision (parent_session_id, provider_kind, source_key, content_schema_version, revision, checkpoint_id, content_digest, source_channel, partial, created_at) VALUES ('sess-claude_code', 'claude_code', 'key', 1, 1, 'cp-1', 'digest', 'live', 0, 1)",
        "INSERT INTO agent_subagent_link (content_checkpoint_id, parent_session_id, link_state, boundary_checkpoint_id, stable_subagent_id, created_at, updated_at) VALUES ('cp-1', 'sess-claude_code', 'resolved', 'cp-1', 'sub-1', 1, 1)",
        "INSERT INTO agent_import_tombstone (tombstone_id, agent_kind, provider_session_id, erased_session_id, erased_at) VALUES ('tomb-1', 'codex', 'erased-provider', 'codex__erased', 1)",
        // Arms the rebuild's test failpoints for this database only.
        "CREATE TABLE libra_test_agent_kind_check_failpoints (armed INTEGER)",
        "CREATE VIEW pi07_session_kinds AS SELECT session_id, agent_kind FROM agent_session",
        "CREATE VIEW \"pi07 quoted \"\"view\"\"\" AS SELECT session_id FROM agent_session",
        // Objects that depend on agent_session only indirectly: a view built on
        // a view of it, and a trigger on another table that writes to it.
        "CREATE VIEW pi07_session_kinds_named AS SELECT session_id FROM pi07_session_kinds",
        "CREATE TABLE pi07_touch (session_id TEXT NOT NULL)",
        // A populated child whose name needs quoting.
        "CREATE TABLE \"pi07 child records\" (session_id TEXT NOT NULL REFERENCES agent_session(session_id) ON DELETE CASCADE)",
        "INSERT INTO \"pi07 child records\" (session_id) VALUES ('sess-claude_code')",
        "CREATE TRIGGER pi07_touch_session AFTER INSERT ON pi07_touch BEGIN UPDATE agent_session SET last_event_at = last_event_at + 1 WHERE session_id = NEW.session_id; END",
    ] {
        check_rebuild_exec(&conn, sql).await;
    }
    // Every table that references agent_session holds a row the rebuild
    // must keep.
    for table in check_rebuild_texts(
        &conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name != 'agent_session' AND LOWER(sql) LIKE '%references%agent_session%' ORDER BY name",
    )
    .await
    {
        let rows = check_rebuild_texts(&conn, &format!("SELECT COUNT(*) || '' FROM `{table}`")).await;
        assert_ne!(rows, vec!["0".to_string()], "{table} is not populated");
    }
    conn.close().await.expect("close");
    repo
}

/// The `sqlite3 <path> <pragmas>` command a recovery message names (quoted
/// for the platform's shell) must target this repository's database file,
/// wherever the command ran.
fn assert_sqlite3_target(repo: &CheckRebuildRepo, line: &str, pragmas: &str) {
    let (open, between) = if cfg!(windows) {
        ("`sqlite3 \"", format!("\" \"{pragmas}\"`"))
    } else {
        ("`sqlite3 '", format!("' '{pragmas}'`"))
    };
    let start = line
        .find(open)
        .unwrap_or_else(|| panic!("no sqlite3 command in: {line}"))
        + open.len();
    let end = start
        + line[start..]
            .find(&between)
            .unwrap_or_else(|| panic!("no {pragmas} after the path in: {line}"));
    let named = std::path::PathBuf::from(&line[start..end]);
    assert_eq!(
        std::fs::canonicalize(&named).expect("the named database exists"),
        std::fs::canonicalize(repo.db()).expect("the repository database exists"),
        "{line}"
    );
}

/// The human `fatal:` line of a failed command's stderr.
fn fatal_line(stderr: &str) -> &str {
    stderr
        .lines()
        .find(|line| line.starts_with("fatal:"))
        .unwrap_or_default()
}

async fn check_rebuild_texts(conn: &DatabaseConnection, sql: &str) -> Vec<String> {
    conn.query_all_raw(Statement::from_string(conn.get_database_backend(), sql))
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("text column"))
        .collect()
}

/// Every table's rows (by value), and the schema, of the repository: what
/// a complete rebuild keeps and a failed one leaves exactly as it was.
#[derive(Debug, PartialEq, Eq)]
struct RepositoryDigest {
    rows: std::collections::BTreeMap<String, Vec<String>>,
    schema: Vec<String>,
}

impl RepositoryDigest {
    /// The rows of every table except the schema_versions ledger.
    fn data(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut rows = self.rows.clone();
        rows.remove("schema_versions");
        rows
    }
}

async fn repository_digest(repo: &CheckRebuildRepo) -> RepositoryDigest {
    let conn = connect(&repo.url()).await;
    let mut rows = std::collections::BTreeMap::new();
    for table in check_rebuild_texts(
        &conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .await
    {
        let columns =
            check_rebuild_texts(&conn, &format!("SELECT name FROM pragma_table_info('{table}')"))
                .await;
        let row = columns
            .iter()
            .map(|column| format!("quote(`{column}`)"))
            .collect::<Vec<_>>()
            .join(" || char(31) || ");
        let values = check_rebuild_texts(
            &conn,
            &format!("SELECT {row} AS r FROM `{table}` ORDER BY r"),
        )
        .await;
        rows.insert(table, values);
    }
    let schema = check_rebuild_texts(
        &conn,
        "SELECT type || '|' || name || '|' || COALESCE(sql, '') FROM sqlite_master ORDER BY type, name",
    )
    .await;
    conn.close().await.expect("close");
    RepositoryDigest { rows, schema }
}

async fn check_rebuild_state(repo: &CheckRebuildRepo) -> (bool, String) {
    let conn = connect(&repo.url()).await;
    let receipts = check_rebuild_texts(
        &conn,
        &format!(
            "SELECT version || '' FROM schema_versions WHERE version = {HERMES_CHECK_VERSION}"
        ),
    )
    .await;
    let ddl = check_rebuild_texts(
        &conn,
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'agent_session'",
    )
    .await;
    conn.close().await.expect("close");
    (receipts.len() == 1, ddl.concat())
}

/// After a complete rebuild: one receipt, the CHECK lists every earlier kind
/// and `hermes`, every row, index, trigger and view as before, and a clean
/// foreign-key and integrity check with foreign_keys ON.
async fn assert_check_rebuilt(repo: &CheckRebuildRepo, before: &RepositoryDigest) {
    let (receipt, ddl) = check_rebuild_state(repo).await;
    assert!(receipt, "the hermes receipt is recorded once");
    for kind in KINDS_BEFORE_HERMES.iter().chain(&["hermes"]) {
        assert!(ddl.contains(&format!("'{kind}'")), "{kind} missing: {ddl}");
    }
    let after = repository_digest(repo).await;
    // Tables created by migrations NEWER than the rollback point (PM-01's
    // `symbolic_ref`) legitimately appear only after the upgrade, so compare
    // every table that existed before the rebuild.
    let before_data = before.data();
    let after_data: std::collections::BTreeMap<_, _> = after
        .data()
        .into_iter()
        .filter(|(table, _)| before_data.contains_key(table))
        .collect();
    assert_eq!(
        after_data, before_data,
        "every row is kept, value for value"
    );
    let dependents = |digest: &RepositoryDigest| -> Vec<String> {
        digest
            .schema
            .iter()
            .filter(|entry| {
                !entry.starts_with("table|")
                    && !entry.starts_with("view|canonical_reference|")
                    && (entry.contains("agent_session") || entry.starts_with("view|"))
            })
            .cloned()
            .collect()
    };
    assert_eq!(
        dependents(&after),
        dependents(before),
        "indexes, triggers and views"
    );
    let conn = connect(&repo.url()).await;
    check_rebuild_exec(&conn, "PRAGMA foreign_keys = ON").await;
    assert!(
        check_rebuild_texts(&conn, "SELECT 'x' FROM pragma_foreign_key_check")
            .await
            .is_empty()
    );
    assert_eq!(
        check_rebuild_texts(&conn, "PRAGMA integrity_check").await,
        vec!["ok".to_string()]
    );
    assert_eq!(
        check_rebuild_texts(
            &conn,
            "SELECT COUNT(*) || '' FROM pi07_session_kinds WHERE agent_kind = 'grok'"
        )
        .await,
        vec!["1".to_string()],
        "the view still reads the rebuilt table"
    );
    assert_eq!(
        check_rebuild_texts(
            &conn,
            "SELECT COUNT(*) || '' FROM pi07_session_kinds_named WHERE session_id = 'sess-grok'"
        )
        .await,
        vec!["1".to_string()],
        "the view built on a view still reads the rebuilt table"
    );
    // The trigger on another table still writes to the rebuilt table; the
    // check runs in a transaction that is rolled back, leaving the data as is.
    check_rebuild_exec(
        &conn,
        "BEGIN;
         INSERT INTO pi07_touch (session_id) VALUES ('sess-grok');",
    )
    .await;
    assert_eq!(
        check_rebuild_texts(
            &conn,
            "SELECT last_event_at || '' FROM agent_session WHERE session_id = 'sess-grok'"
        )
        .await,
        vec!["2".to_string()],
        "the trigger on another table updates the rebuilt table"
    );
    check_rebuild_exec(&conn, "ROLLBACK").await;
    conn.close().await.expect("close");
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_keeps_every_row_and_dependent() {
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    let opened = repo.open(&[]);
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    assert_check_rebuilt(&repo, &before).await;
    // A second open finds the receipt and changes nothing.
    let rebuilt = repository_digest(&repo).await;
    assert!(repo.open(&[]).status.success());
    assert_eq!(repository_digest(&repo).await, rebuilt);
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_rolls_back_every_failed_step() {
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    for stage in CHECK_REBUILD_STAGES {
        let failed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", stage)]);
        assert!(!failed.status.success(), "{stage}: the open fails");
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains(
                "agent_kind hermes CHECK migration was rolled back and changed nothing (the CHECK and its schema_versions receipt are as before)"
            ),
            "{stage}: {stderr}"
        );
        assert!(
            stderr.contains(&format!("injected agent_kind CHECK failure at {stage}")),
            "{stage}: {stderr}"
        );
        assert_eq!(
            fatal_line(&stderr)
                .matches("CHECK migration was rolled back and changed nothing")
                .count(),
            1,
            "{stage}: the cause is reported once: {stderr}"
        );
        assert_eq!(
            repository_digest(&repo).await,
            before,
            "{stage}: the whole repository database is as before"
        );
    }
    let opened = repo.open(&[]);
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    assert_check_rebuilt(&repo, &before).await;
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_survives_a_crash_at_every_step() {
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    for stage in CHECK_REBUILD_STAGES {
        let crashed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_ABORT_AT", stage)]);
        assert!(!crashed.status.success(), "{stage}: the process aborts");
        // Opening the database rolls the interrupted transaction back.
        assert_eq!(
            repository_digest(&repo).await,
            before,
            "{stage}: a crash before the commit leaves the database as before"
        );
    }
    // A crash right after the commit keeps the complete rebuild.
    let crashed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_ABORT_AT", "committed")]);
    assert!(
        !crashed.status.success(),
        "the process aborts after the commit"
    );
    assert_check_rebuilt(&repo, &before).await;
    assert!(repo.open(&[]).status.success());
    assert_check_rebuilt(&repo, &before).await;
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_runs_once_under_concurrent_upgrades() {
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    let resume = repo.home.path().join("resume");
    let paused = repo.home.path().join("resume.paused");
    let resume_text = resume.display().to_string();
    // The first upgrade claims the receipt and pauses inside its
    // transaction; the second starts while it holds the write lock.
    let first = repo
        .open_with(&[
            ("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "claimed"),
            ("LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE", &resume_text),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the first upgrade");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !paused.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first upgrade never reached its claim"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // The second upgrade signals right before its own receipt claim, which
    // waits on the first one's write lock; it fails if it ever rebuilds.
    let claiming = repo.home.path().join("second-claiming");
    let claiming_text = claiming.display().to_string();
    let mut second = repo
        .open_with(&[
            ("LIBRA_TEST_AGENT_KIND_CHECK_SIGNAL_AT", "claiming"),
            ("LIBRA_TEST_AGENT_KIND_CHECK_SIGNAL_FILE", &claiming_text),
            ("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", "created"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the second upgrade");
    while !claiming.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the second upgrade never reached its claim"
        );
        assert!(
            second
                .try_wait()
                .expect("poll the second upgrade")
                .is_none(),
            "the second upgrade ended before reaching its claim"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        second
            .try_wait()
            .expect("poll the second upgrade")
            .is_none(),
        "the second upgrade waits on the first one's transaction"
    );
    std::fs::write(&resume, "go").expect("resume the first upgrade");
    let first = first.wait_with_output().expect("first upgrade");
    let second = second.wait_with_output().expect("second upgrade");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_check_rebuilt(&repo, &before).await;
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_refuses_an_unreviewed_check() {
    // A CHECK that is not the reviewed pre-hermes form: an extra kind, the
    // reviewed list with an expression that admits any kind, or another
    // constraint ahead of the reviewed CHECK.
    for (label, search, replacement, reason) in [
        (
            "extra kind",
            "'grok'",
            "'grok', 'mystery'",
            "agent_session's agent_kind CHECK is not the reviewed set this migration replaces (expected claude_code, cursor, codex, gemini, opencode, copilot, factory_ai, grok, found claude_code, cursor, codex, gemini, opencode, copilot, factory_ai, grok, mystery); the CHECK was not changed. Restore the repository's reviewed schema, for example from a backup, before retrying",
        ),
        (
            "wider expression",
            "'grok'",
            "'grok') OR 1 = 1 OR (1",
            "agent_session's agent_kind CHECK is not in the reviewed form (the CHECK is more than agent_kind IN (...))",
        ),
        (
            "decoy constraint",
            "NOT NULL CHECK(`agent_kind`",
            "NOT NULL CHECK('claude_code' IN ('claude_code', 'cursor')) CHECK(`agent_kind`",
            "agent_session's agent_kind CHECK is not in the reviewed form (the agent_kind column is not declared TEXT NOT NULL with only this CHECK)",
        ),
    ] {
        let repo = pre_hermes_repository().await;
        let conn = connect(&repo.url()).await;
        check_rebuild_exec(
            &conn,
            &format!(
                "PRAGMA writable_schema = ON;
                 UPDATE sqlite_master SET sql = replace(sql, '{}', '{}')
                 WHERE type = 'table' AND name = 'agent_session';
                 PRAGMA writable_schema = OFF;",
                search.replace('\'', "''"),
                replacement.replace('\'', "''")
            ),
        )
        .await;
        conn.close().await.expect("close");
        let (_, ddl) = check_rebuild_state(&repo).await;
        assert!(
            ddl.contains(replacement),
            "{label}: the fixture applies: {ddl}"
        );
        let before = repository_digest(&repo).await;
        let failed = repo.open(&[]);
        assert!(!failed.status.success(), "{label}");
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(stderr.contains(reason), "{label}: {stderr}");
        assert!(
            stderr.contains("CHECK migration was rolled back and changed nothing"),
            "{label}: {stderr}"
        );
        assert_eq!(repository_digest(&repo).await, before, "{label}");
    }
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_records_an_expanded_check_only_when_clean() {
    // The CHECK already lists hermes but the receipt is missing: nothing is
    // rebuilt, and the receipt is recorded only over a database that passes
    // the foreign-key and integrity checks.
    let repo = pre_hermes_repository().await;
    let conn = connect(&repo.url()).await;
    check_rebuild_exec(
        &conn,
        "PRAGMA writable_schema = ON;
         UPDATE sqlite_master SET sql = replace(sql, '''grok''', '''grok'', ''hermes''')
         WHERE type = 'table' AND name = 'agent_session';
         PRAGMA writable_schema = OFF;",
    )
    .await;
    conn.close().await.expect("close");
    let conn = connect(&repo.url()).await;
    check_rebuild_exec(
        &conn,
        "PRAGMA foreign_keys = OFF;
         INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES ('cp-dangling', 'no-such-session', 'temporary', 'parent', 'tree', 'meta', 'traces-dangling', 1);",
    )
    .await;
    conn.close().await.expect("close");
    let before = repository_digest(&repo).await;
    let failed = repo.open(&[]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains(
            "PRAGMA foreign_key_check reported 1 violation(s) before recording the receipt; the transaction will roll back"
        ),
        "{stderr}"
    );
    assert_eq!(
        repository_digest(&repo).await,
        before,
        "no receipt was recorded"
    );
    let conn = connect(&repo.url()).await;
    check_rebuild_exec(
        &conn,
        "DELETE FROM agent_checkpoint WHERE checkpoint_id = 'cp-dangling'",
    )
    .await;
    conn.close().await.expect("close");
    let rebuilt_before = repository_digest(&repo).await;
    let opened = repo.open(&[]);
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    let (receipt, ddl) = check_rebuild_state(&repo).await;
    assert!(receipt, "the receipt is recorded over a clean database");
    // `repo.open` also applies migrations newer than the snapshot, so only the
    // tables captured before are compared.
    let before_data = rebuilt_before.data();
    let after_data: std::collections::BTreeMap<_, _> = repository_digest(&repo)
        .await
        .data()
        .into_iter()
        .filter(|(table, _)| before_data.contains_key(table))
        .collect();
    assert_eq!(after_data, before_data, "nothing else changes");
    assert!(ddl.contains("'hermes'"), "{ddl}");
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_reports_a_failed_check_after_the_commit() {
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    // Opened from a subdirectory: the recovery command still names the
    // repository's own database file.
    let subdirectory = repo.root.path().join("nested").join("deeper");
    std::fs::create_dir_all(&subdirectory).expect("create a subdirectory");
    let failed = repo
        .open_with(&[("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", "committed")])
        .current_dir(&subdirectory)
        .output()
        .expect("run libra status from a subdirectory");
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains(
            "agent_kind hermes CHECK migration committed and was not rolled back, but the check with foreign_keys=ON afterwards failed: injected agent_kind CHECK failure at committed"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("rolled back and changed nothing"),
        "{stderr}"
    );
    assert_eq!(
        fatal_line(&stderr)
            .matches("CHECK migration committed and was not rolled back")
            .count(),
        1,
        "the cause is reported once: {stderr}"
    );
    assert_sqlite3_target(
        &repo,
        fatal_line(&stderr),
        "PRAGMA foreign_key_check; PRAGMA integrity_check;",
    );
    assert_check_rebuilt(&repo, &before).await;
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_rechecks_with_foreign_keys_on_after_the_commit() {
    let repo = pre_hermes_repository().await;
    let resume = repo.home.path().join("resume");
    let paused = repo.home.path().join("resume.paused");
    let resume_text = resume.display().to_string();
    let upgrade = repo
        .open_with(&[
            ("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "committed"),
            ("LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE", &resume_text),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the upgrade");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !paused.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the upgrade never committed"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Between the commit and the re-check, a row breaks a foreign key: only
    // the re-check on the migration connection can see it.
    let conn = connect(&repo.url()).await;
    check_rebuild_exec(
        &conn,
        "PRAGMA foreign_keys = OFF;
         INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES ('cp-dangling', 'no-such-session', 'temporary', 'parent', 'tree', 'meta', 'traces-dangling', 1);",
    )
    .await;
    conn.close().await.expect("close");
    std::fs::write(&resume, "go").expect("resume the upgrade");
    let upgrade = upgrade.wait_with_output().expect("upgrade");
    assert!(!upgrade.status.success());
    let stderr = String::from_utf8_lossy(&upgrade.stderr);
    assert!(
        stderr.contains(
            "agent_kind hermes CHECK migration committed and was not rolled back, but the check with foreign_keys=ON afterwards failed: PRAGMA foreign_key_check reported 1 violation(s). To recover, check the database with `sqlite3 "
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "`, repair or remove the rows it reports (or restore the database from a backup), then reopen the repository; do not edit schema_versions to retry"
        ),
        "{stderr}"
    );
    assert_sqlite3_target(
        &repo,
        fatal_line(&stderr),
        "PRAGMA foreign_key_check; PRAGMA integrity_check;",
    );
    let (receipt, ddl) = check_rebuild_state(&repo).await;
    assert!(receipt, "the committed rebuild keeps its receipt");
    assert!(ddl.contains("'hermes'"), "{ddl}");
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_finishes_an_in_memory_run_its_caller_abandoned() {
    // In memory, the caller's single connection is the only one. A caller
    // cancelled inside the rebuild must not leave it with foreign_keys off:
    // the rebuild finishes on its own and restores it.
    let conn = connect("sqlite::memory:").await;
    let runner = all_builtin_runner().expect("builtin registry");
    runner
        .run_pending_up_to(&conn, PRE_HERMES_TIP)
        .await
        .expect("migrate below the hermes CHECK");
    // The repository bootstrap owns ai_thread, which agent_session references.
    check_rebuild_exec(
        &conn,
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY);
         CREATE TABLE libra_test_agent_kind_check_failpoints (armed INTEGER);",
    )
    .await;
    check_rebuild_exec(
        &conn,
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, working_dir, metadata_json, redaction_report, started_at, last_event_at) VALUES ('sess-grok', 'grok', 'provider-grok', 'stopped', '/work', '{}', '{}', 1, 1)",
    )
    .await;
    let foreign_keys = |conn: DatabaseConnection| async move {
        check_rebuild_texts(&conn, "SELECT foreign_keys || '' FROM pragma_foreign_keys").await
    };
    let before = foreign_keys(conn.clone()).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let resume = dir.path().join("resume");
    let paused = dir.path().join("resume.paused");
    let _test = ScopedEnvVar::set("LIBRA_TEST", "1");
    let _pause = ScopedEnvVar::set("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "claimed");
    let _resume = ScopedEnvVar::set(
        "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
        resume.as_os_str(),
    );
    {
        let upgrade = runner.run_pending(&conn);
        tokio::pin!(upgrade);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            tokio::select! {
                result = &mut upgrade => panic!("the upgrade ended before it was cancelled: {result:?}"),
                () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
            if paused.exists() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the upgrade never claimed"
            );
        }
        // Leaving the block drops (cancels) the caller's future.
    }
    std::fs::write(&resume, "go").expect("resume the rebuild");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let receipts = check_rebuild_texts(
            &conn,
            &format!(
                "SELECT version || '' FROM schema_versions WHERE version = {HERMES_CHECK_VERSION}"
            ),
        )
        .await;
        if receipts.len() == 1 && foreign_keys(conn.clone()).await == before {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the abandoned rebuild did not finish and restore foreign_keys"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let ddl = check_rebuild_texts(
        &conn,
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'agent_session'",
    )
    .await
    .concat();
    assert!(ddl.contains("'hermes'"), "{ddl}");
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_never_falls_back_when_the_file_lookup_fails() {
    // A file database whose name cannot be read is refused; it is never
    // rebuilt on the caller's connection as if it were in memory.
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    let failed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", "lookup")]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains(
            "could not find the repository database file for the agent_kind CHECK migration (injected agent_kind CHECK failure at lookup); nothing was changed. Reopen the repository to retry"
        ),
        "{stderr}"
    );
    assert_eq!(repository_digest(&repo).await, before);
    let opened = repo.open(&[]);
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    assert_check_rebuilt(&repo, &before).await;
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_rechecks_a_lost_claim_with_foreign_keys_on() {
    // An upgrader that loses the receipt claim to a concurrent one still
    // checks the database with foreign_keys ON before it reports success.
    let repo = pre_hermes_repository().await;
    let home = repo.home.path();
    let wait_for = |path: &std::path::Path, what: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !path.exists() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let winner_resume = home.join("winner-resume");
    let winner_resume_text = winner_resume.display().to_string();
    let winner = repo
        .open_with(&[
            ("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "claimed"),
            (
                "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
                &winner_resume_text,
            ),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the winner");
    wait_for(
        &home.join("winner-resume.paused"),
        "the winner never claimed",
    );
    // The loser read the schema while the receipt was not yet committed and
    // is about to claim it; once it has lost, it pauses before its check.
    let loser_resume = home.join("loser-resume");
    let loser_resume_text = loser_resume.display().to_string();
    let claiming = home.join("loser-claiming");
    let claiming_text = claiming.display().to_string();
    let loser = repo
        .open_with(&[
            ("LIBRA_TEST_AGENT_KIND_CHECK_SIGNAL_AT", "claiming"),
            ("LIBRA_TEST_AGENT_KIND_CHECK_SIGNAL_FILE", &claiming_text),
            ("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "committed"),
            (
                "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
                &loser_resume_text,
            ),
            ("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", "created"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the loser");
    wait_for(&claiming, "the loser never reached its claim");
    std::fs::write(&winner_resume, "go").expect("resume the winner");
    let winner = winner.wait_with_output().expect("winner");
    assert!(
        winner.status.success(),
        "{}",
        String::from_utf8_lossy(&winner.stderr)
    );
    wait_for(
        &home.join("loser-resume.paused"),
        "the loser never reached its check after losing the claim",
    );
    // After the winner's commit, a row breaks a foreign key.
    let conn = connect(&repo.url()).await;
    check_rebuild_exec(
        &conn,
        "PRAGMA foreign_keys = OFF;
         INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES ('cp-dangling', 'no-such-session', 'temporary', 'parent', 'tree', 'meta', 'traces-dangling', 1);",
    )
    .await;
    conn.close().await.expect("close");
    std::fs::write(&loser_resume, "go").expect("resume the loser");
    let loser = loser.wait_with_output().expect("loser");
    assert!(!loser.status.success(), "the loser does not report success");
    let stderr = String::from_utf8_lossy(&loser.stderr);
    assert!(
        stderr.contains(
            "agent_kind hermes CHECK migration was already recorded by another process, but the check with foreign_keys=ON afterwards failed: PRAGMA foreign_key_check reported 1 violation(s)"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("rolled back"), "{stderr}");
    let (receipt, ddl) = check_rebuild_state(&repo).await;
    assert!(receipt, "the winner's receipt stays");
    assert!(ddl.contains("'hermes'"), "{ddl}");
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_ignores_failpoints_outside_tests() {
    // The failpoints need both LIBRA_TEST=1 and the marker table: without
    // either, every failpoint variable — an abort included — is ignored and
    // the rebuild completes.
    let every_failpoint = [
        ("LIBRA_TEST_AGENT_KIND_CHECK_ABORT_AT", "claimed"),
        (
            "LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT",
            "lookup,foreign_keys,copied,commit",
        ),
        ("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "created"),
    ];
    for label in ["without LIBRA_TEST", "without the marker table"] {
        let repo = pre_hermes_repository().await;
        if label == "without the marker table" {
            let conn = connect(&repo.url()).await;
            check_rebuild_exec(&conn, "DROP TABLE libra_test_agent_kind_check_failpoints").await;
            conn.close().await.expect("close");
        }
        let before = repository_digest(&repo).await;
        let resume = repo.home.path().join("never-written");
        let mut command = repo.open_with(&every_failpoint);
        command.env(
            "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
            resume.as_os_str(),
        );
        if label == "without LIBRA_TEST" {
            command.env_remove("LIBRA_TEST");
        }
        let opened = command.output().expect("run libra status");
        assert!(
            opened.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&opened.stderr)
        );
        assert!(
            !repo.home.path().join("never-written.paused").exists(),
            "{label}: no failpoint paused"
        );
        assert_check_rebuilt(&repo, &before).await;
    }
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_reports_a_foreign_keys_setup_failure() {
    // A failure before the transaction (reading or turning off foreign_keys,
    // or BEGIN itself) changes nothing, closes the connection and says so; a
    // failed BEGIN is not called a rollback.
    for (stage, text, check) in [
        (
            "foreign_keys",
            "agent_kind hermes CHECK migration could not read or turn off foreign_keys on its connection (injected agent_kind CHECK failure at foreign_keys); nothing was changed and the connection was closed. Reopen the repository to retry; if this keeps failing, check the database with `sqlite3 ",
            "PRAGMA integrity_check;",
        ),
        (
            "begin",
            "agent_kind hermes CHECK migration could not start its transaction (injected agent_kind CHECK failure at begin); nothing was changed and the connection was closed. Reopen the repository to retry",
            "",
        ),
    ] {
        let repo = pre_hermes_repository().await;
        let before = repository_digest(&repo).await;
        let failed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", stage)]);
        assert!(!failed.status.success(), "{stage}");
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(stderr.contains(text), "{stage}: {stderr}");
        assert!(!stderr.contains("rolled back"), "{stage}: {stderr}");
        if !check.is_empty() {
            assert_sqlite3_target(&repo, fatal_line(&stderr), check);
        }
        assert_eq!(repository_digest(&repo).await, before, "{stage}");
        let opened = repo.open(&[]);
        assert!(
            opened.status.success(),
            "{stage}: {}",
            String::from_utf8_lossy(&opened.stderr)
        );
        assert_check_rebuilt(&repo, &before).await;
    }
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_reports_a_foreign_keys_restore_failure() {
    // foreign_keys cannot be restored after the transaction ended: the
    // connection is closed instead of being returned, and the message says
    // what the transaction did and how to check the database.
    for (label, stages, text, committed) in [
        (
            "after a commit",
            "restore",
            "agent_kind hermes CHECK migration committed (it was not rolled back), but foreign_keys could not be restored on its connection, which was closed instead of being returned. Reopen the repository to continue; to verify the database, check the database with `sqlite3 ",
            true,
        ),
        (
            "after a rollback",
            "copied,restore",
            "agent_kind hermes CHECK migration was rolled back and changed nothing (injected agent_kind CHECK failure at copied), but foreign_keys could not be restored on its connection, which was closed instead of being returned. Fix the cause, then reopen the repository to retry; if it does not open, check the database with `sqlite3 ",
            false,
        ),
    ] {
        let repo = pre_hermes_repository().await;
        let before = repository_digest(&repo).await;
        let failed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", stages)]);
        assert!(!failed.status.success(), "{label}");
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(stderr.contains(text), "{label}: {stderr}");
        assert_sqlite3_target(
            &repo,
            fatal_line(&stderr),
            "PRAGMA foreign_key_check; PRAGMA integrity_check;",
        );
        if committed {
            assert_check_rebuilt(&repo, &before).await;
        } else {
            assert_eq!(repository_digest(&repo).await, before, "{label}");
            let opened = repo.open(&[]);
            assert!(
                opened.status.success(),
                "{label}: {}",
                String::from_utf8_lossy(&opened.stderr)
            );
            assert_check_rebuilt(&repo, &before).await;
        }
    }
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_reports_an_unknown_outcome_when_commit_or_rollback_fails() {
    // A failed COMMIT, or a failed ROLLBACK after a failed step, does not
    // establish what happened: it is reported as unknown, never as a
    // rollback, and the connection is closed.
    for (label, stages, detail) in [
        (
            "commit",
            "commit",
            "(its commit failed: injected agent_kind CHECK failure at commit)",
        ),
        (
            "rollback",
            "copied,rollback",
            "(injected agent_kind CHECK failure at copied, and then its rollback failed: injected agent_kind CHECK failure at rollback)",
        ),
    ] {
        let repo = pre_hermes_repository().await;
        let before = repository_digest(&repo).await;
        let failed = repo.open(&[("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", stages)]);
        assert!(!failed.status.success(), "{label}");
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains(&format!(
                "agent_kind hermes CHECK migration ended with an unknown outcome {detail}; its connection was closed. Reopen the repository: the migration runs again if its schema_versions receipt was not recorded."
            )),
            "{label}: {stderr}"
        );
        assert!(
            !stderr.contains("rolled back and changed nothing"),
            "{label}: {stderr}"
        );
        // Closing the connection ended its open transaction.
        assert_eq!(repository_digest(&repo).await, before, "{label}");
        let opened = repo.open(&[]);
        assert!(
            opened.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&opened.stderr)
        );
        assert_check_rebuilt(&repo, &before).await;
    }
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_discards_a_failed_in_memory_connection() {
    // A failed rebuild never hands its connection back: in memory that is
    // the database's only connection, so the caller's pool then opens a new,
    // empty database instead of reusing the failed one — whether a step
    // failed (and was rolled back) or foreign_keys read back as still on.
    for (stage, text) in [
        (
            "copied",
            "CHECK migration was rolled back and changed nothing",
        ),
        (
            "foreign_keys_off",
            "could not turn foreign_keys off before rebuilding agent_session; the CHECK was not changed and the connection was closed",
        ),
        (
            "restore",
            "foreign_keys could not be restored on its connection, which was closed instead of being returned",
        ),
    ] {
        let conn = connect("sqlite::memory:").await;
        all_builtin_runner()
            .expect("builtin registry")
            .run_pending_up_to(&conn, PRE_HERMES_TIP)
            .await
            .expect("migrate below the hermes CHECK");
        check_rebuild_exec(
            &conn,
            "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY);
         CREATE TABLE libra_test_agent_kind_check_failpoints (armed INTEGER);",
        )
        .await;
        let _test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _fail = ScopedEnvVar::set("LIBRA_TEST_AGENT_KIND_CHECK_FAIL_AT", stage);
        let error = all_builtin_runner()
            .expect("builtin registry")
            .run_pending(&conn)
            .await
            .expect_err("the injected failure fails the rebuild");
        assert!(error.to_string().contains(text), "{stage}: {error}");
        assert_eq!(
            check_rebuild_texts(
                &conn,
                "SELECT COUNT(*) || '' FROM sqlite_master WHERE name = 'agent_session'"
            )
            .await,
            vec!["0".to_string()],
            "{stage}: the failed connection was discarded, not returned"
        );
    }
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_holds_the_in_memory_connection_until_restored() {
    // In memory the rebuild holds the caller's only connection from turning
    // foreign_keys off until it is restored: paused after its commit (still
    // before the restore), the caller cannot receive that connection.
    let conn = connect("sqlite::memory:").await;
    all_builtin_runner()
        .expect("builtin registry")
        .run_pending_up_to(&conn, PRE_HERMES_TIP)
        .await
        .expect("migrate below the hermes CHECK");
    check_rebuild_exec(
        &conn,
        "CREATE TABLE IF NOT EXISTS ai_thread (thread_id TEXT PRIMARY KEY);
         CREATE TABLE libra_test_agent_kind_check_failpoints (armed INTEGER);",
    )
    .await;
    let foreign_keys = |conn: DatabaseConnection| async move {
        check_rebuild_texts(&conn, "SELECT foreign_keys || '' FROM pragma_foreign_keys").await
    };
    let before = foreign_keys(conn.clone()).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let resume = dir.path().join("resume");
    let paused = dir.path().join("resume.paused");
    let _test = ScopedEnvVar::set("LIBRA_TEST", "1");
    let _pause = ScopedEnvVar::set("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "committed");
    let _resume = ScopedEnvVar::set(
        "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
        resume.as_os_str(),
    );
    let upgrade = tokio::spawn({
        let conn = conn.clone();
        async move {
            all_builtin_runner()
                .expect("builtin registry")
                .run_pending_up_to(&conn, HERMES_CHECK_VERSION)
                .await
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !paused.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the rebuild never committed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            foreign_keys(conn.clone())
        )
        .await
        .is_err(),
        "the caller received the connection before foreign_keys was restored"
    );
    std::fs::write(&resume, "go").expect("resume the rebuild");
    let applied = upgrade
        .await
        .expect("join the upgrade")
        .expect("the upgrade completes");
    assert_eq!(applied, vec![HERMES_CHECK_VERSION]);
    assert_eq!(foreign_keys(conn.clone()).await, before);
}

#[tokio::test]
#[serial(env)]
async fn agent_kind_check_rebuild_discards_a_cancelled_connection() {
    let repo = pre_hermes_repository().await;
    let before = repository_digest(&repo).await;
    let caller = connect(&repo.url()).await;
    check_rebuild_exec(&caller, "PRAGMA foreign_keys = ON").await;
    let foreign_keys = |conn: DatabaseConnection| async move {
        check_rebuild_texts(&conn, "SELECT foreign_keys || '' FROM pragma_foreign_keys").await
    };
    let resume = repo.home.path().join("resume");
    let paused = repo.home.path().join("resume.paused");
    {
        let _test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _pause = ScopedEnvVar::set("LIBRA_TEST_AGENT_KIND_CHECK_PAUSE_AT", "claimed");
        let _resume = ScopedEnvVar::set(
            "LIBRA_TEST_AGENT_KIND_CHECK_RESUME_FILE",
            resume.as_os_str(),
        );
        let runner = all_builtin_runner().expect("builtin registry");
        let upgrade = runner.run_pending(&caller);
        tokio::pin!(upgrade);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            tokio::select! {
                result = &mut upgrade => panic!("the upgrade ended before it was cancelled: {result:?}"),
                () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
            if paused.exists() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the upgrade never claimed"
            );
        }
        // The rebuild now holds its transaction, with foreign_keys off, on
        // its own connection: the caller's connection is free at once and
        // still has foreign_keys on.
        let during = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            foreign_keys(caller.clone()),
        )
        .await
        .expect("the caller's connection is not held by the rebuild");
        assert_eq!(during, vec!["1".to_string()]);
        // Leaving the block drops (cancels) the upgrade.
    }
    assert_eq!(
        foreign_keys(caller.clone()).await,
        vec!["1".to_string()],
        "the caller's connection never had foreign_keys turned off"
    );
    caller.close().await.expect("close the caller");
    // The cancelled transaction is gone with its connection: the repository
    // is as before, and the next open completes the rebuild.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if repository_digest(&repo).await == before {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the cancelled rebuild left changes behind"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let opened = repo.open(&[]);
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    assert_check_rebuilt(&repo, &before).await;
}

#[tokio::test]
async fn agent_kind_check_rebuild_leaves_ordinary_migrations_on_the_pool() {
    // An ordinary migration runs on the caller's connection, as before; only
    // the reviewed agent_kind versions take the dedicated path.
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    check_rebuild_exec(&conn, "PRAGMA foreign_keys = ON").await;
    let mut runner = MigrationRunner::new();
    runner
        .register(Migration {
            version: 1,
            name: "pi07_ordinary",
            up: "CREATE TABLE pi07_ordinary (id INTEGER PRIMARY KEY);",
            down: Some("DROP TABLE pi07_ordinary;"),
        })
        .expect("register");
    assert_eq!(runner.run_pending(&conn).await.expect("apply"), vec![1]);
    assert_eq!(
        check_rebuild_texts(
            &conn,
            "SELECT name FROM sqlite_master WHERE name = 'pi07_ordinary'"
        )
        .await,
        vec!["pi07_ordinary".to_string()]
    );
    assert_eq!(
        check_rebuild_texts(&conn, "SELECT foreign_keys || '' FROM pragma_foreign_keys").await,
        vec!["1".to_string()]
    );
    // The reviewed SQL itself refuses to run outside the dedicated path.
    let hermes = builtin_migrations()
        .into_iter()
        .find(|migration| migration.version == HERMES_CHECK_VERSION)
        .expect("hermes migration");
    assert!(hermes.up.contains("RAISE(ABORT"));
}

async fn capture_has_table(conn: &DatabaseConnection, table: &str) -> bool {
    conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
        [table.into()],
    ))
    .await
    .unwrap()
    .is_some()
}

async fn capture_count(conn: &DatabaseConnection, table: &str) -> i64 {
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            format!("SELECT COUNT(*) FROM \"{table}\""),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get_by_index(0).unwrap()
}

async fn capture_schema_max(conn: &DatabaseConnection) -> Option<i64> {
    db::schema::current_schema_version_for_role(conn, DatabaseRole::Repository)
        .await
        .unwrap()
}

fn capture_storage(dir: &Path) -> PathBuf {
    let storage = dir.join(".libra");
    std::fs::create_dir_all(&storage).unwrap();
    storage
}

async fn capture_repository(dir: &Path) -> PathBuf {
    let storage = capture_storage(dir);
    let database = storage.join("libra.db");
    db::create_database(database.to_str().unwrap())
        .await
        .unwrap();
    storage
}

async fn insert_capture_sessions(database: &Path, count: usize, payload: &str) {
    let conn = db::establish_connection(database.to_str().unwrap())
        .await
        .unwrap();
    for index in 0..count {
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, started_at, last_event_at
             ) VALUES (?, 'claude_code', ?, 'active', '/work', ?, ?, ?)",
            [
                format!("session-{index}").into(),
                format!("provider-{index}").into(),
                payload.into(),
                (index as i64).into(),
                (index as i64).into(),
            ],
        ))
        .await
        .unwrap();
    }
    conn.close().await.unwrap();
}

async fn capture_i64(conn: &DatabaseConnection, sql: &str) -> i64 {
    conn.query_one_raw(Statement::from_string(
        conn.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get_by_index(0)
    .unwrap()
}

async fn capture_text(conn: &DatabaseConnection, sql: &str) -> String {
    conn.query_one_raw(Statement::from_string(
        conn.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get_by_index(0)
    .unwrap()
}

async fn capture_pairs(conn: &DatabaseConnection, sql: &str) -> Vec<(String, String)> {
    conn.query_all_raw(Statement::from_string(
        conn.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        (
            row.try_get_by_index::<String>(0).unwrap(),
            row.try_get_by_index::<String>(1).unwrap(),
        )
    })
    .collect()
}

async fn capture_session_ids(conn: &DatabaseConnection) -> Vec<String> {
    conn.query_all_raw(Statement::from_string(
        conn.get_database_backend(),
        "SELECT session_id FROM agent_session ORDER BY session_id".to_owned(),
    ))
    .await
    .unwrap()
    .into_iter()
    .map(|row| row.try_get_by_index(0).unwrap())
    .collect()
}

async fn seed_capture_database(storage: &Path, extra_sql: &str) {
    let private_dir = storage.join("private");
    std::fs::create_dir_all(&private_dir).unwrap();
    #[cfg(unix)]
    {
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = private_dir.join("capture.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    conn.execute_unprepared(db::schema::CAPTURE_DATABASE_SQL)
        .await
        .unwrap();
    conn.execute_unprepared(&format!(
        "INSERT OR IGNORE INTO schema_versions(version,name,applied_at) VALUES({},'{}','2000-01-01T00:00:00Z')",
        db::schema::CAPTURE_SCHEMA_VERSION,
        db::schema::CAPTURE_SCHEMA_NAME,
    ))
    .await
    .unwrap();
    if !extra_sql.is_empty() {
        conn.execute_unprepared(extra_sql).await.unwrap();
    }
    conn.close().await.unwrap();
    #[cfg(unix)]
    {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

async fn insert_bridge_allocation(database: &Path, count: i64) {
    let conn = db::establish_connection(database.to_str().unwrap())
        .await
        .unwrap();
    conn.execute_unprepared(
        "INSERT INTO agent_bridge_session(bridge_session_id,source,repository_id,session_state,created_at,updated_at) VALUES('b1','deepseek-harness','repo','open',1,1)",
    )
    .await
    .unwrap();
    for id in 1..=count {
        conn.execute_unprepared(&format!(
            "INSERT INTO agent_bridge_event(event_id,bridge_session_id,event_seq,event_type,payload_sha256,payload,created_at) VALUES({id},'b1',{id},'test','digest','{{}}',1)"
        ))
        .await
        .unwrap();
        conn.execute_unprepared(&format!(
            "INSERT INTO agent_bridge_link(link_id,bridge_session_id,source_type,source_id,target_type,target_id,created_at) VALUES({id},'b1','event','e{id}','commit','c{id}',1)"
        ))
        .await
        .unwrap();
    }
    conn.close().await.unwrap();
}

async fn next_bridge_allocation(capture: &DatabaseConnection, kind: &str) -> i64 {
    let (sql, query) = if kind == "event" {
        (
            "INSERT INTO agent_bridge_event(bridge_session_id,event_seq,event_type,payload_sha256,payload,created_at) VALUES('b1',1000,'test','digest','{}',2)",
            "SELECT event_id FROM agent_bridge_event WHERE event_seq=1000",
        )
    } else {
        (
            "INSERT INTO agent_bridge_link(bridge_session_id,source_type,source_id,target_type,target_id,created_at) VALUES('b1','event','allocated','commit','allocated',2)",
            "SELECT link_id FROM agent_bridge_link WHERE source_id='allocated'",
        )
    };
    capture.execute_unprepared(sql).await.unwrap();
    capture_i64(capture, query).await
}

#[tokio::test]
async fn capture_db_new_repository_creates_private_capture_database() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let before = capture_schema_max(
        &db::establish_connection(storage.join("libra.db").to_str().unwrap())
            .await
            .unwrap(),
    )
    .await;
    let capture = store::open(&storage, Duration::from_secs(5)).await.unwrap();
    #[cfg(unix)]
    {
        let private_dir = storage.join("private");
        let mode = std::fs::metadata(&private_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let file_mode = std::fs::metadata(private_dir.join("capture.db"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
    }
    assert_eq!(
        db::schema::current_schema_version_for_role(&capture, DatabaseRole::Capture)
            .await
            .unwrap(),
        Some(db::schema::CAPTURE_SCHEMA_VERSION)
    );
    assert_eq!(
        capture_schema_max(
            &db::establish_connection(storage.join("libra.db").to_str().unwrap())
                .await
                .unwrap()
        )
        .await,
        before
    );
    let journal: String = capture
        .query_one_raw(Statement::from_string(
            capture.get_database_backend(),
            "PRAGMA journal_mode".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(journal.to_ascii_lowercase(), "delete");
    let synchronous: i64 = capture
        .query_one_raw(Statement::from_string(
            capture.get_database_backend(),
            "PRAGMA synchronous".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(synchronous, 2);
    let databases: i64 = capture
        .query_one_raw(Statement::from_string(
            capture.get_database_backend(),
            "SELECT COUNT(*) FROM pragma_database_list".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(databases, 1);
    assert!(capture_has_table(&capture, "agent_session").await);
    assert!(
        !builtin_migrations()
            .iter()
            .any(|migration| migration.version == db::schema::CAPTURE_SCHEMA_VERSION)
    );
    assert_eq!(
        db::schema::migrations_for_role(DatabaseRole::Capture)
            .iter()
            .map(|migration| migration.version)
            .collect::<Vec<_>>(),
        vec![db::schema::CAPTURE_SCHEMA_VERSION]
    );
    for role in [
        DatabaseRole::Repository,
        DatabaseRole::GlobalConfig,
        DatabaseRole::SystemConfig,
        DatabaseRole::Derived,
    ] {
        assert!(
            db::schema::migrations_for_role(role)
                .iter()
                .all(|migration| migration.version != db::schema::CAPTURE_SCHEMA_VERSION),
            "{role} must not receive the capture receipt"
        );
    }
    let refused = dir.path().join("refused-capture.db");
    let error = db::create_database_for_role(refused.to_str().unwrap(), DatabaseRole::Capture)
        .await
        .expect_err("repository creation must not open the capture role");
    assert!(error.to_string().contains("capture store"));
    assert!(!refused.exists());
}

#[tokio::test]
async fn capture_db_copy_is_reentrant_and_batched() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    let payload = "t".repeat(1024);
    insert_capture_sessions(&repository, CAPTURE_COPY_BATCH + 1, &payload).await;
    CAPTURE_COPY_BATCH_PEAK.store(0, Ordering::Relaxed);
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        capture_count(&capture, "agent_session").await,
        (CAPTURE_COPY_BATCH + 1) as i64
    );
    assert_eq!(
        CAPTURE_COPY_BATCH_PEAK.load(Ordering::Relaxed),
        CAPTURE_COPY_BATCH
    );
    store::copy_catalog_from_repository(&capture, &repository)
        .await
        .unwrap();
    assert_eq!(
        capture_count(&capture, "agent_session").await,
        (CAPTURE_COPY_BATCH + 1) as i64
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(
        !capture_has_table(&source, "agent_session").await,
        "a complete copy removes the repository capture table"
    );
    assert!(capture_has_table(&source, "config_kv").await);
    source.close().await.unwrap();
    let reopened = store::open(&storage, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        capture_count(&reopened, "agent_session").await,
        (CAPTURE_COPY_BATCH + 1) as i64
    );
}

#[tokio::test]
async fn capture_db_copy_keeps_rows_guarded_by_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_capture_sessions(&repository, 1, "{}").await;
    let conn = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_import_tombstone (
            tombstone_id, agent_kind, provider_session_id, erased_session_id, erased_at
         ) VALUES ('tomb-1', 'claude_code', 'provider-0', 'session-0', 1)"
            .to_owned(),
    ))
    .await
    .unwrap();
    conn.close().await.unwrap();
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("tombstoned catalog rows must copy");
    assert_eq!(capture_count(&capture, "agent_session").await, 1);
    assert_eq!(capture_count(&capture, "agent_import_tombstone").await, 1);
}

#[tokio::test]
async fn capture_ordinary_copy_keeps_distinct_sessions_that_share_a_hidden_rowid() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    source
        .execute_unprepared(
            "INSERT INTO agent_session(rowid,session_id,agent_kind,provider_session_id,state,working_dir,started_at,last_event_at) VALUES(1,'session-A','claude_code','provider-A','active','/work',1,1)",
        )
        .await
        .unwrap();
    source.close().await.unwrap();
    seed_capture_database(
        &storage,
        "INSERT INTO agent_session(rowid,session_id,agent_kind,provider_session_id,state,working_dir,started_at,last_event_at) VALUES(1,'session-B','claude_code','provider-B','active','/work',1,1)",
    )
    .await;
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("distinct business keys must survive a shared hidden rowid");
    assert_eq!(
        capture_session_ids(&capture).await,
        vec!["session-A".to_string(), "session-B".to_string()]
    );
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        1
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(
        !capture_has_table(&source, "agent_session").await,
        "detach must succeed after both sessions are present"
    );
    source.close().await.unwrap();
}

#[tokio::test]
async fn capture_ordinary_copy_replays_existing_business_keys() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_capture_sessions(&repository, 1, "{}").await;
    seed_capture_database(
        &storage,
        "INSERT INTO agent_session(session_id,agent_kind,provider_session_id,state,working_dir,metadata_json,started_at,last_event_at) VALUES('session-0','claude_code','provider-0','active','/work','{}',0,0)",
    )
    .await;
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("an existing business key is an idempotent replay");
    assert_eq!(capture_count(&capture, "agent_session").await, 1);
    assert_eq!(
        capture_session_ids(&capture).await,
        vec!["session-0".to_string()]
    );
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        1
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source, "agent_session").await);
    source.close().await.unwrap();
}

#[tokio::test]
async fn capture_ordinary_copy_completes_a_partial_catalog_without_a_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_capture_sessions(&repository, 2, "{}").await;
    seed_capture_database(
        &storage,
        "INSERT INTO agent_session(session_id,agent_kind,provider_session_id,state,working_dir,metadata_json,started_at,last_event_at) VALUES('session-0','claude_code','provider-0','active','/work','{}',0,0)",
    )
    .await;
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("a partial capture without a receipt must finish the copy");
    assert_eq!(
        capture_session_ids(&capture).await,
        vec!["session-0".to_string(), "session-1".to_string()]
    );
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        1
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source, "agent_session").await);
    source.close().await.unwrap();
}

#[cfg(feature = "test-bridge-hooks")]
#[tokio::test]
async fn capture_ordinary_copy_retries_after_failure_before_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_capture_sessions(&repository, 2, "{}").await;
    let guard = store::arm_copy_interrupt(&repository, 3).expect("arm copy interrupt");
    let interrupted = store::open(&storage, Duration::from_secs(30))
        .await
        .expect_err("failure before the receipt must not publish the copy");
    assert!(
        interrupted.to_string().contains("copy interrupted"),
        "{interrupted}"
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(capture_count(&source, "agent_session").await, 2);
    source.close().await.unwrap();
    let capture = Database::connect(format!(
        "sqlite://{}?mode=ro",
        storage.join("private/capture.db").display()
    ))
    .await
    .unwrap();
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        0
    );
    assert_eq!(capture_count(&capture, "agent_session").await, 0);
    capture.close().await.unwrap();
    drop(guard);
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("retry after a receipt failure must finish the copy");
    assert_eq!(capture_count(&capture, "agent_session").await, 2);
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        1
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source, "agent_session").await);
    source.close().await.unwrap();
}

#[tokio::test]
async fn capture_ordinary_split_preserves_deleted_bridge_allocation_high_water() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_bridge_allocation(&repository, 100).await;
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    source
        .execute_unprepared(
            "DELETE FROM agent_bridge_event WHERE event_id>80; DELETE FROM agent_bridge_link WHERE link_id>80",
        )
        .await
        .unwrap();
    source.close().await.unwrap();
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("ordinary split must preserve deleted bridge ids");
    assert_eq!(capture_count(&capture, "agent_bridge_event").await, 80);
    assert_eq!(capture_count(&capture, "agent_bridge_link").await, 80);
    assert_eq!(next_bridge_allocation(&capture, "event").await, 101);
    assert_eq!(next_bridge_allocation(&capture, "link").await, 101);
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source, "agent_bridge_event").await);
    assert!(!capture_has_table(&source, "agent_bridge_link").await);
    source.close().await.unwrap();
}

#[tokio::test]
async fn capture_ordinary_split_preserves_empty_bridge_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_bridge_allocation(&repository, 1).await;
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    source
        .execute_unprepared(
            "DELETE FROM agent_bridge_event; DELETE FROM agent_bridge_link; UPDATE sqlite_sequence SET seq=50 WHERE name IN ('agent_bridge_event','agent_bridge_link')",
        )
        .await
        .unwrap();
    source.close().await.unwrap();
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("an empty bridge table must keep its allocation floor");
    assert_eq!(capture_count(&capture, "agent_bridge_event").await, 0);
    assert_eq!(capture_count(&capture, "agent_bridge_link").await, 0);
    assert_eq!(next_bridge_allocation(&capture, "event").await, 51);
    assert_eq!(next_bridge_allocation(&capture, "link").await, 51);
}

#[tokio::test]
async fn capture_ordinary_split_does_not_decrease_destination_bridge_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_bridge_allocation(&repository, 100).await;
    seed_capture_database(
        &storage,
        "DELETE FROM sqlite_sequence WHERE name IN ('agent_bridge_event','agent_bridge_link'); INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',500),('agent_bridge_link',500)",
    )
    .await;
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .expect("a higher capture sequence must be preserved");
    assert_eq!(
        capture_i64(
            &capture,
            "SELECT seq FROM sqlite_sequence WHERE name='agent_bridge_event'",
        )
        .await,
        500
    );
    assert_eq!(
        capture_i64(
            &capture,
            "SELECT seq FROM sqlite_sequence WHERE name='agent_bridge_link'",
        )
        .await,
        500
    );
    assert_eq!(next_bridge_allocation(&capture, "event").await, 501);
    assert_eq!(next_bridge_allocation(&capture, "link").await, 501);
}

#[tokio::test]
async fn capture_ordinary_split_rejects_contradictory_bridge_sequence_before_receipt() {
    async fn rejected(sql: &str, fragment: &str) {
        let dir = tempfile::tempdir().unwrap();
        let storage = capture_repository(dir.path()).await;
        let repository = storage.join("libra.db");
        insert_bridge_allocation(&repository, 10).await;
        let source = db::establish_connection(repository.to_str().unwrap())
            .await
            .unwrap();
        source.execute_unprepared(sql).await.unwrap();
        let before = capture_count(&source, "agent_bridge_event").await;
        let before_seq = capture_i64(
            &source,
            "SELECT seq FROM sqlite_sequence WHERE name='agent_bridge_event'",
        )
        .await;
        source.close().await.unwrap();
        let error = store::open(&storage, Duration::from_secs(30))
            .await
            .expect_err("malformed bridge sequence must fail before the receipt");
        assert!(error.to_string().contains(fragment), "{error}");
        let source = db::establish_connection(repository.to_str().unwrap())
            .await
            .unwrap();
        assert!(capture_has_table(&source, "agent_bridge_event").await);
        assert_eq!(capture_count(&source, "agent_bridge_event").await, before);
        assert_eq!(
            capture_i64(
                &source,
                "SELECT seq FROM sqlite_sequence WHERE name='agent_bridge_event'",
            )
            .await,
            before_seq
        );
        source.close().await.unwrap();
        let capture = Database::connect(format!(
            "sqlite://{}?mode=ro",
            storage.join("private/capture.db").display()
        ))
        .await
        .unwrap();
        assert_eq!(
            capture_count(&capture, "capture_catalog_copy_receipt").await,
            0
        );
        assert_eq!(capture_count(&capture, "agent_bridge_event").await, 0);
        capture.close().await.unwrap();
    }
    rejected(
        "UPDATE sqlite_sequence SET seq=-5 WHERE name='agent_bridge_event'",
        "negative sqlite_sequence",
    )
    .await;
    rejected(
        "UPDATE sqlite_sequence SET seq=4 WHERE name='agent_bridge_event'",
        "contradictory sqlite_sequence",
    )
    .await;
}

async fn reject_ordinary_bridge_sequence(
    source_sql: &str,
    dest_sql: &str,
    fragment: &str,
    dest_events: Option<i64>,
) {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_bridge_allocation(&repository, 10).await;
    if !source_sql.is_empty() {
        let source = db::establish_connection(repository.to_str().unwrap())
            .await
            .unwrap();
        source.execute_unprepared(source_sql).await.unwrap();
        source.close().await.unwrap();
    }
    if !dest_sql.is_empty() {
        seed_capture_database(&storage, dest_sql).await;
    }
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    let before_rows = capture_count(&source, "agent_bridge_event").await;
    let before_typeof = capture_text(
        &source,
        "SELECT typeof(seq) FROM sqlite_sequence WHERE name='agent_bridge_event'",
    )
    .await;
    let before_cast = capture_text(
        &source,
        "SELECT CAST(seq AS TEXT) FROM sqlite_sequence WHERE name='agent_bridge_event'",
    )
    .await;
    source.close().await.unwrap();
    let error = store::open(&storage, Duration::from_secs(30))
        .await
        .expect_err("malformed bridge sequence must fail before the receipt");
    assert!(error.to_string().contains(fragment), "{error}");
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source, "agent_bridge_event").await);
    assert!(capture_has_table(&source, "agent_bridge_link").await);
    assert_eq!(
        capture_count(&source, "agent_bridge_event").await,
        before_rows
    );
    assert_eq!(
        capture_text(
            &source,
            "SELECT typeof(seq) FROM sqlite_sequence WHERE name='agent_bridge_event'",
        )
        .await,
        before_typeof
    );
    assert_eq!(
        capture_text(
            &source,
            "SELECT CAST(seq AS TEXT) FROM sqlite_sequence WHERE name='agent_bridge_event'",
        )
        .await,
        before_cast
    );
    source.close().await.unwrap();
    let capture = Database::connect(format!(
        "sqlite://{}?mode=ro",
        storage.join("private/capture.db").display()
    ))
    .await
    .unwrap();
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        0
    );
    let events = capture_count(&capture, "agent_bridge_event").await;
    assert_eq!(events, dest_events.unwrap_or(0));
    if let Some(expected_events) = dest_events {
        let (typeof_seq, cast_seq) = destination_sequence_expectation(dest_sql);
        assert_eq!(
            capture_text(
                &capture,
                "SELECT typeof(seq) FROM sqlite_sequence WHERE name='agent_bridge_event'",
            )
            .await,
            typeof_seq,
            "destination sequence storage class changed"
        );
        assert_eq!(
            capture_text(
                &capture,
                "SELECT CAST(seq AS TEXT) FROM sqlite_sequence WHERE name='agent_bridge_event'",
            )
            .await,
            cast_seq,
            "destination sequence was normalized before rejection"
        );
        assert_eq!(expected_events, events);
    }
    capture.close().await.unwrap();
}

fn destination_sequence_expectation(dest_sql: &str) -> (&'static str, &'static str) {
    if dest_sql.contains("X'353030'") {
        ("blob", "500")
    } else if dest_sql.contains("seq='500'") {
        ("text", "500")
    } else if dest_sql.contains("seq=-5") {
        ("integer", "-5")
    } else if dest_sql.contains("seq=1") {
        ("integer", "1")
    } else {
        ("integer", "")
    }
}

#[tokio::test]
async fn capture_ordinary_split_rejects_text_bridge_sequence_before_receipt() {
    reject_ordinary_bridge_sequence(
        "UPDATE sqlite_sequence SET seq='500' WHERE name='agent_bridge_event'",
        "",
        "storage class 'text'",
        None,
    )
    .await;
}

#[tokio::test]
async fn capture_ordinary_split_rejects_blob_bridge_sequence_before_receipt() {
    reject_ordinary_bridge_sequence(
        "UPDATE sqlite_sequence SET seq=X'353030' WHERE name='agent_bridge_event'",
        "",
        "storage class 'blob'",
        None,
    )
    .await;
}

#[tokio::test]
async fn capture_ordinary_split_rejects_malformed_destination_bridge_sequence_before_copy() {
    const SESSION: &str = "INSERT INTO agent_bridge_session(bridge_session_id,source,repository_id,session_state,created_at,updated_at) VALUES('b1','deepseek-harness','repo','open',1,1);";
    const EVENT: &str = "INSERT INTO agent_bridge_event(event_id,bridge_session_id,event_seq,event_type,payload_sha256,payload,created_at) VALUES(10,'b1',10,'test','digest','{}',1);";
    reject_ordinary_bridge_sequence(
        "",
        &format!(
            "{SESSION}{EVENT}UPDATE sqlite_sequence SET seq='500' WHERE name='agent_bridge_event'"
        ),
        "storage class 'text'",
        Some(1),
    )
    .await;
    reject_ordinary_bridge_sequence(
        "",
        &format!("{SESSION}{EVENT}UPDATE sqlite_sequence SET seq=X'353030' WHERE name='agent_bridge_event'"),
        "storage class 'blob'",
        Some(1),
    )
    .await;
    reject_ordinary_bridge_sequence(
        "",
        &format!(
            "{SESSION}{EVENT}UPDATE sqlite_sequence SET seq=-5 WHERE name='agent_bridge_event'"
        ),
        "negative destination sqlite_sequence",
        Some(1),
    )
    .await;
    reject_ordinary_bridge_sequence(
        "",
        &format!(
            "{SESSION}{EVENT}UPDATE sqlite_sequence SET seq=1 WHERE name='agent_bridge_event'"
        ),
        "contradictory destination sqlite_sequence",
        Some(1),
    )
    .await;
}

#[tokio::test]
async fn capture_catalog_detach_rejects_missing_zero_sequence_row() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    source
        .execute_unprepared(
            "DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',0)",
        )
        .await
        .unwrap();
    source.close().await.unwrap();
    seed_capture_database(
        &storage,
        "DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_link',0)",
    )
    .await;
    let capture = Database::connect(format!(
        "sqlite://{}?mode=rwc",
        storage.join("private/capture.db").display()
    ))
    .await
    .unwrap();
    let error = libra::internal::ai::capture::detach::detach_copied_catalog(&capture, &repository)
        .await
        .expect_err("a missing capture sequence row is not a stored zero allocation");
    assert!(
        error.to_string().contains("no capture allocation sequence"),
        "{error}"
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source, "agent_bridge_event").await);
    assert_eq!(
        capture_i64(
            &source,
            "SELECT seq FROM sqlite_sequence WHERE name='agent_bridge_event'",
        )
        .await,
        0
    );
    source.close().await.unwrap();
    capture.close().await.unwrap();
}

#[cfg(feature = "test-bridge-hooks")]
#[tokio::test]
async fn capture_ordinary_copy_interrupt_does_not_cross_repositories() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let storage_a = capture_repository(dir_a.path()).await;
    let storage_b = capture_repository(dir_b.path()).await;
    let repo_a = storage_a.join("libra.db");
    let repo_b = storage_b.join("libra.db");
    insert_capture_sessions(&repo_a, 1, "{}").await;
    insert_capture_sessions(&repo_b, 1, "{}").await;
    let _guard = store::arm_copy_interrupt(&repo_a, 3).expect("arm copy interrupt");
    let capture_b = store::open(&storage_b, Duration::from_secs(30))
        .await
        .expect("another repository must not observe this copy interrupt");
    assert_eq!(capture_count(&capture_b, "agent_session").await, 1);
    assert_eq!(
        capture_count(&capture_b, "capture_catalog_copy_receipt").await,
        1
    );
    let source_b = db::establish_connection(repo_b.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source_b, "agent_session").await);
    source_b.close().await.unwrap();
    let interrupted = store::open(&storage_a, Duration::from_secs(30))
        .await
        .expect_err("the armed repository is still interrupted");
    assert!(
        interrupted.to_string().contains("copy interrupted"),
        "{interrupted}"
    );
    let source_a = db::establish_connection(repo_a.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source_a, "agent_session").await);
    source_a.close().await.unwrap();
}

const BRIDGE_SEQUENCE_ROWS: &str = "SELECT typeof(seq), CAST(seq AS TEXT) FROM sqlite_sequence WHERE name='agent_bridge_event' ORDER BY rowid";

async fn reject_duplicate_bridge_sequence(source_sql: &str, dest_sql: &str, dest_events: i64) {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_bridge_allocation(&repository, 10).await;
    if !source_sql.is_empty() {
        let source = db::establish_connection(repository.to_str().unwrap())
            .await
            .unwrap();
        source.execute_unprepared(source_sql).await.unwrap();
        source.close().await.unwrap();
    }
    if !dest_sql.is_empty() {
        seed_capture_database(&storage, dest_sql).await;
    }
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    let before_rows = capture_count(&source, "agent_bridge_event").await;
    let before_seq = capture_pairs(&source, BRIDGE_SEQUENCE_ROWS).await;
    source.close().await.unwrap();
    let capture_path = storage.join("private/capture.db");
    let before_dest = if dest_sql.is_empty() {
        Vec::new()
    } else {
        let capture = Database::connect(format!("sqlite://{}?mode=ro", capture_path.display()))
            .await
            .unwrap();
        let rows = capture_pairs(&capture, BRIDGE_SEQUENCE_ROWS).await;
        capture.close().await.unwrap();
        rows
    };
    let error = store::open(&storage, Duration::from_secs(30))
        .await
        .expect_err("duplicate bridge sequence rows must fail before the receipt");
    assert!(
        error.to_string().contains("duplicate sqlite_sequence"),
        "{error}"
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source, "agent_bridge_event").await);
    assert!(capture_has_table(&source, "agent_bridge_link").await);
    assert_eq!(
        capture_count(&source, "agent_bridge_event").await,
        before_rows
    );
    assert_eq!(
        capture_pairs(&source, BRIDGE_SEQUENCE_ROWS).await,
        before_seq,
        "source sequence rows changed"
    );
    source.close().await.unwrap();
    let capture = Database::connect(format!("sqlite://{}?mode=ro", capture_path.display()))
        .await
        .unwrap();
    assert_eq!(
        capture_count(&capture, "capture_catalog_copy_receipt").await,
        0
    );
    assert_eq!(
        capture_count(&capture, "agent_bridge_event").await,
        dest_events
    );
    if !before_dest.is_empty() {
        assert_eq!(
            capture_pairs(&capture, BRIDGE_SEQUENCE_ROWS).await,
            before_dest,
            "destination sequence rows changed"
        );
    }
    capture.close().await.unwrap();
}

#[tokio::test]
async fn capture_ordinary_split_rejects_duplicate_bridge_sequence_rows() {
    const SESSION: &str = "INSERT INTO agent_bridge_session(bridge_session_id,source,repository_id,session_state,created_at,updated_at) VALUES('b1','deepseek-harness','repo','open',1,1);";
    const EVENT: &str = "INSERT INTO agent_bridge_event(event_id,bridge_session_id,event_seq,event_type,payload_sha256,payload,created_at) VALUES(10,'b1',10,'test','digest','{}',1);";
    reject_duplicate_bridge_sequence(
        "DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',1),('agent_bridge_event','500')",
        "",
        0,
    )
    .await;
    reject_duplicate_bridge_sequence(
        "DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',1),('agent_bridge_event',99)",
        "",
        0,
    )
    .await;
    reject_duplicate_bridge_sequence(
        "",
        &format!("{SESSION}{EVENT}DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',1),('agent_bridge_event','bad')"),
        1,
    )
    .await;
    reject_duplicate_bridge_sequence(
        "",
        &format!("{SESSION}{EVENT}DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',1),('agent_bridge_event',99)"),
        1,
    )
    .await;
}

#[tokio::test]
async fn capture_catalog_detach_rejects_duplicate_sequence_rows() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    source
        .execute_unprepared(
            "DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',4)",
        )
        .await
        .unwrap();
    source.close().await.unwrap();
    seed_capture_database(
        &storage,
        "DELETE FROM sqlite_sequence WHERE name='agent_bridge_event'; INSERT INTO sqlite_sequence(name,seq) VALUES('agent_bridge_event',4),('agent_bridge_event','500')",
    )
    .await;
    let capture_path = storage.join("private/capture.db");
    let capture = Database::connect(format!("sqlite://{}?mode=rwc", capture_path.display()))
        .await
        .unwrap();
    let before_capture = capture_pairs(&capture, BRIDGE_SEQUENCE_ROWS).await;
    assert_eq!(before_capture.len(), 2, "{before_capture:?}");
    let error = libra::internal::ai::capture::detach::detach_copied_catalog(&capture, &repository)
        .await
        .expect_err("duplicate capture sequence rows must refuse detach");
    assert!(
        error.to_string().contains("duplicate sqlite_sequence"),
        "{error}"
    );
    assert_eq!(
        capture_pairs(&capture, BRIDGE_SEQUENCE_ROWS).await,
        before_capture,
        "capture sequence rows changed"
    );
    capture.close().await.unwrap();
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source, "agent_bridge_event").await);
    assert_eq!(
        capture_pairs(&source, BRIDGE_SEQUENCE_ROWS).await,
        vec![("integer".to_string(), "4".to_string())]
    );
    source.close().await.unwrap();
}

#[cfg(feature = "test-bridge-hooks")]
#[tokio::test]
async fn capture_ordinary_copy_interrupt_keeps_concurrent_repository_arms() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let storage_a = capture_repository(dir_a.path()).await;
    let storage_b = capture_repository(dir_b.path()).await;
    let repo_a = storage_a.join("libra.db");
    let repo_b = storage_b.join("libra.db");
    insert_capture_sessions(&repo_a, 1, "{}").await;
    insert_capture_sessions(&repo_b, 1, "{}").await;
    let guard_a = store::arm_copy_interrupt(&repo_a, 3).expect("arm A");
    let guard_b = store::arm_copy_interrupt(&repo_b, 3).expect("arm B");
    let interrupted_a = store::open(&storage_a, Duration::from_secs(30))
        .await
        .expect_err("repository A must interrupt while both guards are armed");
    let interrupted_b = store::open(&storage_b, Duration::from_secs(30))
        .await
        .expect_err("repository B must interrupt while both guards are armed");
    assert!(
        interrupted_a.to_string().contains("copy interrupted"),
        "{interrupted_a}"
    );
    assert!(
        interrupted_b.to_string().contains("copy interrupted"),
        "{interrupted_b}"
    );
    drop(guard_a);
    let still_b = store::open(&storage_b, Duration::from_secs(30))
        .await
        .expect_err("dropping A's guard must leave B armed");
    assert!(
        still_b.to_string().contains("copy interrupted"),
        "{still_b}"
    );
    let capture_a = store::open(&storage_a, Duration::from_secs(30))
        .await
        .expect("repository A must complete after its own guard is dropped");
    assert_eq!(capture_count(&capture_a, "agent_session").await, 1);
    assert_eq!(
        capture_count(&capture_a, "capture_catalog_copy_receipt").await,
        1
    );
    let source_a = db::establish_connection(repo_a.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source_a, "agent_session").await);
    source_a.close().await.unwrap();
    let source_b = db::establish_connection(repo_b.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source_b, "agent_session").await);
    source_b.close().await.unwrap();
    drop(guard_b);
}

#[tokio::test]
async fn capture_db_future_schema_rejects_only_capture_database() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let capture = store::open(&storage, Duration::from_secs(5)).await.unwrap();
    capture
        .execute_raw(Statement::from_sql_and_values(
            capture.get_database_backend(),
            "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, 'future-capture', ?)",
            [2099010101_i64.into(), "2000-01-01T00:00:00Z".into()],
        ))
        .await
        .unwrap();
    capture.close().await.unwrap();
    let refused = store::open(&storage, Duration::from_secs(5))
        .await
        .expect_err("a newer capture schema must be refused");
    let message = refused.to_string();
    assert!(message.contains("capture database"), "{message}");
    assert!(message.contains("newer"), "{message}");
    assert!(!message.contains("repository database schema"), "{message}");
    let repository = db::establish_connection(storage.join("libra.db").to_str().unwrap())
        .await
        .expect("the repository database still opens");
    assert!(capture_schema_max(&repository).await.is_some());
    repository.close().await.unwrap();
}

#[tokio::test]
async fn capture_db_old_reader_schema_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.db");
    let system = dir.path().join("system.db");
    let derived = dir.path().join("derived.db");
    let global_conn =
        db::create_database_for_role(global.to_str().unwrap(), DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    let system_conn =
        db::create_database_for_role(system.to_str().unwrap(), DatabaseRole::SystemConfig)
            .await
            .unwrap();
    let global_before =
        db::schema::current_schema_version_for_role(&global_conn, DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    let system_before =
        db::schema::current_schema_version_for_role(&system_conn, DatabaseRole::SystemConfig)
            .await
            .unwrap();
    global_conn.close().await.unwrap();
    system_conn.close().await.unwrap();
    std::fs::write(&derived, b"derived-unchanged").unwrap();
    let global_bytes = std::fs::read(&global).unwrap();
    let system_bytes = std::fs::read(&system).unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = db::establish_connection(storage.join("libra.db").to_str().unwrap())
        .await
        .unwrap();
    let repository_before = capture_schema_max(&repository).await;
    repository.close().await.unwrap();
    let capture = store::open(&storage, Duration::from_secs(5)).await.unwrap();
    capture.close().await.unwrap();
    let repository = db::establish_connection(storage.join("libra.db").to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(capture_schema_max(&repository).await, repository_before);
    assert!(!capture_has_table(&repository, "agent_session").await);
    assert!(capture_has_table(&repository, "config_kv").await);
    repository.close().await.unwrap();
    let global_conn =
        db::establish_connection_for_role(global.to_str().unwrap(), DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    let system_conn =
        db::establish_connection_for_role(system.to_str().unwrap(), DatabaseRole::SystemConfig)
            .await
            .unwrap();
    assert_eq!(
        db::schema::current_schema_version_for_role(&global_conn, DatabaseRole::GlobalConfig)
            .await
            .unwrap(),
        global_before
    );
    assert_eq!(
        db::schema::current_schema_version_for_role(&system_conn, DatabaseRole::SystemConfig)
            .await
            .unwrap(),
        system_before
    );
    assert_eq!(std::fs::read(&global).unwrap(), global_bytes);
    assert_eq!(std::fs::read(&system).unwrap(), system_bytes);
    assert_eq!(std::fs::read(&derived).unwrap(), b"derived-unchanged");
}

#[tokio::test]
async fn capture_catalog_detach_drops_copied_tables_and_keeps_repository_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.db");
    let system = dir.path().join("system.db");
    let global_conn =
        db::create_database_for_role(global.to_str().unwrap(), DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    let system_conn =
        db::create_database_for_role(system.to_str().unwrap(), DatabaseRole::SystemConfig)
            .await
            .unwrap();
    let global_before =
        db::schema::current_schema_version_for_role(&global_conn, DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    let system_before =
        db::schema::current_schema_version_for_role(&system_conn, DatabaseRole::SystemConfig)
            .await
            .unwrap();
    global_conn.close().await.unwrap();
    system_conn.close().await.unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_capture_sessions(&repository, CAPTURE_COPY_BATCH + 1, "{}").await;
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    source
        .execute_raw(Statement::from_string(
            source.get_database_backend(),
            "CREATE TABLE widgets (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".to_owned(),
        ))
        .await
        .unwrap();
    let schema_before = capture_schema_max(&source).await;
    source.close().await.unwrap();
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        capture_count(&capture, "agent_session").await,
        (CAPTURE_COPY_BATCH + 1) as i64
    );
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(!capture_has_table(&source, "agent_session").await);
    assert!(capture_has_table(&source, "config_kv").await);
    assert!(capture_has_table(&source, "widgets").await);
    assert_eq!(capture_schema_max(&source).await, schema_before);
    source.close().await.unwrap();
    store::open(&storage, Duration::from_secs(30))
        .await
        .expect("detach is successful when the capture tables are already gone");
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    assert!(capture_has_table(&source, "widgets").await);
    assert!(capture_has_table(&source, "config_kv").await);
    assert!(!capture_has_table(&source, "agent_checkpoint").await);
    assert_eq!(capture_schema_max(&source).await, schema_before);
    source.close().await.unwrap();
    let global_conn =
        db::establish_connection_for_role(global.to_str().unwrap(), DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    let system_conn =
        db::establish_connection_for_role(system.to_str().unwrap(), DatabaseRole::SystemConfig)
            .await
            .unwrap();
    assert_eq!(
        db::schema::current_schema_version_for_role(&global_conn, DatabaseRole::GlobalConfig)
            .await
            .unwrap(),
        global_before
    );
    assert_eq!(
        db::schema::current_schema_version_for_role(&system_conn, DatabaseRole::SystemConfig)
            .await
            .unwrap(),
        system_before
    );
}

#[tokio::test]
async fn capture_catalog_detach_missing_key_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let storage = capture_repository(dir.path()).await;
    let repository = storage.join("libra.db");
    insert_capture_sessions(&repository, 1, "{}").await;
    let capture = store::open(&storage, Duration::from_secs(30))
        .await
        .unwrap();
    let source = db::establish_connection(repository.to_str().unwrap())
        .await
        .unwrap();
    let table_sql: String = capture
        .query_one_raw(Statement::from_string(
            capture.get_database_backend(),
            "SELECT sql FROM sqlite_master WHERE name = 'agent_session'".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    source.execute_unprepared(&table_sql).await.unwrap();
    source
        .execute_raw(Statement::from_string(
            source.get_database_backend(),
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, started_at, last_event_at
             ) VALUES ('session-extra', 'claude_code', 'provider-extra', 'active', '/work', '{}', 1, 1)"
                .to_owned(),
        ))
        .await
        .unwrap();
    let error = libra::internal::ai::capture::detach::detach_copied_catalog(&capture, &repository)
        .await
        .expect_err("a key that did not copy must refuse the drop");
    let message = error.to_string();
    assert!(message.contains("missing"), "{message}");
    assert!(!message.contains("session-extra"), "{message}");
    assert!(capture_has_table(&source, "agent_session").await);
    assert!(capture_has_table(&source, "config_kv").await);
    assert_eq!(
        capture_count(&source, "agent_session").await,
        1,
        "the repository row stays when detach refuses"
    );
}

#[tokio::test]
async fn capture_db_status_does_not_open_capture_database() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let bin = env!("CARGO_BIN_EXE_libra");
    let mut init = Command::new(bin);
    init.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env("LIBRA_TEST", "1")
        .current_dir(&repo)
        .arg("init");
    let init = init.output().unwrap();
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let mut status = Command::new(bin);
    status
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env("LIBRA_TEST", "1")
        .current_dir(&repo)
        .arg("status");
    let status = status.output().unwrap();
    assert!(
        status.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        !repo
            .join(".libra")
            .join("private")
            .join("capture.db")
            .exists()
    );
}

// PM-01: the symbolic_ref table and its four exclusivity triggers.

async fn sqlite_snapshot(conn: &DatabaseConnection) -> Vec<String> {
    let objects = conn
        .query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT type, name, sql FROM sqlite_master ORDER BY type, name".to_string(),
        ))
        .await
        .expect("read sqlite_master");
    let versions = conn
        .query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT version, name FROM schema_versions ORDER BY version".to_string(),
        ))
        .await
        .expect("read schema_versions");
    let mut snapshot: Vec<String> = objects
        .into_iter()
        .map(|row| {
            format!(
                "{}|{}|{}",
                row.try_get::<String>("", "type").unwrap_or_default(),
                row.try_get::<String>("", "name").unwrap_or_default(),
                row.try_get::<Option<String>>("", "sql")
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            )
        })
        .collect();
    snapshot.extend(versions.into_iter().map(|row| {
        format!(
            "version|{}|{}",
            row.try_get::<i64>("", "version").unwrap_or_default(),
            row.try_get::<String>("", "name").unwrap_or_default()
        )
    }));
    snapshot
}

async fn config_db_snapshot(fixture: &ConfigDbFixture) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for path in [fixture.global_db(), fixture.system_db()] {
        let bytes = std::fs::read(path).unwrap_or_default();
        files.push((path.display().to_string(), bytes));
    }
    files
}

#[tokio::test]
#[serial(env)]
async fn symbolic_ref_migration_upgrade_contract() {
    let fixture = ConfigDbFixture::new().expect("create config DB fixture");
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026103101)
        .await
        .expect("initialize the prior repository schema");

    // Seed representative rows so AC1 can prove the migration leaves them alone.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, `commit`, remote) VALUES ('main', 'Branch', 'deadbeef', NULL); \
         INSERT INTO reference (name, kind, `commit`, remote) VALUES ('v1', 'Tag', 'deadbeef', NULL);",
    )
    .await
    .expect("seed reference rows");
    let before = reference_rows(&conn).await;

    // Open both configuration roles first so the fixture wiring is already
    // materialized when the "before" snapshot is taken.
    for role in [DatabaseRole::GlobalConfig, DatabaseRole::SystemConfig] {
        let path = match role {
            DatabaseRole::GlobalConfig => fixture.global_db(),
            _ => fixture.system_db(),
        };
        if !path.exists() {
            std::fs::File::create(path).expect("materialize config db file");
        }
        let guard = db::establish_connection_for_role(path.to_str().unwrap(), role)
            .await
            .expect("open config db");
        guard.close().await.expect("close config db");
    }
    let config_before = config_db_snapshot(&fixture).await;

    assert_eq!(
        runner.run_pending_up_to(&conn, 2026111702).await.unwrap(),
        [2026111702]
    );
    // AC1: every pre-existing reference row is byte-identical.
    assert_eq!(reference_rows(&conn).await, before, "AC1 reference rows");
    // AC7: reopening both configuration databases leaves them byte-identical.
    for role in [DatabaseRole::GlobalConfig, DatabaseRole::SystemConfig] {
        let path = match role {
            DatabaseRole::GlobalConfig => fixture.global_db(),
            _ => fixture.system_db(),
        };
        let guard = db::establish_connection_for_role(path.to_str().unwrap(), role)
            .await
            .expect("reopen config db");
        guard.close().await.expect("close config db");
    }
    assert_eq!(
        config_db_snapshot(&fixture).await,
        config_before,
        "AC7 config isolation"
    );
    conn.close().await.expect("close repo db");

    // AC8: a pre-existing view named `symbolic_ref` makes the migration fail
    // atomically — no receipt, no table, no triggers.
    let (_dir2, url2, _path2) = fresh_db_url();
    let conn = connect(&url2).await;
    let runner = all_builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026103101)
        .await
        .expect("initialize the prior repository schema");
    conn.execute_unprepared("CREATE VIEW symbolic_ref AS SELECT 1 AS name")
        .await
        .expect("seed conflicting view");
    let snapshot_before = sqlite_snapshot(&conn).await;
    let error = runner
        .run_pending_up_to(&conn, 2026111702)
        .await
        .expect_err("the conflicting view must fail the migration");
    assert!(!error.to_string().is_empty(), "AC8 error detail");
    assert_eq!(
        sqlite_snapshot(&conn).await,
        snapshot_before,
        "AC8 atomic failure"
    );
}

async fn reference_rows(conn: &DatabaseConnection) -> Vec<String> {
    conn.query_all_raw(Statement::from_string(
        sea_orm::DatabaseBackend::Sqlite,
        "SELECT id, name, kind, \"commit\", remote FROM reference ORDER BY id".to_string(),
    ))
    .await
    .expect("read reference rows")
    .into_iter()
    .map(|row| {
        format!(
            "{}|{:?}|{:?}|{:?}|{:?}",
            row.try_get::<i64>("", "id").unwrap_or_default(),
            row.try_get::<Option<String>>("", "name").ok().flatten(),
            row.try_get::<Option<String>>("", "kind").ok().flatten(),
            row.try_get::<Option<String>>("", "commit").ok().flatten(),
            row.try_get::<Option<String>>("", "remote").ok().flatten()
        )
    })
    .collect()
}

#[tokio::test]
async fn symbolic_ref_triggers_enforce_exclusivity() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().expect("builtin runner");
    runner
        .run_pending_up_to(&conn, 2026111702)
        .await
        .expect("initialize the current repository schema");

    let is_trigger_error = |error: &sea_orm::DbErr| {
        error
            .to_string()
            .contains("symbolic ref conflicts with an existing local branch row")
            || error
                .to_string()
                .contains("local branch row conflicts with an existing symbolic ref")
    };

    // AC3: an entity branch cannot be inserted under an existing symbolic row.
    conn.execute_unprepared(
        "INSERT INTO symbolic_ref (name, target) VALUES ('refs/heads/a', 'refs/heads/main')",
    )
    .await
    .expect("seed symbolic ref");
    let error = conn
        .execute_unprepared("INSERT INTO reference (name, kind, `commit`, remote) VALUES ('a', 'Branch', 'deadbeef', NULL)")
        .await
        .expect_err("AC3 entity insert must fail");
    assert!(is_trigger_error(&error), "AC3 error: {error}");

    // AC2: promoting a tag onto a symbolic name via a kind-only UPDATE fails.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, `commit`, remote) VALUES ('a', 'Tag', 'deadbeef', NULL)",
    )
    .await
    .expect("seed tag row");
    let error = conn
        .execute_unprepared("UPDATE reference SET kind = 'Branch' WHERE kind = 'Tag'")
        .await
        .expect_err("AC2 kind-only update must fail");
    assert!(is_trigger_error(&error), "AC2 error: {error}");

    // AC4: a name-only UPDATE onto a symbolic name fails.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, `commit`, remote) VALUES ('b', 'Branch', 'deadbeef', NULL)",
    )
    .await
    .expect("seed branch b");
    let error = conn
        .execute_unprepared("UPDATE reference SET name = 'a' WHERE name = 'b'")
        .await
        .expect_err("AC4 rename must fail");
    assert!(is_trigger_error(&error), "AC4 error: {error}");

    // AC5: a symbolic row cannot be inserted for an existing entity branch.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, `commit`, remote) VALUES ('main', 'Branch', 'deadbeef', NULL)",
    )
    .await
    .expect("seed branch main");
    let error = conn
        .execute_unprepared(
            "INSERT INTO symbolic_ref (name, target) VALUES ('refs/heads/main', 'refs/heads/main')",
        )
        .await
        .expect_err("AC5 symbolic insert must fail");
    assert!(is_trigger_error(&error), "AC5 error: {error}");

    // AC6: renaming a symbolic row onto an entity branch fails.
    conn.execute_unprepared(
        "INSERT INTO symbolic_ref (name, target) VALUES ('refs/heads/c', 'refs/heads/main')",
    )
    .await
    .expect("seed symbolic c");
    let error = conn
        .execute_unprepared(
            "UPDATE symbolic_ref SET name = 'refs/heads/main' WHERE name = 'refs/heads/c'",
        )
        .await
        .expect_err("AC6 rename must fail");
    assert!(is_trigger_error(&error), "AC6 error: {error}");
}

// ---------------------------------------------------------------------------
// Issue #556 SY-01: Repository-only `symbolic_reference` table, scoped unique
// index, role isolation, fresh/upgrade convergence, idempotency, guarded down,
// and fault-injection rollback.
// ---------------------------------------------------------------------------

const SY01_VERSION: i64 = 2026120101;
const PRE_SY01_VERSION: i64 = 2026111702;

async fn sy01_table_columns(conn: &DatabaseConnection) -> Vec<(String, String, i64)> {
    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "PRAGMA table_info('symbolic_reference')",
        ))
        .await
        .expect("pragma table_info");
    rows.into_iter()
        .map(|row| {
            let name: String = row.try_get("", "name").expect("col name");
            let col_type: String = row.try_get("", "type").expect("col type");
            let notnull: i64 = row.try_get("", "notnull").expect("col notnull");
            (name, col_type, notnull)
        })
        .collect()
}

async fn sy01_index_sql(conn: &DatabaseConnection, index_name: &str) -> Option<String> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?",
            [index_name.into()],
        ))
        .await
        .expect("query sqlite_master index");
    row.and_then(|r| r.try_get_by_index::<Option<String>>(0).ok().flatten())
}

#[tokio::test]
async fn sy01_schema_and_unique_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repo.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .expect("create repository db");

    assert!(table_exists(&conn, "symbolic_reference").await);
    let cols = sy01_table_columns(&conn).await;
    assert_eq!(
        cols,
        vec![
            ("id".to_string(), "INTEGER".to_string(), 0),
            ("name".to_string(), "TEXT".to_string(), 1),
            ("target".to_string(), "TEXT".to_string(), 1),
            ("worktree_id".to_string(), "TEXT".to_string(), 0),
        ]
    );

    let idx_sql = sy01_index_sql(&conn, "idx_symbolic_reference_name_scope")
        .await
        .expect("unique index must exist");
    assert!(
        idx_sql.contains("UNIQUE") && idx_sql.contains("COALESCE"),
        "unexpected index SQL: {idx_sql}"
    );

    // Shared scope (`worktree_id IS NULL`) rejects duplicate `name`.
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/dangling-symref', 'nowhere', NULL)",
    )
    .await
    .expect("insert shared symref");
    let dup_shared = conn
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/dangling-symref', 'refs/heads/main', NULL)",
        )
        .await;
    assert!(
        dup_shared.is_err(),
        "duplicate shared (NULL worktree_id) name must violate unique index"
    );

    // Empty-string worktree_id collides with NULL via COALESCE(worktree_id, '').
    let dup_empty_wt = conn
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/dangling-symref', 'nowhere', '')",
        )
        .await;
    assert!(
        dup_empty_wt.is_err(),
        "empty-string worktree_id must collide with NULL scope"
    );

    // Distinct worktree scopes can hold the same root symref name independently.
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('DANGLING_HEAD', 'refs/heads/missing', 'wt-a')",
    )
    .await
    .expect("insert wt-a DANGLING_HEAD");
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('DANGLING_HEAD', 'refs/heads/other', 'wt-b')",
    )
    .await
    .expect("insert wt-b DANGLING_HEAD");
    let dup_wt = conn
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('DANGLING_HEAD', 'refs/heads/dup', 'wt-a')",
        )
        .await;
    assert!(
        dup_wt.is_err(),
        "duplicate name in same worktree_id must violate unique index"
    );

    // An old runner capped at PRE_SY01_VERSION observes a future schema version.
    let mut old_runner = MigrationRunner::new();
    old_runner
        .extend(
            builtin_migrations()
                .into_iter()
                .filter(|m| m.version <= PRE_SY01_VERSION),
        )
        .unwrap();
    let current = old_runner.current_version_readonly(&conn).await.unwrap();
    assert!(
        current >= Some(SY01_VERSION),
        "expected current version >= {SY01_VERSION}, got {current:?}"
    );
    assert_eq!(old_runner.max_registered_version(), Some(PRE_SY01_VERSION));
    assert!(current > old_runner.max_registered_version());
}

#[tokio::test]
async fn sy01_repository_role_is_isolated() {
    // Only Repository registers SY01_VERSION.
    assert!(
        db::schema::migrations_for_role(DatabaseRole::Repository)
            .iter()
            .any(|m| m.version == SY01_VERSION && m.name == "symbolic_reference")
    );
    for role in [
        DatabaseRole::GlobalConfig,
        DatabaseRole::SystemConfig,
        DatabaseRole::Derived,
    ] {
        assert!(
            db::schema::migrations_for_role(role)
                .iter()
                .all(|m| m.version != SY01_VERSION),
            "role {role:?} must not register SY-01 migration"
        );
    }

    // GlobalConfig and SystemConfig keep configuration ledger & config_kv unchanged.
    for role in [DatabaseRole::GlobalConfig, DatabaseRole::SystemConfig] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.db");
        let conn = db::create_database_for_role(path.to_str().unwrap(), role)
            .await
            .expect("create config db");
        conn.execute_unprepared("INSERT INTO config_kv (key, value) VALUES ('user.name', 'Alice')")
            .await
            .expect("seed config_kv row");
        assert!(!table_exists(&conn, "symbolic_reference").await);
        assert!(!table_exists(&conn, "schema_versions").await);
        let applied = db::schema::upgrade_connection_for_role(&conn, role)
            .await
            .expect("re-upgrade config role");
        assert!(applied.applied_versions.is_empty());
        assert!(!table_exists(&conn, "symbolic_reference").await);
        let value: String = conn
            .query_one_raw(Statement::from_string(
                conn.get_database_backend(),
                "SELECT value FROM config_kv WHERE key = 'user.name'",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(value, "Alice");
    }

    // Derived database refuses migrations and remains byte-identical.
    let dir = tempfile::tempdir().unwrap();
    let derived_path = dir.path().join("derived.db");
    std::fs::write(&derived_path, b"derived-sentinel-bytes").unwrap();
    let before = std::fs::read(&derived_path).unwrap();
    let derived_conn = Database::connect("sqlite::memory:").await.unwrap();
    assert!(
        db::schema::upgrade_connection_for_role(&derived_conn, DatabaseRole::Derived)
            .await
            .is_err(),
        "Derived role must refuse migration execution"
    );
    assert_eq!(
        std::fs::read(&derived_path).unwrap(),
        before,
        "Derived file bytes must remain untouched"
    );
}

#[tokio::test]
async fn sy01_fresh_and_upgrade_converge() {
    // 1. Fresh repository via create_database_for_role.
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh_path = fresh_dir.path().join("fresh.db");
    let fresh_conn =
        db::create_database_for_role(fresh_path.to_str().unwrap(), DatabaseRole::Repository)
            .await
            .expect("fresh repository db");

    // 2. Upgraded repository: bootstrap + run up to PRE_SY01_VERSION, then upgrade to tip.
    let (_up_dir, up_url, _up_path) = fresh_db_url();
    let up_conn = connect(&up_url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&up_conn, PRE_SY01_VERSION)
        .await
        .expect("migrate up to pre-SY-01");
    assert!(
        !table_exists(&up_conn, "symbolic_reference").await,
        "pre-SY-01 DB must not have symbolic_reference yet"
    );
    let newly_applied = runner
        .run_pending(&up_conn)
        .await
        .expect("upgrade pre-SY-01 to tip");
    assert!(
        newly_applied.contains(&SY01_VERSION),
        "upgrade must apply SY-01 ({SY01_VERSION}), applied: {newly_applied:?}"
    );

    // Both converge to identical table columns, index SQL, and receipt version.
    assert_eq!(
        sy01_table_columns(&fresh_conn).await,
        sy01_table_columns(&up_conn).await
    );
    assert_eq!(
        sy01_index_sql(&fresh_conn, "idx_symbolic_reference_name_scope").await,
        sy01_index_sql(&up_conn, "idx_symbolic_reference_name_scope").await
    );
    assert_eq!(
        runner.current_version(&fresh_conn).await.unwrap(),
        runner.current_version(&up_conn).await.unwrap()
    );
    assert!(runner.current_version(&fresh_conn).await.unwrap() >= Some(SY01_VERSION));
}

#[tokio::test]
async fn sy01_up_is_idempotent() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_SY01_VERSION)
        .await
        .unwrap();
    assert_eq!(
        runner.run_pending_up_to(&conn, SY01_VERSION).await.unwrap(),
        vec![SY01_VERSION]
    );

    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/topic', 'refs/heads/main', NULL)",
    )
    .await
    .expect("seed symref row");

    let cols_before = sy01_table_columns(&conn).await;
    let idx_before = sy01_index_sql(&conn, "idx_symbolic_reference_name_scope").await;

    // Second run_pending_up_to(SY01_VERSION) is a complete no-op.
    assert!(
        runner
            .run_pending_up_to(&conn, SY01_VERSION)
            .await
            .unwrap()
            .is_empty()
    );
    // Re-executing the raw forward SQL directly is also idempotent (IF NOT EXISTS).
    let sy01_sql = builtin_migrations()
        .into_iter()
        .find(|m| m.version == SY01_VERSION)
        .expect("SY-01 migration")
        .up;
    conn.execute_unprepared(sy01_sql)
        .await
        .expect("re-running forward SQL must be idempotent");

    assert_eq!(sy01_table_columns(&conn).await, cols_before);
    assert_eq!(
        sy01_index_sql(&conn, "idx_symbolic_reference_name_scope").await,
        idx_before
    );
    let count: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM symbolic_reference WHERE name = 'refs/heads/topic' AND target = 'refs/heads/main'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(count, 1, "existing row must survive idempotent re-run");
}

#[tokio::test]
async fn sy01_down_empty_and_nonempty_guard() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY01_VERSION).await.unwrap();
    assert!(table_exists(&conn, "symbolic_reference").await);

    // 1. Empty table `down` cleanly drops table, index, and receipt.
    let rolled = runner
        .rollback_to(&conn, PRE_SY01_VERSION)
        .await
        .expect("empty symbolic_reference rollback must succeed");
    assert_eq!(rolled, vec![SY01_VERSION]);
    assert!(!table_exists(&conn, "symbolic_reference").await);
    assert!(
        sy01_index_sql(&conn, "idx_symbolic_reference_name_scope")
            .await
            .is_none()
    );
    assert!(!table_exists(&conn, "_symbolic_reference_down_guard").await);
    assert_eq!(
        runner.current_version(&conn).await.unwrap(),
        Some(PRE_SY01_VERSION)
    );

    // 2. Re-apply `up`, insert a user row, and prove `down` fails closed preserving row & receipt.
    assert_eq!(
        runner.run_pending_up_to(&conn, SY01_VERSION).await.unwrap(),
        vec![SY01_VERSION]
    );
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/keep-me', 'nowhere', NULL)",
    )
    .await
    .expect("seed user symref row");

    let err = runner
        .rollback_to(&conn, PRE_SY01_VERSION)
        .await
        .expect_err("non-empty symbolic_reference rollback must fail closed");
    assert!(
        err.to_string().contains("non-empty rows exist"),
        "expected guarded down message, got: {err}"
    );
    assert!(table_exists(&conn, "symbolic_reference").await);
    assert!(!table_exists(&conn, "_symbolic_reference_down_guard").await);
    assert_eq!(
        runner.current_version(&conn).await.unwrap(),
        Some(SY01_VERSION),
        "receipt must remain at SY-01 after refused rollback"
    );
    let target: String = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT target FROM symbolic_reference WHERE name = 'refs/heads/keep-me'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(target, "nowhere", "user row must be preserved intact");
}

#[tokio::test]
async fn sy01_fault_injection_rolls_back() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_SY01_VERSION)
        .await
        .unwrap();

    // Inject a schema collision: a pre-existing VIEW named `symbolic_reference`
    // causes CREATE UNIQUE INDEX ON `symbolic_reference` to fail inside the
    // migration transaction.
    conn.execute_unprepared("CREATE VIEW symbolic_reference AS SELECT 1 AS id, 'x' AS name, 'y' AS target, NULL AS worktree_id")
        .await
        .expect("inject colliding view");

    let err = runner
        .run_pending_up_to(&conn, SY01_VERSION)
        .await
        .expect_err("colliding view must cause SY-01 migration failure");
    assert!(
        matches!(err, MigrationError::Database(_))
            || err.to_string().contains("symbolic_reference"),
        "unexpected migration error variant: {err:?}"
    );

    // Transaction rolled back cleanly: no SY-01 receipt, no partial index, version stays PRE_SY01_VERSION.
    assert_eq!(
        runner.current_version(&conn).await.unwrap(),
        Some(PRE_SY01_VERSION)
    );
    assert!(
        sy01_index_sql(&conn, "idx_symbolic_reference_name_scope")
            .await
            .is_none()
    );
    let receipt_count: i64 = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM schema_versions WHERE version = ?",
            [SY01_VERSION.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(receipt_count, 0, "failed migration must not leave receipt");

    // Removing the fault allows subsequent upgrade to succeed cleanly.
    conn.execute_unprepared("DROP VIEW symbolic_reference")
        .await
        .unwrap();
    assert_eq!(
        runner.run_pending_up_to(&conn, SY01_VERSION).await.unwrap(),
        vec![SY01_VERSION]
    );
    assert!(table_exists(&conn, "symbolic_reference").await);
    assert!(
        sy01_index_sql(&conn, "idx_symbolic_reference_name_scope")
            .await
            .is_some()
    );
}

// =========================================================================
// Issue #1048 (I1048-05): Repository-only forward-only `namespace_reference`
// migration (2026120102, monotonically after SY-01 2026120101)
// =========================================================================

const I1048_NS_VERSION: i64 = 2026120102;
const PRE_I1048_NS_VERSION: i64 = 2026120101;
static I1048_FAIL_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn i1048_snapshot_dir(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    fn walk(base: &Path, cur: &Path, out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(cur).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).expect("symlink_metadata");
            let rel = path.strip_prefix(base).expect("strip_prefix").to_path_buf();
            if meta.is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(rel, std::fs::read(&path).expect("read bytes"));
            }
        }
    }
    walk(dir, dir, &mut out);
    out
}

fn i1048_run_libra(binary: &Path, cwd: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(binary)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env("LIBRA_STORAGE_BACKEND", "sqlite")
        .env("LIBRA_TEST", "1")
        .output()
        .expect("spawn libra")
}

#[tokio::test]
async fn namespace_reference_repository_allowlist() {
    let repo_migrations = db::schema::migrations_for_role(DatabaseRole::Repository);
    let entry = repo_migrations
        .iter()
        .find(|m| m.version == I1048_NS_VERSION && m.name == "namespace_reference")
        .expect("Repository allowlist must include 2026120102_namespace_reference");
    assert!(
        entry.down.is_none(),
        "I1048-05 namespace_reference migration must be forward-only"
    );
}

#[tokio::test]
async fn namespace_reference_failed_up_leaves_no_table() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_I1048_NS_VERSION)
        .await
        .unwrap();

    let err = {
        let _lock = I1048_FAIL_ENV_LOCK.lock().await;
        let _g1 = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _g2 = ScopedEnvVar::set(
            "LIBRA_TEST_MIGRATION_FAIL_AFTER",
            I1048_NS_VERSION.to_string(),
        );
        runner
            .run_pending(&conn)
            .await
            .expect_err("injected failure after up must abort transaction")
    };
    assert!(
        err.to_string().contains("LIBRA_TEST_MIGRATION_FAIL_AFTER"),
        "expected injected failure message, got: {err}"
    );
    assert!(
        !table_exists(&conn, "namespace_reference").await,
        "rolled-back migration must leave no namespace_reference table"
    );
}

#[tokio::test]
async fn namespace_reference_failed_up_leaves_no_ledger_row() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_I1048_NS_VERSION)
        .await
        .unwrap();

    let err = {
        let _lock = I1048_FAIL_ENV_LOCK.lock().await;
        let _g1 = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _g2 = ScopedEnvVar::set(
            "LIBRA_TEST_MIGRATION_FAIL_AFTER",
            I1048_NS_VERSION.to_string(),
        );
        runner
            .run_pending(&conn)
            .await
            .expect_err("injected failure after up must abort transaction")
    };
    assert!(
        err.to_string().contains("LIBRA_TEST_MIGRATION_FAIL_AFTER"),
        "expected injected failure message, got: {err}"
    );
    let count: i64 = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM schema_versions WHERE version = ?",
            [I1048_NS_VERSION.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(
        count, 0,
        "rolled-back migration must leave no 2026120102 row in schema_versions"
    );
}

#[tokio::test]
async fn namespace_reference_global_receipt_unchanged() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let global_db = home.join("global.db");
    let global_conn =
        db::create_database_for_role(global_db.to_str().unwrap(), DatabaseRole::GlobalConfig)
            .await
            .expect("create isolated global config db");
    let before =
        db::schema::current_schema_version_for_role(&global_conn, DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    global_conn.close().await.unwrap();

    let init = i1048_run_libra(
        Path::new(env!("CARGO_BIN_EXE_libra")),
        &repo,
        &home,
        &["init", "--vault", "false"],
    );
    assert!(
        init.status.success(),
        "libra init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let global_conn =
        db::establish_connection_for_role(global_db.to_str().unwrap(), DatabaseRole::GlobalConfig)
            .await
            .expect("reopen isolated global config db");
    let after =
        db::schema::current_schema_version_for_role(&global_conn, DatabaseRole::GlobalConfig)
            .await
            .unwrap();
    assert_eq!(
        after, before,
        "GlobalConfig receipt must be unchanged by Repository migration"
    );
    assert!(!table_exists(&global_conn, "namespace_reference").await);
    global_conn.close().await.unwrap();
}

#[tokio::test]
async fn namespace_reference_system_receipt_unchanged() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let system_db = home.join("system.db");
    let system_conn =
        db::create_database_for_role(system_db.to_str().unwrap(), DatabaseRole::SystemConfig)
            .await
            .expect("create isolated system config db");
    let before =
        db::schema::current_schema_version_for_role(&system_conn, DatabaseRole::SystemConfig)
            .await
            .unwrap();
    system_conn.close().await.unwrap();

    let init = i1048_run_libra(
        Path::new(env!("CARGO_BIN_EXE_libra")),
        &repo,
        &home,
        &["init", "--vault", "false"],
    );
    assert!(
        init.status.success(),
        "libra init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let system_conn =
        db::establish_connection_for_role(system_db.to_str().unwrap(), DatabaseRole::SystemConfig)
            .await
            .expect("reopen isolated system config db");
    let after =
        db::schema::current_schema_version_for_role(&system_conn, DatabaseRole::SystemConfig)
            .await
            .unwrap();
    assert_eq!(
        after, before,
        "SystemConfig receipt must be unchanged by Repository migration"
    );
    assert!(!table_exists(&system_conn, "namespace_reference").await);
    system_conn.close().await.unwrap();
}

#[tokio::test]
async fn namespace_reference_repository_ledger_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repository.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .expect("create repository db");
    assert!(table_exists(&conn, "namespace_reference").await);
    let recorded: Option<String> = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT name FROM schema_versions WHERE version = ?",
            [I1048_NS_VERSION.into()],
        ))
        .await
        .unwrap()
        .map(|row| row.try_get_by_index(0).unwrap());
    assert_eq!(
        recorded.as_deref(),
        Some("namespace_reference"),
        "Repository schema_versions ledger must record 2026120102 namespace_reference"
    );
    conn.close().await.unwrap();
}

#[tokio::test]
async fn namespace_reference_global_ledger_excludes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("global.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::GlobalConfig)
        .await
        .expect("create global config db");
    assert!(
        !table_exists(&conn, "schema_versions").await,
        "GlobalConfig must not contain Repository schema_versions table"
    );
    assert!(!table_exists(&conn, "namespace_reference").await);
    let config_count: i64 = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM configuration_schema_versions WHERE version = ?",
            [I1048_NS_VERSION.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(
        config_count, 0,
        "GlobalConfig configuration_schema_versions ledger must exclude 2026120102"
    );
    conn.close().await.unwrap();
}

#[tokio::test]
async fn namespace_reference_old_binary_refuses() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let current = Path::new(env!("CARGO_BIN_EXE_libra"));
    let init = i1048_run_libra(current, &repo, &home, &["init", "--vault", "false"]);
    assert!(
        init.status.success(),
        "current binary init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let libra_dir = repo.join(".libra");
    let db_path = libra_dir.join("libra.db");
    assert!(db_path.exists(), "expected repository sqlite db");

    // Verify pre-I1048-05 schema preflight rejects 2026120102 with zero writes.
    let before_bytes = i1048_snapshot_dir(&libra_dir);
    let url = format!("sqlite://{}", db_path.display());
    let conn = Database::connect(&url).await.expect("connect repo db");
    let mut pre_i1048_runner = MigrationRunner::new();
    pre_i1048_runner
        .extend(
            builtin_migrations()
                .into_iter()
                .filter(|m| m.version <= PRE_I1048_NS_VERSION),
        )
        .unwrap();
    let current_ver = pre_i1048_runner
        .current_version_readonly(&conn)
        .await
        .unwrap();
    let old_max = pre_i1048_runner.max_registered_version();
    assert!(
        current_ver >= Some(I1048_NS_VERSION),
        "expected repository version >= {I1048_NS_VERSION}, got {current_ver:?}"
    );
    assert_eq!(old_max, Some(PRE_I1048_NS_VERSION));
    assert!(
        current_ver > old_max,
        "migrated repository version {current_ver:?} must exceed pre-I1048-05 max {old_max:?}"
    );
    conn.close().await.unwrap();
    assert_eq!(
        i1048_snapshot_dir(&libra_dir),
        before_bytes,
        "readonly preflight check must not modify .libra bytes"
    );

    // If an older installed/pinned Libra binary is present (via
    // `LIBRA_TEST_OLD_BINARY` or system `libra` in PATH), verify the real old
    // binary also refuses the repository before any write. A system `libra`
    // may be the same or a newer build that already knows the migration, so
    // only an explicitly pinned binary is required to refuse; the PATH
    // fallback is best-effort and skips when it succeeds.
    let explicit_old_bin = std::env::var_os("LIBRA_TEST_OLD_BINARY").map(PathBuf::from);
    let old_bin = explicit_old_bin.clone().or_else(|| {
        Command::new("which")
            .arg("libra")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
    });
    if let Some(old_bin) = old_bin
        && old_bin.is_file()
        && std::fs::canonicalize(&old_bin).ok() != std::fs::canonicalize(current).ok()
    {
        for args in [
            &["status"][..],
            &["config", "set", "--local", "test.i1048", "must-not-write"][..],
        ] {
            let rejected = i1048_run_libra(&old_bin, &repo, &home, args);
            if rejected.status.success() {
                if explicit_old_bin.is_some() {
                    panic!(
                        "old binary {} unexpectedly succeeded on {args:?}",
                        old_bin.display()
                    );
                }
                break;
            }
            let stderr = String::from_utf8_lossy(&rejected.stderr);
            assert!(
                stderr.contains("newer") || stderr.contains("LBR-REPO-002"),
                "expected future-schema refusal from old binary on {args:?}, got:\n{stderr}"
            );
            assert_eq!(
                i1048_snapshot_dir(&libra_dir),
                before_bytes,
                "old binary must not modify .libra bytes on {args:?}"
            );
        }
    }
}

// =========================================================================
// Issue #1048 (I1048-15): Config DB allowlist exclusions & SystemConfig ledger
// =========================================================================

#[tokio::test]
async fn namespace_reference_global_allowlist_excludes() {
    let global_migrations = db::schema::migrations_for_role(DatabaseRole::GlobalConfig);
    assert!(
        !global_migrations
            .iter()
            .any(|m| m.version == I1048_NS_VERSION || m.name == "namespace_reference"),
        "GlobalConfig migration allowlist must exclude {I1048_NS_VERSION}_namespace_reference"
    );
}

#[tokio::test]
async fn namespace_reference_system_allowlist_excludes() {
    let system_migrations = db::schema::migrations_for_role(DatabaseRole::SystemConfig);
    assert!(
        !system_migrations
            .iter()
            .any(|m| m.version == I1048_NS_VERSION || m.name == "namespace_reference"),
        "SystemConfig migration allowlist must exclude {I1048_NS_VERSION}_namespace_reference"
    );
}

#[tokio::test]
async fn namespace_reference_system_ledger_excludes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&home).expect("create isolated home");
    std::fs::create_dir_all(&repo).expect("create isolated repo");

    let system_db_path = home.join("system.db");
    let conn = db::create_database_for_role(
        system_db_path.to_str().expect("utf8 path"),
        DatabaseRole::SystemConfig,
    )
    .await
    .expect("create isolated system config db");
    conn.close().await.expect("close initial system config db");

    // Exercise an isolated `libra init` pointing `LIBRA_CONFIG_SYSTEM_DB` at
    // our temporary system config database (never `/etc/libra/config.db`) and
    // verify the repository migration never leaks into SystemConfig's ledger.
    let init = i1048_run_libra(
        Path::new(env!("CARGO_BIN_EXE_libra")),
        &repo,
        &home,
        &["init", "--vault", "false"],
    );
    assert!(
        init.status.success(),
        "isolated libra init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let conn = db::establish_connection_for_role(
        system_db_path.to_str().expect("utf8 path"),
        DatabaseRole::SystemConfig,
    )
    .await
    .expect("reopen isolated system config db");
    assert!(
        !table_exists(&conn, "schema_versions").await,
        "SystemConfig must not contain Repository schema_versions table"
    );
    assert!(
        !table_exists(&conn, "namespace_reference").await,
        "SystemConfig must not contain namespace_reference table"
    );
    let config_count: i64 = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM configuration_schema_versions WHERE version = ?",
            [I1048_NS_VERSION.into()],
        ))
        .await
        .expect("query configuration_schema_versions")
        .expect("count row")
        .try_get_by_index(0)
        .expect("count value");
    assert_eq!(
        config_count, 0,
        "SystemConfig configuration_schema_versions ledger must exclude {I1048_NS_VERSION}"
    );
    conn.close().await.expect("close reopened system config db");
}

// =========================================================================
// Issue #556 SY-09: Legacy full-name Branch normalization, `canonical_reference`
// view, partial unique remote `Head` index, role isolation, and guarded down
// (2026120301, monotonically after MC-03 2026120201)
// =========================================================================

const SY09_VERSION: i64 = 2026120301;
const PRE_SY09_VERSION: i64 = 2026120201;
const SY14_VERSION: i64 = 2026120302;

async fn sy_view_exists(conn: &DatabaseConnection, name: &str) -> bool {
    conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT 1 FROM sqlite_master WHERE type = 'view' AND name = ? LIMIT 1",
        [name.into()],
    ))
    .await
    .expect("query sqlite_master view")
    .is_some()
}

async fn sy_trigger_exists(conn: &DatabaseConnection, name: &str) -> bool {
    conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = ? LIMIT 1",
        [name.into()],
    ))
    .await
    .expect("query sqlite_master trigger")
    .is_some()
}

async fn sy_reference_rows(
    conn: &DatabaseConnection,
) -> Vec<(Option<String>, String, Option<String>, Option<String>)> {
    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT name, kind, \"commit\", remote FROM reference ORDER BY kind, COALESCE(remote, ''), COALESCE(name, ''), id",
        ))
        .await
        .expect("select reference rows");
    rows.into_iter()
        .map(|row| {
            (
                row.try_get_by_index(0).unwrap(),
                row.try_get_by_index(1).unwrap(),
                row.try_get_by_index(2).unwrap(),
                row.try_get_by_index(3).unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn sy09_normalizes_unambiguous_legacy_full_branches() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_SY09_VERSION)
        .await
        .unwrap();

    // Seed unambiguous legacy full-name local & remote branches alongside normal rows.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
         ('refs/heads/legacy-local', 'Branch', '1111111111111111111111111111111111111111', NULL), \
         ('refs/heads/nested/branch', 'Branch', '2222222222222222222222222222222222222222', NULL), \
         ('refs/remotes/origin/legacy-rem', 'Branch', '3333333333333333333333333333333333333333', 'origin'), \
         ('refs/remotes/origin/team/feat', 'Branch', '4444444444444444444444444444444444444444', 'origin'), \
         ('already-short', 'Branch', '5555555555555555555555555555555555555555', NULL), \
         ('refs/tags/v1.0', 'Tag', '6666666666666666666666666666666666666666', NULL)",
    )
    .await
    .expect("seed legacy reference rows");

    let applied = runner
        .run_pending_up_to(&conn, SY09_VERSION)
        .await
        .expect("SY-09 must normalize unambiguous legacy full-name branches");
    assert_eq!(applied, vec![SY09_VERSION]);

    let rows = sy_reference_rows(&conn).await;
    assert_eq!(
        rows,
        vec![
            (
                Some("already-short".to_string()),
                "Branch".to_string(),
                Some("5555555555555555555555555555555555555555".to_string()),
                None,
            ),
            (
                Some("legacy-local".to_string()),
                "Branch".to_string(),
                Some("1111111111111111111111111111111111111111".to_string()),
                None,
            ),
            (
                Some("nested/branch".to_string()),
                "Branch".to_string(),
                Some("2222222222222222222222222222222222222222".to_string()),
                None,
            ),
            (
                Some("legacy-rem".to_string()),
                "Branch".to_string(),
                Some("3333333333333333333333333333333333333333".to_string()),
                Some("origin".to_string()),
            ),
            (
                Some("team/feat".to_string()),
                "Branch".to_string(),
                Some("4444444444444444444444444444444444444444".to_string()),
                Some("origin".to_string()),
            ),
            (
                Some("refs/tags/v1.0".to_string()),
                "Tag".to_string(),
                Some("6666666666666666666666666666666666666666".to_string()),
                None,
            ),
        ]
    );
}

#[tokio::test]
async fn sy09_aborts_on_branch_collision_or_malformed_name() {
    let cases: &[(&str, &str)] = &[
        (
            "local full/short collision",
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('refs/heads/dup', 'Branch', '1111111111111111111111111111111111111111', NULL), \
             ('dup', 'Branch', '2222222222222222222222222222222222222222', NULL)",
        ),
        (
            "remote full/short collision",
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('refs/remotes/origin/dup', 'Branch', '1111111111111111111111111111111111111111', 'origin'), \
             ('dup', 'Branch', '2222222222222222222222222222222222222222', 'origin')",
        ),
        (
            "null local branch name",
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             (NULL, 'Branch', '1111111111111111111111111111111111111111', NULL)",
        ),
        (
            "malformed local refs/ branch",
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('refs/heads/', 'Branch', '1111111111111111111111111111111111111111', NULL)",
        ),
        (
            "malformed remote refs/ branch for wrong remote",
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('refs/remotes/other/main', 'Branch', '1111111111111111111111111111111111111111', 'origin')",
        ),
        (
            "malformed refs/ tag name",
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('refs/tags/', 'Tag', '1111111111111111111111111111111111111111', NULL)",
        ),
    ];

    for (label, seed_sql) in cases {
        let (_dir, url, _path) = fresh_db_url();
        let conn = connect(&url).await;
        let runner = all_builtin_runner().unwrap();
        runner
            .run_pending_up_to(&conn, PRE_SY09_VERSION)
            .await
            .unwrap();
        // Also add a valid legacy full-name row to verify atomic rollback preserves ALL old rows.
        conn.execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('refs/heads/untouched', 'Branch', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', NULL)",
        )
        .await
        .unwrap();
        conn.execute_unprepared(seed_sql).await.unwrap();
        let before = sy_reference_rows(&conn).await;

        let err = runner
            .run_pending_up_to(&conn, SY09_VERSION)
            .await
            .expect_err(&format!("{label} must abort SY-09 migration fail-closed"));
        assert!(
            err.to_string().contains("SY-09 migration aborted"),
            "{label}: unexpected error: {err}"
        );
        assert_eq!(
            sy_reference_rows(&conn).await,
            before,
            "{label}: aborted migration must preserve every old row verbatim"
        );
        assert_eq!(
            runner.current_version(&conn).await.unwrap(),
            Some(PRE_SY09_VERSION),
            "{label}: schema version must stay at PRE_SY09_VERSION"
        );
        assert!(
            !sy_view_exists(&conn, "canonical_reference").await,
            "{label}: aborted migration must not leave canonical_reference view"
        );
    }
}

#[tokio::test]
async fn sy09_url_remote_legacy_branch_normalizes_and_rejects_malformed_suffix() {
    // 1. Pre-SY-09 repo with a legacy URL-remote tracking row (`ssh://...`
    // containing `//` in the remote name) must upgrade cleanly through both
    // SY-09 (2026120301) and SY-14 (2026120302), normalizing `name` to `"main"`.
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_SY09_VERSION)
        .await
        .unwrap();

    let url_remote = "ssh://git@ssh.github.com:443/libra-tools/libra.git";
    let legacy_full = format!("refs/remotes/{url_remote}/main");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (?, 'Branch', ?, ?)",
        [
            legacy_full.clone().into(),
            "1111111111111111111111111111111111111111".into(),
            url_remote.into(),
        ],
    ))
    .await
    .expect("seed legacy URL-remote tracking branch");

    let applied = runner
        .run_pending_up_to(&conn, SY14_VERSION)
        .await
        .expect("URL-remote tracking branch must upgrade cleanly through SY-09 and SY-14");
    assert_eq!(applied, vec![SY09_VERSION, SY14_VERSION]);
    assert_eq!(
        sy_reference_rows(&conn).await,
        vec![(
            Some("main".to_string()),
            "Branch".to_string(),
            Some("1111111111111111111111111111111111111111".to_string()),
            Some(url_remote.to_string()),
        )]
    );

    let canonical: String = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT canonical_name FROM canonical_reference WHERE source_table = 'reference'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(canonical, legacy_full);

    // Post-SY-14 triggers also permit further valid writes on the URL remote
    // while still blocking duplicate short+full rows.
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (?, 'Branch', ?, ?)",
        [
            format!("refs/remotes/{url_remote}/dev").into(),
            "2222222222222222222222222222222222222222".into(),
            url_remote.into(),
        ],
    ))
    .await
    .expect("SY-14 must allow valid full URL-remote tracking branch writes");
    assert!(
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (?, 'Branch', ?, ?)",
            [
                legacy_full.into(),
                "3333333333333333333333333333333333333333".into(),
                url_remote.into(),
            ],
        ))
        .await
        .is_err(),
        "SY-14 must still reject duplicate short+full row for URL remote"
    );

    // 2. Malformed `//` in the branch suffix (or in a short remote branch name)
    // must STILL abort SY-09 fail-closed and preserve all existing rows verbatim.
    let malformed_cases = [
        (
            "origin malformed branch suffix with //",
            "refs/remotes/origin/a//b".to_string(),
            "origin".to_string(),
        ),
        (
            "URL-remote malformed branch suffix with //",
            format!("refs/remotes/{url_remote}/a//b"),
            url_remote.to_string(),
        ),
        (
            "short remote branch name with //",
            "a//b".to_string(),
            "origin".to_string(),
        ),
    ];

    for (label, bad_name, remote) in malformed_cases {
        let (_bad_dir, bad_url, _bad_path) = fresh_db_url();
        let bad_conn = connect(&bad_url).await;
        runner
            .run_pending_up_to(&bad_conn, PRE_SY09_VERSION)
            .await
            .unwrap();
        bad_conn
            .execute_raw(Statement::from_sql_and_values(
                bad_conn.get_database_backend(),
                "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (?, 'Branch', ?, ?)",
                [
                    bad_name.into(),
                    "4444444444444444444444444444444444444444".into(),
                    remote.into(),
                ],
            ))
            .await
            .unwrap();
        let before = sy_reference_rows(&bad_conn).await;

        let err = runner
            .run_pending_up_to(&bad_conn, SY09_VERSION)
            .await
            .expect_err(&format!("{label} must abort SY-09 fail-closed"));
        assert!(
            err.to_string().contains("SY-09 migration aborted"),
            "{label}: unexpected error: {err}"
        );
        assert_eq!(
            sy_reference_rows(&bad_conn).await,
            before,
            "{label}: aborted migration must preserve rows verbatim"
        );
        assert_eq!(
            runner.current_version(&bad_conn).await.unwrap(),
            Some(PRE_SY09_VERSION)
        );
    }
}

#[tokio::test]
async fn sy09_canonical_view_maps_all_ref_kinds() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY09_VERSION).await.unwrap();

    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote, worktree_id) VALUES \
         ('main', 'Branch', '1111111111111111111111111111111111111111', NULL, NULL), \
         ('dev', 'Branch', '2222222222222222222222222222222222222222', 'origin', NULL), \
         ('refs/tags/v1.0', 'Tag', '3333333333333333333333333333333333333333', NULL, NULL), \
         ('main', 'Head', NULL, NULL, NULL), \
         ('topic', 'Head', NULL, NULL, 'wt-1'), \
         ('dev', 'Head', NULL, 'origin', NULL); \
         INSERT INTO symbolic_reference (name, target, worktree_id) VALUES \
         ('refs/heads/dangling', 'nowhere', NULL), \
         ('DANGLING_HEAD', 'refs/heads/missing', NULL), \
         ('DANGLING_HEAD', 'refs/heads/wt-missing', 'wt-1')",
    )
    .await
    .expect("seed all ref kinds");

    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT canonical_name, scope_key, source_table, is_symbolic \
             FROM canonical_reference \
             ORDER BY canonical_name, scope_key, source_table",
        ))
        .await
        .expect("query canonical_reference view");
    let mapped: Vec<(String, String, String, i64)> = rows
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index(0).unwrap(),
                row.try_get_by_index(1).unwrap(),
                row.try_get_by_index(2).unwrap(),
                row.try_get_by_index(3).unwrap(),
            )
        })
        .collect();

    assert_eq!(
        mapped,
        vec![
            (
                "DANGLING_HEAD".to_string(),
                "".to_string(),
                "symbolic_reference".to_string(),
                1
            ),
            (
                "DANGLING_HEAD".to_string(),
                "wt-1".to_string(),
                "symbolic_reference".to_string(),
                1
            ),
            (
                "HEAD".to_string(),
                "".to_string(),
                "reference".to_string(),
                1
            ),
            (
                "HEAD".to_string(),
                "wt-1".to_string(),
                "reference".to_string(),
                1
            ),
            (
                "refs/heads/dangling".to_string(),
                "".to_string(),
                "symbolic_reference".to_string(),
                1
            ),
            (
                "refs/heads/main".to_string(),
                "".to_string(),
                "reference".to_string(),
                0
            ),
            (
                "refs/remotes/origin/HEAD".to_string(),
                "".to_string(),
                "reference".to_string(),
                1
            ),
            (
                "refs/remotes/origin/dev".to_string(),
                "".to_string(),
                "reference".to_string(),
                0
            ),
            (
                "refs/tags/v1.0".to_string(),
                "".to_string(),
                "reference".to_string(),
                0
            ),
        ]
    );
}

#[tokio::test]
async fn sy09_remote_head_unique_index_enforced() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY09_VERSION).await.unwrap();

    let idx_sql = sy01_index_sql(&conn, "idx_reference_remote_head_unique")
        .await
        .expect("idx_reference_remote_head_unique must exist");
    assert!(
        idx_sql.contains("UNIQUE") && idx_sql.contains("remote"),
        "unexpected remote head index SQL: {idx_sql}"
    );

    // First symbolic remote HEAD succeeds.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('main', 'Head', NULL, 'origin')",
    )
    .await
    .expect("first remote HEAD");

    // Second detached remote HEAD for the same remote is rejected.
    let detached_dup = conn
        .execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (NULL, 'Head', '1111111111111111111111111111111111111111', 'origin')",
        )
        .await;
    assert!(
        detached_dup.is_err(),
        "detached remote HEAD must not coexist with symbolic remote HEAD for same remote"
    );

    // Second symbolic remote HEAD for the same remote is rejected.
    let sym_dup = conn
        .execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('dev', 'Head', NULL, 'origin')",
        )
        .await;
    assert!(
        sym_dup.is_err(),
        "second symbolic remote HEAD for same remote must be rejected"
    );

    // Distinct remote succeeds.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES (NULL, 'Head', '2222222222222222222222222222222222222222', 'upstream')",
    )
    .await
    .expect("distinct remote HEAD must succeed");
}

#[tokio::test]
async fn sy09_existing_duplicate_remote_heads_abort_migration() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn, PRE_SY09_VERSION)
        .await
        .unwrap();

    // Seed symbolic + detached remote HEAD rows for the same remote before SY-09.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
         ('main', 'Head', NULL, 'origin'), \
         (NULL, 'Head', '1111111111111111111111111111111111111111', 'origin')",
    )
    .await
    .expect("seed duplicate remote HEAD rows pre-SY-09");
    let before = sy_reference_rows(&conn).await;

    let err = runner
        .run_pending_up_to(&conn, SY09_VERSION)
        .await
        .expect_err("duplicate remote HEAD rows must abort SY-09 migration fail-closed");
    assert!(
        err.to_string().contains("duplicate remote HEAD"),
        "unexpected error: {err}"
    );
    assert_eq!(
        sy_reference_rows(&conn).await,
        before,
        "aborted migration must preserve all duplicate rows"
    );
    assert_eq!(
        runner.current_version(&conn).await.unwrap(),
        Some(PRE_SY09_VERSION)
    );
}

#[tokio::test]
async fn sy09_fresh_upgrade_and_down_converge() {
    // 1. Fresh DB via create_database_for_role.
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh_path = fresh_dir.path().join("fresh.db");
    let fresh_conn =
        db::create_database_for_role(fresh_path.to_str().unwrap(), DatabaseRole::Repository)
            .await
            .unwrap();

    // 2. Upgraded DB from PRE_SY09_VERSION to tip.
    let (_up_dir, up_url, _up_path) = fresh_db_url();
    let up_conn = connect(&up_url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&up_conn, PRE_SY09_VERSION)
        .await
        .unwrap();
    assert!(!sy_view_exists(&up_conn, "canonical_reference").await);
    let newly = runner.run_pending(&up_conn).await.unwrap();
    assert!(newly.contains(&SY09_VERSION));

    assert_eq!(
        sy01_index_sql(&fresh_conn, "idx_reference_remote_head_unique").await,
        sy01_index_sql(&up_conn, "idx_reference_remote_head_unique").await
    );
    assert!(sy_view_exists(&fresh_conn, "canonical_reference").await);
    assert!(sy_view_exists(&up_conn, "canonical_reference").await);

    // 3. Guarded down: empty succeeds, non-empty fails closed.
    let (_d_dir, d_url, _d_path) = fresh_db_url();
    let d_conn = connect(&d_url).await;
    runner
        .run_pending_up_to(&d_conn, SY09_VERSION)
        .await
        .unwrap();
    let rolled = runner
        .rollback_to(&d_conn, PRE_SY09_VERSION)
        .await
        .expect("empty SY-09 rollback must succeed");
    assert_eq!(rolled, vec![SY09_VERSION]);
    assert!(!sy_view_exists(&d_conn, "canonical_reference").await);
    assert!(
        sy01_index_sql(&d_conn, "idx_reference_remote_head_unique")
            .await
            .is_none()
    );

    runner
        .run_pending_up_to(&d_conn, SY09_VERSION)
        .await
        .unwrap();
    d_conn
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/keep', 'nowhere', NULL)",
        )
        .await
        .unwrap();
    let err = runner
        .rollback_to(&d_conn, PRE_SY09_VERSION)
        .await
        .expect_err("non-empty symbolic_reference must block SY-09 down");
    assert!(err.to_string().contains("non-empty symbolic_reference"));
    assert!(sy_view_exists(&d_conn, "canonical_reference").await);
    assert!(
        sy01_index_sql(&d_conn, "idx_reference_remote_head_unique")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn sy09_migration_roles_and_fault_recovery() {
    // Only Repository registers SY09_VERSION.
    assert!(
        db::schema::migrations_for_role(DatabaseRole::Repository)
            .iter()
            .any(|m| m.version == SY09_VERSION && m.name == "symbolic_reference_canonical")
    );
    for role in [
        DatabaseRole::GlobalConfig,
        DatabaseRole::SystemConfig,
        DatabaseRole::Derived,
    ] {
        assert!(
            db::schema::migrations_for_role(role)
                .iter()
                .all(|m| m.version != SY09_VERSION)
        );
    }

    // GlobalConfig and SystemConfig remain untouched.
    for role in [DatabaseRole::GlobalConfig, DatabaseRole::SystemConfig] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.db");
        let conn = db::create_database_for_role(path.to_str().unwrap(), role)
            .await
            .unwrap();
        assert!(!sy_view_exists(&conn, "canonical_reference").await);
        assert!(!table_exists(&conn, "schema_versions").await);
    }

    // Derived DB refuses migrations with zero byte changes.
    let dir = tempfile::tempdir().unwrap();
    let derived_path = dir.path().join("derived.db");
    std::fs::write(&derived_path, b"sy09-derived-sentinel").unwrap();
    let before_bytes = std::fs::read(&derived_path).unwrap();
    let mem = Database::connect("sqlite::memory:").await.unwrap();
    assert!(
        db::schema::upgrade_connection_for_role(&mem, DatabaseRole::Derived)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&derived_path).unwrap(), before_bytes);

    // Fault recovery: colliding TABLE named `canonical_reference` aborts SY-09 cleanly;
    // removing it allows clean retry.
    let (_f_dir, f_url, _f_path) = fresh_db_url();
    let f_conn = connect(&f_url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&f_conn, PRE_SY09_VERSION)
        .await
        .unwrap();
    f_conn
        .execute_unprepared("CREATE TABLE canonical_reference (x INTEGER)")
        .await
        .unwrap();
    assert!(
        runner
            .run_pending_up_to(&f_conn, SY09_VERSION)
            .await
            .is_err(),
        "table colliding with canonical_reference view must fail SY-09"
    );
    assert_eq!(
        runner.current_version(&f_conn).await.unwrap(),
        Some(PRE_SY09_VERSION)
    );
    assert!(
        sy01_index_sql(&f_conn, "idx_reference_remote_head_unique")
            .await
            .is_none(),
        "failed SY-09 must roll back remote head index"
    );
    f_conn
        .execute_unprepared("DROP TABLE canonical_reference")
        .await
        .unwrap();
    assert_eq!(
        runner
            .run_pending_up_to(&f_conn, SY09_VERSION)
            .await
            .unwrap(),
        vec![SY09_VERSION]
    );
    assert!(sy_view_exists(&f_conn, "canonical_reference").await);
}

// =========================================================================
// Issue #556 SY-14: Cross-table occupancy, `/` hierarchy, non-canonical
// Branch rejection, literal `_`/`%`, concurrent atomicity, outer rollback,
// guarded down, role isolation, and EXPLAIN QUERY PLAN index verification
// (2026120302, monotonically after SY-09 2026120301)
// =========================================================================

#[tokio::test]
async fn sy14_cross_table_insert_both_orders() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();

    // Direction 1: `reference` first -> `symbolic_reference` blocked.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
         ('main', 'Branch', '1111111111111111111111111111111111111111', NULL), \
         ('dev', 'Branch', '2222222222222222222222222222222222222222', 'origin'), \
         ('refs/tags/v1', 'Tag', '3333333333333333333333333333333333333333', NULL), \
         ('main', 'Head', NULL, 'origin')",
    )
    .await
    .unwrap();
    for colliding in [
        "refs/heads/main",
        "refs/remotes/origin/dev",
        "refs/tags/v1",
        "refs/remotes/origin/HEAD",
    ] {
        let err = conn
            .execute_unprepared(&format!(
                "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('{colliding}', 'nowhere', NULL)"
            ))
            .await;
        assert!(
            err.is_err(),
            "inserting symbolic_reference '{colliding}' over existing reference must abort"
        );
    }

    // Direction 2: `symbolic_reference` first -> `reference` blocked.
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES \
         ('refs/heads/sym-local', 'nowhere', NULL), \
         ('refs/remotes/origin/sym-rem', 'nowhere', NULL), \
         ('refs/tags/sym-tag', 'nowhere', NULL), \
         ('refs/remotes/other/HEAD', 'refs/remotes/other/main', NULL)",
    )
    .await
    .unwrap();
    for sql in [
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('sym-local', 'Branch', '4444444444444444444444444444444444444444', NULL)",
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('sym-rem', 'Branch', '4444444444444444444444444444444444444444', 'origin')",
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('refs/tags/sym-tag', 'Tag', '4444444444444444444444444444444444444444', NULL)",
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('main', 'Head', NULL, 'other')",
    ] {
        let err = conn.execute_unprepared(sql).await;
        assert!(
            err.is_err(),
            "inserting reference colliding with symbolic_reference must abort: {sql}"
        );
    }
}

#[tokio::test]
async fn sy14_cross_table_update_conflict() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();

    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
         ('alpha', 'Branch', '1111111111111111111111111111111111111111', NULL), \
         ('beta', 'Branch', '2222222222222222222222222222222222222222', NULL); \
         INSERT INTO symbolic_reference (name, target, worktree_id) VALUES \
         ('refs/heads/gamma', 'nowhere', NULL)",
    )
    .await
    .unwrap();

    // Updating `reference` row onto existing `symbolic_reference` name aborts.
    assert!(
        conn.execute_unprepared("UPDATE reference SET name = 'gamma' WHERE name = 'beta'")
            .await
            .is_err()
    );
    // Updating `symbolic_reference` row onto existing `reference` name aborts.
    assert!(
        conn.execute_unprepared(
            "UPDATE symbolic_reference SET name = 'refs/heads/alpha' WHERE name = 'refs/heads/gamma'"
        )
        .await
        .is_err()
    );
    // Updating target of existing valid `symbolic_reference` succeeds.
    conn.execute_unprepared(
        "UPDATE symbolic_reference SET target = 'refs/heads/alpha' WHERE name = 'refs/heads/gamma'",
    )
    .await
    .expect("updating non-conflicting target must succeed");
}

#[tokio::test]
async fn sy14_hierarchy_conflict_both_orders() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();

    // 1. Direct parent exists -> child symref blocked; direct child exists -> parent symref blocked.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
         ('parent', 'Branch', '1111111111111111111111111111111111111111', NULL), \
         ('dir/child', 'Branch', '2222222222222222222222222222222222222222', NULL)",
    )
    .await
    .unwrap();
    assert!(
        conn.execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/parent/sub', 'nowhere', NULL)"
        )
        .await
        .is_err()
    );
    assert!(
        conn.execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/dir', 'nowhere', NULL)"
        )
        .await
        .is_err()
    );

    // 2. Symref parent exists -> direct child blocked; symref child exists -> direct parent blocked.
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES \
         ('refs/heads/sparent', 'nowhere', NULL), \
         ('refs/heads/sdir/schild', 'nowhere', NULL)",
    )
    .await
    .unwrap();
    assert!(
        conn.execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('sparent/sub', 'Branch', '3333333333333333333333333333333333333333', NULL)"
        )
        .await
        .is_err()
    );
    assert!(
        conn.execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('sdir', 'Branch', '3333333333333333333333333333333333333333', NULL)"
        )
        .await
        .is_err()
    );

    // 3. Self-hierarchy conflicts inside `symbolic_reference` (both parent->child and child->parent).
    assert!(
        conn.execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/sparent/nested', 'nowhere', NULL)"
        )
        .await
        .is_err()
    );
    assert!(
        conn.execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/sdir', 'nowhere', NULL)"
        )
        .await
        .is_err()
    );

    // 4. UPDATE introducing hierarchy conflict is also blocked in both tables.
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/safe', 'nowhere', NULL)",
    )
    .await
    .unwrap();
    assert!(
        conn.execute_unprepared(
            "UPDATE symbolic_reference SET name = 'refs/heads/sparent/x' WHERE name = 'refs/heads/safe'"
        )
        .await
        .is_err()
    );
    assert!(
        conn.execute_unprepared("UPDATE reference SET name = 'sparent/x' WHERE name = 'parent'")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sy14_rejects_noncanonical_branch_writes() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();

    // Non-canonical INSERTs rejected.
    for sql in [
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('refs/heads/foo', 'Branch', '1111111111111111111111111111111111111111', NULL)",
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('refs/tags/v1', 'Branch', '1111111111111111111111111111111111111111', NULL)",
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('refs/remotes/other/foo', 'Branch', '1111111111111111111111111111111111111111', 'origin')",
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('refs/heads/foo', 'Branch', '1111111111111111111111111111111111111111', 'origin')",
    ] {
        let err = conn
            .execute_unprepared(sql)
            .await
            .expect_err("non-canonical Branch insert must fail");
        assert!(err.to_string().contains("non-canonical Branch"), "{err}");
    }

    // Valid remote tracking ref (`refs/remotes/origin/main` with `remote = 'origin'`)
    // used by fetch/clone/update-ref succeeds, blocks duplicate short row `main`,
    // and blocks conflicting symbolic_reference rows.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('refs/remotes/origin/main', 'Branch', '1111111111111111111111111111111111111111', 'origin')",
    )
    .await
    .expect("valid same-remote full tracking branch succeeds");
    let dup_err = conn
        .execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('main', 'Branch', '2222222222222222222222222222222222222222', 'origin')",
        )
        .await
        .expect_err("duplicate short+full remote branch must fail");
    assert!(
        dup_err.to_string().contains("duplicate short and full"),
        "{dup_err}"
    );
    let sym_conflict = conn
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/remotes/origin/main', 'nowhere', NULL)",
        )
        .await
        .expect_err("symbolic_reference colliding with full remote tracking branch must fail");
    assert!(
        sym_conflict.to_string().contains("SY-14 guard"),
        "{sym_conflict}"
    );

    // Non-canonical UPDATE rejected.
    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('good', 'Branch', '1111111111111111111111111111111111111111', NULL)",
    )
    .await
    .unwrap();
    let err = conn
        .execute_unprepared("UPDATE reference SET name = 'refs/heads/good' WHERE name = 'good'")
        .await
        .expect_err("non-canonical Branch update must fail");
    assert!(err.to_string().contains("non-canonical Branch"), "{err}");
}

#[tokio::test]
async fn sy14_refname_metacharacters_are_literal() {
    let (_dir, url, _path) = fresh_db_url();
    let conn2 = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner
        .run_pending_up_to(&conn2, SY14_VERSION)
        .await
        .unwrap();

    // `_` and `%` must be compared literally, NEVER as SQL LIKE wildcards.
    conn2
        .execute_unprepared(
            "INSERT INTO reference (name, kind, \"commit\", remote) VALUES \
             ('a_b', 'Branch', '1111111111111111111111111111111111111111', NULL), \
             ('foo%', 'Branch', '2222222222222222222222222222222222222222', NULL), \
             ('a_b_extra', 'Branch', '3333333333333333333333333333333333333333', NULL)",
        )
        .await
        .expect("insert literal _ and % branches");

    // Non-matching names with different characters where LIKE wildcards would false-match.
    for ok_sym in [
        "refs/heads/axb",
        "refs/heads/foobar",
        "refs/heads/foox/bar",
        "refs/heads/axb_child",
        "refs/heads/a_b-2",
        "refs/heads/foo%2",
        "refs/heads/A_B", // Case-sensitive!
    ] {
        conn2
            .execute_unprepared(&format!(
                "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('{ok_sym}', 'nowhere', NULL)"
            ))
            .await
            .unwrap_or_else(|e| panic!("literal metacharacter ref '{ok_sym}' must not false-conflict: {e}"));
    }

    // Actual literal prefix conflicts STILL abort.
    for conflict_sym in [
        "refs/heads/a_b/sub",
        "refs/heads/foo%/sub",
        "refs/heads/foo%",
    ] {
        assert!(
            conn2
                .execute_unprepared(&format!(
                    "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('{conflict_sym}', 'nowhere', NULL)"
                ))
                .await
                .is_err(),
            "exact/child match on literal metacharacter ref '{conflict_sym}' must abort"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sy14_concurrent_writers_never_duplicate() {
    use std::sync::Arc;

    use tokio::sync::Barrier;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("concurrent.db");
    let setup = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();
    setup.close().await.unwrap();

    let url = format!("sqlite://{}?mode=rw", path.display());
    for round in 0..8 {
        let name = format!("race-{round}");
        let full = format!("refs/heads/{name}");
        let mut opts = sea_orm::ConnectOptions::new(url.clone());
        opts.max_connections(1).sqlx_logging(false);
        let c1 = Database::connect(opts.clone()).await.unwrap();
        let c2 = Database::connect(opts).await.unwrap();
        c1.execute_unprepared("PRAGMA busy_timeout = 5000")
            .await
            .unwrap();
        c2.execute_unprepared("PRAGMA busy_timeout = 5000")
            .await
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let n1 = name.clone();
        let f2 = full.clone();

        let (r1, r2) = tokio::join!(
            async move {
                b1.wait().await;
                let txn = db::begin_write_transaction(&c1).await?;
                let res = txn
                    .execute_unprepared(&format!(
                        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('{n1}', 'Branch', '1111111111111111111111111111111111111111', NULL)"
                    ))
                    .await;
                match res {
                    Ok(_) => txn.commit().await,
                    Err(e) => {
                        let _ = txn.rollback().await;
                        Err(e)
                    }
                }
            },
            async move {
                b2.wait().await;
                let txn = db::begin_write_transaction(&c2).await?;
                let res = txn
                    .execute_unprepared(&format!(
                        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('{f2}', 'nowhere', NULL)"
                    ))
                    .await;
                match res {
                    Ok(_) => txn.commit().await,
                    Err(e) => {
                        let _ = txn.rollback().await;
                        Err(e)
                    }
                }
            }
        );

        assert!(
            r1.is_ok() ^ r2.is_ok(),
            "round {round}: exactly one concurrent writer must win; r1={r1:?}, r2={r2:?}"
        );
    }

    let check = connect(&url).await;
    let dups: i64 = check
        .query_one_raw(Statement::from_string(
            check.get_database_backend(),
            "SELECT COUNT(*) FROM ( \
                SELECT canonical_name, scope_key \
                FROM canonical_reference \
                GROUP BY canonical_name, scope_key \
                HAVING COUNT(*) > 1 \
            )",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(
        dups, 0,
        "canonical_reference must never contain duplicate representations"
    );
}

#[tokio::test]
async fn sy14_trigger_abort_rolls_back_outer_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollback.db");
    let conn = db::create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();

    conn.execute_unprepared(
        "INSERT INTO reference (name, kind, \"commit\", remote) VALUES ('existing', 'Branch', '1111111111111111111111111111111111111111', NULL)",
    )
    .await
    .unwrap();

    // Multi-statement outer write transaction: first write succeeds, second hits SY-14 trigger ABORT;
    // propagating the error rolls back the entire outer transaction (including the first write).
    let txn = db::begin_write_transaction(&conn).await.unwrap();
    txn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/staged-first', 'nowhere', NULL)",
    )
    .await
    .expect("first write in txn succeeds");
    let abort_err = txn
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/existing', 'nowhere', NULL)",
        )
        .await
        .expect_err("second write colliding with direct branch must abort");
    assert!(abort_err.to_string().contains("SY-14 guard"), "{abort_err}");
    txn.rollback().await.expect("rollback outer transaction");

    let count: i64 = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM symbolic_reference",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(
        count, 0,
        "rolling back outer transaction after trigger ABORT must leave zero rows"
    );

    // Busy exhaustion on a locked database also leaves zero writes.
    conn.execute_unprepared("PRAGMA journal_mode = DELETE")
        .await
        .unwrap();
    conn.close().await.unwrap();

    let url = format!("sqlite://{}?mode=rw", path.display());
    let mut opts = sea_orm::ConnectOptions::new(url);
    opts.max_connections(1).sqlx_logging(false);
    let locker = Database::connect(opts.clone()).await.unwrap();
    let writer = Database::connect(opts).await.unwrap();
    locker.execute_unprepared("BEGIN EXCLUSIVE").await.unwrap();
    writer
        .execute_unprepared("PRAGMA busy_timeout = 0")
        .await
        .unwrap();
    let busy_err = writer
        .execute_unprepared(
            "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/busy-fail', 'nowhere', NULL)",
        )
        .await
        .expect_err("write against locked db with busy_timeout=0 must fail");
    assert!(
        busy_err.to_string().contains("locked") || busy_err.to_string().contains("busy"),
        "unexpected busy error: {busy_err}"
    );
    locker.execute_unprepared("ROLLBACK").await.unwrap();

    let after_busy: i64 = locker
        .query_one_raw(Statement::from_string(
            locker.get_database_backend(),
            "SELECT COUNT(*) FROM symbolic_reference",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(after_busy, 0, "busy exhaustion must leave zero writes");
}

#[tokio::test]
async fn sy14_down_refuses_nonempty_and_roles_isolated() {
    // Role isolation: only Repository registers SY-14.
    assert!(
        db::schema::migrations_for_role(DatabaseRole::Repository)
            .iter()
            .any(|m| m.version == SY14_VERSION && m.name == "symbolic_reference_triggers")
    );
    for role in [
        DatabaseRole::GlobalConfig,
        DatabaseRole::SystemConfig,
        DatabaseRole::Derived,
    ] {
        assert!(
            db::schema::migrations_for_role(role)
                .iter()
                .all(|m| m.version != SY14_VERSION)
        );
    }

    // Empty down drops triggers and indexes cleanly; non-empty down fails closed.
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();

    let triggers = [
        "trg_reference_after_insert_canonical_guard",
        "trg_reference_after_update_canonical_guard",
        "trg_symbolic_reference_after_insert_canonical_guard",
        "trg_symbolic_reference_after_update_canonical_guard",
    ];
    for trg in triggers {
        assert!(
            sy_trigger_exists(&conn, trg).await,
            "trigger {trg} must exist"
        );
    }

    let rolled = runner
        .rollback_to(&conn, SY09_VERSION)
        .await
        .expect("empty SY-14 down must succeed");
    assert_eq!(rolled, vec![SY14_VERSION]);
    for trg in triggers {
        assert!(
            !sy_trigger_exists(&conn, trg).await,
            "trigger {trg} must be dropped"
        );
    }

    // Re-apply, insert a symref row, prove down fails closed preserving triggers & row.
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();
    conn.execute_unprepared(
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES ('refs/heads/protected', 'nowhere', NULL)",
    )
    .await
    .unwrap();
    let err = runner
        .rollback_to(&conn, SY09_VERSION)
        .await
        .expect_err("non-empty symbolic_reference must block SY-14 down");
    assert!(err.to_string().contains("non-empty symbolic_reference"));
    for trg in triggers {
        assert!(
            sy_trigger_exists(&conn, trg).await,
            "trigger {trg} must remain intact"
        );
    }
    assert_eq!(
        runner.current_version(&conn).await.unwrap(),
        Some(SY14_VERSION)
    );
}

#[tokio::test]
async fn sy14_conflict_query_plans_use_indexes() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending_up_to(&conn, SY14_VERSION).await.unwrap();

    let probes: &[(&str, &str, &[&str])] = &[
        (
            "symref_eq",
            "SELECT 1 FROM symbolic_reference WHERE name = 'refs/heads/foo'",
            &["idx_symbolic_reference_name_scope"],
        ),
        (
            "symref_child",
            "SELECT 1 FROM symbolic_reference WHERE name >= 'refs/heads/foo/' AND name < 'refs/heads/foo0'",
            &["idx_symbolic_reference_name_scope"],
        ),
        (
            "symref_parent",
            "WITH RECURSIVE anc(p, r) AS ( \
                SELECT substr('refs/heads/a/b/c', 1, instr('refs/heads/a/b/c', '/') - 1), \
                       substr('refs/heads/a/b/c', instr('refs/heads/a/b/c', '/') + 1) \
                WHERE instr('refs/heads/a/b/c', '/') > 0 \
                UNION ALL \
                SELECT p || '/' || substr(r, 1, instr(r, '/') - 1), \
                       substr(r, instr(r, '/') + 1) \
                FROM anc WHERE instr(r, '/') > 0 \
             ) \
             SELECT 1 FROM anc JOIN symbolic_reference s ON s.name = anc.p",
            &["idx_symbolic_reference_name_scope"],
        ),
        (
            "local_branch_eq",
            "SELECT 1 FROM reference WHERE kind = 'Branch' AND remote IS NULL AND name = 'foo'",
            &["idx_reference_local_branch_name", "idx_name_kind"],
        ),
        (
            "local_branch_child",
            "SELECT 1 FROM reference WHERE kind = 'Branch' AND remote IS NULL AND name >= 'foo/' AND name < 'foo0'",
            &["idx_reference_local_branch_name", "idx_name_kind"],
        ),
        (
            "local_branch_parent",
            "WITH RECURSIVE anc(p, r) AS ( \
                SELECT substr('a/b/c', 1, instr('a/b/c', '/') - 1), \
                       substr('a/b/c', instr('a/b/c', '/') + 1) \
                WHERE instr('a/b/c', '/') > 0 \
                UNION ALL \
                SELECT p || '/' || substr(r, 1, instr(r, '/') - 1), \
                       substr(r, instr(r, '/') + 1) \
                FROM anc WHERE instr(r, '/') > 0 \
             ) \
             SELECT 1 FROM anc JOIN reference r ON r.kind = 'Branch' AND r.remote IS NULL AND r.name = anc.p",
            &["idx_reference_local_branch_name", "idx_name_kind"],
        ),
        (
            "remote_branch_child",
            "SELECT 1 FROM reference WHERE kind = 'Branch' AND remote IS NOT NULL AND remote = 'origin' AND name >= 'foo/' AND name < 'foo0'",
            &["idx_reference_remote_branch_name", "idx_name_kind_remote"],
        ),
        (
            "tag_child",
            "SELECT 1 FROM reference WHERE kind = 'Tag' AND remote IS NULL AND name >= 'refs/tags/v1/' AND name < 'refs/tags/v10'",
            &["idx_reference_tag_name", "idx_name_kind"],
        ),
        (
            "remote_head_eq",
            "SELECT 1 FROM reference WHERE kind = 'Head' AND remote IS NOT NULL AND remote = 'origin'",
            &["idx_reference_remote_head_unique"],
        ),
    ];

    for (label, sql, expected_indexes) in probes {
        let rows = conn
            .query_all_raw(Statement::from_string(
                conn.get_database_backend(),
                format!("EXPLAIN QUERY PLAN {sql}"),
            ))
            .await
            .unwrap_or_else(|e| panic!("EXPLAIN QUERY PLAN failed for {label}: {e}"));
        let details: Vec<String> = rows
            .into_iter()
            .map(|row| row.try_get_by_index::<String>(3).unwrap())
            .collect();
        let joined = details.join(" | ");
        assert!(
            joined.contains("SEARCH") && expected_indexes.iter().any(|idx| joined.contains(idx)),
            "{label}: expected SEARCH using one of {expected_indexes:?}, got: {joined}"
        );
        assert!(
            !joined.contains("SCAN reference") && !joined.contains("SCAN symbolic_reference"),
            "{label}: unexpected full table scan in plan: {joined}"
        );
    }
}

#[tokio::test]
async fn rbt02_pseudo_reference_up_and_guarded_down() {
    let (_dir, url, _path) = fresh_db_url();
    let conn = connect(&url).await;
    let runner = all_builtin_runner().unwrap();
    runner.run_pending(&conn).await.unwrap();
    assert_eq!(
        runner.current_version(&conn).await.unwrap(),
        Some(2026120601)
    );
    assert!(table_exists(&conn, "pseudo_reference").await);
    assert!(table_exists(&conn, "generic_reference").await);

    // Non-empty pseudo_reference blocks rollback (fail-closed).
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO pseudo_reference (name, target_oid, worktree_id) VALUES ('CHERRY_PICK_HEAD', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', NULL)",
    ))
    .await
    .unwrap();
    let err = runner
        .rollback_to(&conn, SY14_VERSION)
        .await
        .expect_err("non-empty pseudo_reference must block rollback");
    assert!(
        err.to_string()
            .contains("refusing to drop pseudo_reference"),
        "unexpected rollback error: {err}"
    );
    assert!(table_exists(&conn, "pseudo_reference").await);
    assert!(table_exists(&conn, "generic_reference").await);

    // Empty pseudo_reference but non-empty generic_reference ALSO blocks rollback (fail-closed).
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM pseudo_reference",
    ))
    .await
    .unwrap();
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO generic_reference (name, target_oid) VALUES ('refs/odd/spot', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')",
    ))
    .await
    .unwrap();
    let err = runner
        .rollback_to(&conn, SY14_VERSION)
        .await
        .expect_err("non-empty generic_reference must block rollback");
    assert!(
        err.to_string()
            .contains("refusing to drop generic_reference"),
        "unexpected rollback error: {err}"
    );
    assert!(table_exists(&conn, "pseudo_reference").await);
    assert!(table_exists(&conn, "generic_reference").await);

    // Both tables empty rolls back cleanly.
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM generic_reference",
    ))
    .await
    .unwrap();
    let rolled = runner.rollback_to(&conn, SY14_VERSION).await.unwrap();
    assert_eq!(rolled, vec![2026120601]);
    assert!(!table_exists(&conn, "pseudo_reference").await);
    assert!(!table_exists(&conn, "generic_reference").await);
}

#[test]
fn protected_linked_worktree_storage_is_refused_without_modifying_database() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let init = check_rebuild_libra(home.path())
        .current_dir(root.path())
        .args(["init"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let database = root.path().join(".libra").join("libra.db");
    let before = std::fs::read(&database).unwrap();

    let linked = tempfile::tempdir().unwrap();
    let local = linked.path().join(".libra");
    std::fs::create_dir(&local).unwrap();
    let common = database.parent().unwrap();
    std::fs::write(local.join("commondir"), common.to_str().unwrap()).unwrap();
    std::fs::write(local.join("worktree_id"), "schema-guard-fixture\n").unwrap();
    let child = linked.path().join("nested");
    std::fs::create_dir(&child).unwrap();

    let result = check_rebuild_libra(home.path())
        .current_dir(&child)
        .env("LIBRA_PROTECTED_REPO_STORAGE", common)
        .args(["status"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "{stderr}");
    assert!(
        stderr.contains("protected Libra repository storage"),
        "{stderr}"
    );
    assert!(stderr.contains("LBR-REPO-003"), "{stderr}");
    assert!(
        !stderr.contains(&common.display().to_string()),
        "CLI refusal must not leak protected storage path: {stderr}"
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);

    // `init` targeting the protected root must also fail with LBR-REPO-003.
    let init_protected = check_rebuild_libra(home.path())
        .current_dir(root.path())
        .env("LIBRA_PROTECTED_REPO_STORAGE", common)
        .args(["init"])
        .output()
        .unwrap();
    let init_stderr = String::from_utf8_lossy(&init_protected.stderr);
    assert!(!init_protected.status.success(), "{init_stderr}");
    assert!(init_stderr.contains("LBR-REPO-003"), "{init_stderr}");
    assert!(
        !init_stderr.contains(&common.display().to_string()),
        "init refusal must not leak protected storage path: {init_stderr}"
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);

    // Ambient-free commands (such as `completions` and `logfile`) must still
    // succeed when invoked from inside a protected directory.
    let completions = check_rebuild_libra(home.path())
        .current_dir(&child)
        .env("LIBRA_PROTECTED_REPO_STORAGE", common)
        .args(["completions", "bash"])
        .output()
        .unwrap();
    assert!(
        completions.status.success(),
        "{}",
        String::from_utf8_lossy(&completions.stderr)
    );
    let logfile = check_rebuild_libra(home.path())
        .current_dir(&child)
        .env("LIBRA_PROTECTED_REPO_STORAGE", common)
        .args(["logfile"])
        .output()
        .unwrap();
    assert!(
        logfile.status.success(),
        "{}",
        String::from_utf8_lossy(&logfile.stderr)
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
}

#[cfg(all(unix, feature = "test-bridge-hooks"))]
#[path = "helpers/sqr_capture_witness.rs"]
mod sqr_capture_witness;

#[tokio::test]
async fn sqr105_cached_repository_does_not_lend_a_replaced_pool() {
    if let Ok(mode) = std::env::var("SQR105_UPGRADE_CHILD") {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                db::set_schema_upgrade_allowed(true);
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _restore = Restore;
        db::set_schema_upgrade_allowed(mode.parse().unwrap());
        closed_handle_replacement().await;
        replacement_case().await;
        guarded_capture_creation().await;
        println!("completed replacement {mode}");
        return;
    }
    for mode in ["true", "false"] {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db_migration_test::sqr105_cached_repository_does_not_lend_a_replaced_pool",
                "--nocapture",
            ])
            .env("SQR105_UPGRADE_CHILD", mode)
            .output()
            .unwrap();
        assert!(
            child.status.success()
                && String::from_utf8_lossy(&child.stdout)
                    .contains(&format!("completed replacement {mode}")),
            "{child:?}"
        );
    }
}
async fn guarded_capture_creation() {
    use libra::storage::capture_origin as origin;
    let tmp = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(3);
    for competing in [false, true] {
        let storage = tmp.path().join(format!("{competing}/.libra"));
        let path = storage.join("private/capture.db");
        std::fs::create_dir_all(storage.join("private")).unwrap();
        origin::install_admission_guard(&path, origin::OpenLane::Ordinary, false, false, true)
            .unwrap();
        for busy in [Duration::from_millis(i32::MAX as u64 + 1), Duration::MAX] {
            let error = store::open(&storage, busy).await.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(
                std::fs::read_dir(storage.join("private")).unwrap().count(),
                0
            );
            assert!(!origin::commit_blocked(&path));
        }
        if competing {
            std::fs::write(&path, b"competing").unwrap();
            assert!(store::open(&storage, timeout).await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"competing");
        } else {
            let c = store::open(&storage, timeout).await.unwrap();
            c.close().await.unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() > 0);
            let independent = Database::connect(format!("sqlite://{}?mode=ro", path.display()))
                .await
                .unwrap();
            assert!(
                db::connection_has_table(&independent, "agent_session")
                    .await
                    .unwrap()
            );
            assert_eq!(
                db::schema::current_schema_version_for_role(&independent, DatabaseRole::Capture)
                    .await
                    .unwrap(),
                Some(db::schema::CAPTURE_SCHEMA_VERSION)
            );
            independent.close().await.unwrap();
            origin::clear_admission_guards();
            let c = store::open_readonly(&storage, timeout).await.unwrap();
            let pool = c.get_sqlite_connection_pool();
            pool.acquire().await.unwrap().close().await.unwrap();
            c.execute_unprepared("SELECT * FROM agent_session")
                .await
                .unwrap();
            origin::install_admission_guard(&path, origin::OpenLane::Ordinary, false, false, true)
                .unwrap();
            assert!(pool.is_closed());
        }
        origin::clear_admission_guards();
    }
}

async fn closed_handle_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("libra.db");
    let replacement = tmp.path().join("replacement.db");
    for (file, value) in [(&path, 1), (&replacement, 2)] {
        db::create_database(file.to_str().unwrap())
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
        let conn = db::get_db_conn_instance_for_path(file).await.unwrap();
        conn.execute_unprepared(&format!("CREATE TABLE marker AS SELECT {value} AS n"))
            .await
            .unwrap();
        conn.close().await.unwrap();
        db::close_cached_db_conn_instance_for_path(file)
            .await
            .unwrap();
    }
    std::fs::rename(&replacement, &path).unwrap();
    let fresh = db::get_db_conn_instance_for_path(&path).await.unwrap();
    let value: i64 = sea_orm::sqlx::query_scalar("SELECT n FROM marker")
        .fetch_one(fresh.get_sqlite_connection_pool())
        .await
        .unwrap();
    assert_eq!(value, 2);
    fresh.close().await.unwrap();
    db::close_cached_db_conn_instance_for_path(&path)
        .await
        .unwrap();
}

async fn replacement_case() {
    let dir = tempfile::tempdir().expect("temp");
    let database = dir.path().join("libra.db");
    db::create_database(database.to_str().expect("utf8"))
        .await
        .expect("create");
    libra::storage::capture_origin::install_admission_guard(
        &database,
        libra::storage::capture_origin::OpenLane::Ordinary,
        false,
        false,
        true,
    )
    .expect("guard");
    let conn = db::get_db_conn_instance_for_path(&database)
        .await
        .expect("first open");
    conn.execute_unprepared("CREATE TABLE business_delta(id INTEGER PRIMARY KEY, n INTEGER);")
        .await
        .expect("table");
    libra::storage::capture_origin::remember_pool_identity(&database).expect("identity");
    let retained = conn.clone();
    let replacement = dir.path().join("replacement.db");
    let other = db::create_database(replacement.to_str().expect("utf8"))
        .await
        .expect("replacement");
    other
        .execute_unprepared("CREATE TABLE business_delta(id INTEGER PRIMARY KEY, n INTEGER);")
        .await
        .unwrap();
    other.close().await.unwrap();
    db::close_cached_db_conn_instance_for_path(&replacement)
        .await
        .expect("close replacement");
    let original = dir.path().join("original.db");
    std::fs::hard_link(&database, &original).unwrap();
    #[cfg(not(unix))]
    {
        conn.clone().close().await.unwrap();
        std::fs::rename(&replacement, &database).unwrap();
    }
    #[cfg(unix)]
    assert!(
        std::process::Command::new("/usr/bin/python3")
            .args(["-c", "import os,sys;os.replace(sys.argv[1],sys.argv[2])"])
            .arg(&replacement)
            .arg(&database)
            .status()
            .unwrap()
            .success()
    );
    let again = db::get_db_conn_instance_for_path(&database).await;
    assert!(again.is_err(), "a replaced file must not lend the old pool");
    assert_eq!(libra::storage::capture_origin::old_pool_lends(&database), 0);
    assert!(libra::storage::capture_origin::blocked_attempts(&database) > 0);
    libra::storage::capture_origin::revoke_for_commit(&database).await;
    let error = db::write_transaction(&retained, |txn| {
        Box::pin(async move {
            txn.execute_unprepared("INSERT INTO business_delta(n) VALUES (1)")
                .await
                .map_err(|err| err.to_string())?;
            Ok::<_, String>(())
        })
    })
    .await;
    assert!(error.is_err(), "retained clone must not commit");
    libra::storage::capture_origin::clear_admission_guards();
    let fresh = db::open_database_readonly_without_migrations(&database)
        .await
        .expect("reopen");
    let count: i64 = fresh
        .query_one_raw(Statement::from_string(
            fresh.get_database_backend(),
            "SELECT COUNT(*) FROM business_delta".to_string(),
        ))
        .await
        .expect("count")
        .expect("row")
        .try_get_by_index(0)
        .expect("value");
    assert_eq!(count, 0, "the replacement database has no business row");
    let original = db::open_database_readonly_without_migrations(&original)
        .await
        .unwrap();
    let n: i64 = sea_orm::sqlx::query_scalar("SELECT COUNT(*) FROM business_delta")
        .fetch_one(original.get_sqlite_connection_pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
    drop(retained);
    drop(conn);
    db::reset_db_conn_instance_for_path(&database).await;
    libra::storage::capture_origin::clear_admission_guards();
}

#[cfg(feature = "test-bridge-hooks")]
#[cfg(unix)]
#[test]
fn sqr104_storage_suite_recomputes_bridge_sequences_and_refuses_rollback() {
    use libra::storage::capture_witness as w;
    async fn paired_fixture(storage: &std::path::Path) {
        let path = storage.join("private/capture.db");
        let raw = sea_orm::Database::connect(format!("sqlite://{}?mode=ro", path.display()))
            .await
            .unwrap();
        assert_eq!(
            db::connection_storage_root(&raw)
                .await
                .unwrap()
                .canonicalize()
                .unwrap(),
            storage.canonicalize().unwrap()
        );
        if w::controlled_capture_requested() {
            assert!(!libra::storage::capture_origin::admission_guards_active());
            let err = db::open_paired_repository(&raw).await.unwrap_err();
            assert_eq!(err.to_string(), "controlled peer requires checked checkout");
            use libra::storage::SqliteCaptureStore;
            let dest = storage.join("absent/capture.db");
            let before = std::fs::read(&path).unwrap();
            for result in [
                SqliteCaptureStore::create(&dest).await,
                SqliteCaptureStore::open_read_write(&path).await,
                SqliteCaptureStore::open_read_only(&path).await,
            ] {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("controlled capture requires checked checkout")
                );
            }
            assert!(!dest.parent().unwrap().exists());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        } else {
            let peer = db::open_paired_repository(&raw).await.unwrap();
            let value: String =
                sea_orm::sqlx::query_scalar("SELECT value FROM config_kv WHERE key='probe'")
                    .fetch_one(peer.get_sqlite_connection_pool())
                    .await
                    .unwrap();
            assert_eq!(value, "ordinary");
            peer.close().await.unwrap();
        }
        raw.close().await.unwrap();
    }
    if let Ok(mode) = std::env::var("SQR104_READER_CHILD") {
        use libra::storage::capture_origin as origin;
        let handle = PathBuf::from(std::env::var_os("LIBRA_CAPTURE_WITNESS_HANDLE").unwrap());
        let storage = handle.parent().unwrap().join("repo/.libra");
        let timeout = Duration::from_secs(5);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert!(w::controlled_capture_requested());
                paired_fixture(&storage).await;
                let repo = storage.join("libra.db");
                origin::install_admission_guard(
                    &repo,
                    origin::OpenLane::Controlled,
                    false,
                    false,
                    true,
                )
                .unwrap();
                let reader = store::open_readonly_controlled(&storage, timeout)
                    .await
                    .unwrap();
                let peer = db::open_paired_repository_with_auth(&reader).await.unwrap();
                let reader2 = store::open_readonly_controlled(&storage, timeout)
                    .await
                    .unwrap();
                let peer2 = db::controlled_repository(&reader2, &repo, true)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                for pool in [&reader, &peer, &reader2, &peer2] {
                    drop(pool.try_acquire_checked().unwrap().unwrap());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                // No yield until the first synchronous check on both physical roles.
                if mode == "expire" {
                    let until = std::fs::read_to_string(&handle)
                        .unwrap()
                        .lines()
                        .nth(6)
                        .unwrap()
                        .parse::<u64>()
                        .unwrap();
                    while std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs()
                        < until
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                } else {
                    assert!(
                        std::process::Command::new("unlink")
                            .arg(&handle)
                            .status()
                            .unwrap()
                            .success()
                    );
                }
                for pool in [&reader, &peer] {
                    assert!(pool.try_acquire_checked().is_err());
                }
                for pool in [&reader2, &peer2, &reader, &peer] {
                    assert!(pool.acquire_checked().await.is_err());
                    assert!(pool.try_acquire_checked().is_err());
                }
            });
        println!("checked retained {mode}");
        return;
    }
    if let Some(handle) = std::env::var_os("LIBRA_CAPTURE_WITNESS_HANDLE") {
        let handle = std::fs::read_to_string(handle).unwrap();
        let op = handle.lines().nth(4).unwrap();
        let repo = std::env::current_dir().unwrap().join("repo");
        let storage = repo.join(".libra");
        let timeout = Duration::from_secs(10);
        async fn execute_epoch(op: &str, repo: PathBuf, storage: PathBuf, timeout: Duration) {
            match op {
                "init" => {
                    std::fs::create_dir_all(&storage).unwrap();
                    let conn = Database::connect(format!(
                        "sqlite://{}?mode=rwc",
                        storage.join("libra.db").display()
                    ))
                    .await
                    .unwrap();
                    conn.execute_unprepared(db::schema::CAPTURE_DATABASE_SQL)
                        .await
                        .unwrap();
                    conn.execute_unprepared(r#"CREATE TABLE config (id INTEGER PRIMARY KEY AUTOINCREMENT,`configuration` TEXT,`name` TEXT,`key` TEXT,`value` TEXT);
CREATE TABLE config_kv (id INTEGER PRIMARY KEY AUTOINCREMENT,`key` TEXT,`value` TEXT,`encrypted` TEXT);
CREATE TABLE reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`name` TEXT,`kind` TEXT,`commit` TEXT,`remote` TEXT,`worktree_id` TEXT);
CREATE TABLE reflog (id INTEGER PRIMARY KEY AUTOINCREMENT,`ref_name` TEXT,`old_oid` TEXT,`new_oid` TEXT,`committer_name` TEXT,`committer_email` TEXT,`timestamp` TEXT,`action` TEXT,`message` TEXT,`worktree_id` TEXT);
CREATE TABLE worktree_intent_journal (id INTEGER PRIMARY KEY AUTOINCREMENT,`op` TEXT,`worktree_id` TEXT,`payload` TEXT,`stage` TEXT,`created_at` TEXT);
CREATE TABLE namespace_reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`namespace` TEXT,`refname` TEXT,`target_oid` TEXT);
CREATE TABLE agent_mcp_link (link_id INTEGER PRIMARY KEY AUTOINCREMENT,`bridge_session_id` TEXT,`source_type` TEXT,`source_id` TEXT,`target_type` TEXT,`target_id` TEXT,`created_at` TEXT);
CREATE TABLE object_index (id INTEGER PRIMARY KEY AUTOINCREMENT,`o_id` TEXT,`o_type` TEXT,`o_size` TEXT,`repo_id` TEXT,`created_at` TEXT,`is_synced` TEXT);
CREATE TABLE symbolic_reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`name` TEXT,`target` TEXT,`worktree_id` TEXT);
CREATE TABLE pseudo_reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`name` TEXT,`target_oid` TEXT,`worktree_id` TEXT);
CREATE TABLE metadata_kv (id INTEGER PRIMARY KEY AUTOINCREMENT,`scope` TEXT,`target` TEXT,`key` TEXT,`value` TEXT,`value_type` TEXT,`created_at` TEXT,`updated_at` TEXT);
CREATE TABLE notes (id INTEGER PRIMARY KEY AUTOINCREMENT,`notes_ref` TEXT,`object` TEXT,`blob` TEXT);
CREATE TABLE object_obliteration (id INTEGER PRIMARY KEY AUTOINCREMENT,`oid` TEXT,`hash_kind` TEXT,`state` TEXT,`reason` TEXT,`actor` TEXT,`approval_source` TEXT,`requested_at` TEXT,`tombstone_written_at` TEXT,`payload_deleted_at` TEXT,`updated_at` TEXT);
CREATE TABLE revision_ordinal (id INTEGER PRIMARY KEY AUTOINCREMENT,`ref_name` TEXT,`ordinal` TEXT,`oid` TEXT);
CREATE TABLE working_dirty (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`path` TEXT,`kind` TEXT,`source` TEXT,`marked_at` TEXT,`verified_at` TEXT);
CREATE TABLE layer (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`name` TEXT,`source` TEXT,`priority` TEXT,`enabled` TEXT,`created_at` TEXT,`updated_at` TEXT);
CREATE TABLE layer_path (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`layer_name` TEXT,`path` TEXT,`content_hash` TEXT,`materialized_at` TEXT);
CREATE TABLE sparse_view (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`pattern` TEXT,`ordinal` TEXT);"#).await.unwrap();
                    conn.execute_unprepared("INSERT INTO reference(kind) VALUES('Head');INSERT INTO schema_versions VALUES(2026070801,'worktree_isolation','fixture'),(2026072302,'working_dirty_worktree_scope','fixture'),(2026072303,'layer_worktree_scope','fixture'),(2026072304,'sparse_view_worktree_scope','fixture'),(2026072403,'worktree_migrate_intent','fixture'),(2026082401,'agent_bridge_link_relations','fixture'),(2026050301,'automation_log','fixture'),(2026061401,'notes','fixture'),(2026070201,'metadata_kv','fixture'),(2026070202,'working_dirty','fixture'),(2026070301,'revision_ordinal','fixture'),(2026070501,'layer','fixture'),(2026070601,'object_obliteration','fixture'),(2026070701,'sparse_view','fixture'),(2026072402,'worktree_lifecycle_journal','fixture'),(2026081801,'agent_bridge_capture','fixture'),(2026090601,'legacy_config_table','fixture'),(2026120101,'symbolic_reference','fixture'),(2026120102,'namespace_reference','fixture'),(2026120201,'agent_mcp_store','fixture'),(2026120601,'pseudo_reference','fixture');").await.unwrap();
                    conn.execute_unprepared("INSERT INTO sqlite_sequence VALUES ('agent_bridge_event',7),('agent_bridge_link',3);INSERT INTO agent_session(session_id,provider_session_id,agent_kind,state,working_dir,started_at,last_event_at) VALUES ('s','p','codex','active','.',1,1)").await.unwrap();
                    conn.execute_unprepared("UPDATE agent_session SET rowid=-7;INSERT INTO agent_session(rowid,session_id,provider_session_id,agent_kind,state,working_dir,started_at,last_event_at) VALUES(0,'z','pz','codex','active','.',1,1),(77,'g','pg','codex','active','.',1,1)").await.unwrap();
                    conn.close().await.unwrap();
                    w::observe_repository_initialized(&repo).unwrap();
                }
                "write-r" => {
                    let conn = Database::connect(format!(
                        "sqlite://{}?mode=rw",
                        storage.join("libra.db").display()
                    ))
                    .await
                    .unwrap();
                    conn.execute_unprepared("BEGIN IMMEDIATE;
 INSERT INTO agent_bridge_session(bridge_session_id,source,repository_id,session_state,created_at,updated_at) VALUES('temporary','deepseek-harness','repo-104','open',1,1);
 INSERT INTO agent_bridge_event(bridge_session_id,event_seq,event_type,payload_sha256,payload,created_at) VALUES('temporary',1,'test','digest','{}',1);
 DELETE FROM agent_bridge_event WHERE bridge_session_id='temporary';
 DELETE FROM agent_bridge_session WHERE bridge_session_id='temporary';
 COMMIT;").await.unwrap();
                    conn.close().await.unwrap();
                    w::observe_capture_phase(&repo, &storage, "write-r").unwrap();
                }
                "split" => {
                    use libra::storage::capture_origin as origin;
                    origin::install_admission_guard(
                        &storage.join("libra.db"),
                        origin::OpenLane::Controlled,
                        false,
                        false,
                        true,
                    )
                    .unwrap();
                    if let Ok(point) = std::fs::read_to_string("interrupt") {
                        store::INTERRUPT_COPY
                            .store(point.parse().unwrap(), std::sync::atomic::Ordering::Relaxed);
                    }
                    assert!(store::open(&storage, timeout).await.is_err());
                    store::open_controlled(&storage, timeout)
                        .await
                        .unwrap()
                        .close()
                        .await
                        .unwrap();
                }
                "write-a" => {
                    assert!(store::open_readonly(&storage, timeout).await.is_err());
                    assert!(
                        store::open_existing_writer(&storage, timeout)
                            .await
                            .is_err()
                    );
                    let conn = store::open_existing_writer_controlled(&storage, timeout)
                        .await
                        .unwrap();
                    use libra::storage::capture_origin as origin;
                    let path = storage.join("private/capture.db");
                    let repo_db = storage.join("libra.db");
                    origin::install_admission_guard(
                        &repo_db,
                        origin::OpenLane::Controlled,
                        false,
                        false,
                        true,
                    )
                    .unwrap();
                    let auth = w::WitnessAuthorization::capture(&path).unwrap();
                    let peer = db::open_paired_repository_with_auth(&conn).await.unwrap();
                    assert!(
                        peer.query_one_checked(
                            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='config_kv'"
                        )
                        .await
                        .unwrap()
                        .is_some()
                    );
                    assert!(
                        peer.execute_checked(
                            "INSERT INTO config_kv(key,value) VALUES ('forbidden','1')"
                        )
                        .await
                        .is_err()
                    );
                    assert!(auth.repository(false).is_err());
                    let options = db::PoolSettings::existing(path.clone(), true, timeout);
                    assert!(
                        db::configure_sqlite_pool(
                            options,
                            &path,
                            DatabaseRole::Capture,
                            true,
                            origin::OpenLane::Controlled,
                            Some(auth.clone())
                        )
                        .is_err()
                    );
                    assert_eq!(
                        origin::old_pool_lends(&repo_db) + origin::bypass_accepts(&repo_db),
                        0
                    );
                    peer.close().await.unwrap();
                    let rollback = std::env::current_dir().unwrap().join("rollback").exists();
                    let mut txn = conn.begin_immediate_checked().await.unwrap();
                    let sql = if rollback {
                        "UPDATE sqlite_sequence SET seq=1 WHERE name='agent_bridge_event'"
                    } else {
                        "INSERT INTO agent_session(session_id,provider_session_id,agent_kind,state,working_dir,started_at,last_event_at) VALUES('new','new-provider','codex','active','.',1,1);
 INSERT INTO agent_import_tombstone(tombstone_id,agent_kind,provider_session_id,erased_session_id,erased_at) VALUES('tomb','codex','erased-provider','erased',2)"
                    };
                    sea_orm::sqlx::Executor::execute(&mut *txn, sql)
                        .await
                        .unwrap();
                    txn.commit().await.unwrap();
                    assert_eq!(
                        origin::old_pool_lends(&path) + origin::bypass_accepts(&path),
                        0
                    );
                    origin::revoke_for_commit(&repo_db).await;
                    assert!(db::open_paired_repository_with_auth(&conn).await.is_err());
                    origin::revoke_for_commit(&path).await;
                    assert!(
                        db::open_physical_connection_with_auth(
                            &path,
                            origin::OpenLane::Controlled,
                            Some(auth)
                        )
                        .await
                        .is_err()
                    );
                    conn.close().await.unwrap();
                    assert!(libra::storage::capture_origin::connection_witness_calls() > 0);
                    w::observe_capture_phase(&repo, &storage, "write-a").unwrap();
                }
                _ => panic!("unexpected operation"),
            }
        }
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(execute_epoch(op, repo, storage, timeout));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("ledger");
    let operations = ["init", "write-r", "split", "write-a"];
    let mut spec = sqr_capture_witness::witness_request(tmp.path(), "repo", &operations);
    let command = vec![
        std::env::current_exe().unwrap().display().to_string(),
        "--exact".to_string(),
        "db_migration_test::sqr104_storage_suite_recomputes_bridge_sequences_and_refuses_rollback"
            .to_string(),
        "--nocapture".to_string(),
    ];
    for mode in ["expire", "revoke"] {
        use std::{
            io::{BufRead, BufReader},
            os::unix::net::UnixListener,
        };
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let base = temp.path();
        let storage = base.join("repo/.libra");
        std::fs::create_dir_all(storage.join("private")).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async{
            assert!(!w::controlled_capture_requested());
            let repo=Database::connect(format!("sqlite://{}?mode=rwc",storage.join("libra.db").display())).await.unwrap();
            repo.execute_unprepared("CREATE TABLE config_kv(key TEXT,value TEXT);INSERT INTO config_kv VALUES('probe','ordinary')").await.unwrap();
            repo.close().await.unwrap();
            drop(libra::storage::SqliteCaptureStore::create(storage.join("private/capture.db")).await.unwrap());
            paired_fixture(&storage).await;
        });
        let handle = base.join("handle");
        let socket = base.join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let until = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + if mode == "expire" { 3 } else { 60 };
        writeln!(
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&handle)
                .unwrap(),
            "v1\nid\ntoken\n{}\nwrite-a\nstamp\n{until}",
            socket.display()
        )
        .unwrap();
        struct Server(
            Option<std::sync::mpsc::Sender<()>>,
            Option<std::thread::JoinHandle<()>>,
        );
        impl Drop for Server {
            fn drop(&mut self) {
                if let Some(stop) = self.0.take() {
                    let _ = stop.send(());
                }
                if let Some(worker) = self.1.take() {
                    let _ = worker.join();
                }
            }
        }
        let start = |listener: UnixListener| {
            let (stop, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                while matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    if let Ok((mut stream, _)) = listener.accept() {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        if BufReader::new(&stream)
                            .read_line(&mut String::new())
                            .is_ok()
                        {
                            let _ = writeln!(stream, "{{\"ok\":true}}");
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            });
            Server(Some(stop), Some(worker))
        };
        let mut disconnected = start(listener.try_clone().unwrap());
        drop(disconnected.0.take());
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while !disconnected.1.as_ref().unwrap().is_finished() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        disconnected.1.take().unwrap().join().unwrap();
        let _server = start(listener);
        let mut stdout = tempfile::tempfile().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(&command[1..])
            .env("LIBRA_CAPTURE_WITNESS_HANDLE", handle)
            .env("LIBRA_TEST", "1")
            .env("SQR104_READER_CHILD", mode)
            .stdout(stdout.try_clone().unwrap())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("reader failed or timed out: {result:?}")
                }
            }
        };
        std::io::Seek::rewind(&mut stdout).unwrap();
        let output = std::io::read_to_string(stdout).unwrap();
        assert!(
            status.success() && output.contains(&format!("checked retained {mode}")),
            "{status} {output}"
        );
    }
    for op in operations {
        spec.commands.insert(op.into(), command.clone());
    }
    let init = vec![
        env!("CARGO_BIN_EXE_libra").to_string(),
        "init".into(),
        "--vault".into(),
        "false".into(),
        tmp.path().join("repo").display().to_string(),
    ];
    spec.commands.insert("init".into(), init);
    let env = vec![
        ("LIBRA_STORAGE_BACKEND".into(), "sqlite".into()),
        ("LIBRA_NO_AUTO_MAINTENANCE".into(), "1".into()),
        (
            "LIBRA_CONFIG_GLOBAL_DB".into(),
            tmp.path().join("global.db").display().to_string(),
        ),
        (
            "LIBRA_CONFIG_SYSTEM_DB".into(),
            tmp.path().join("system.db").display().to_string(),
        ),
    ];
    let id = sqr_capture_witness::begin(&dir, &spec)
        .unwrap()
        .registration_id;
    std::fs::create_dir(tmp.path().join("repo")).unwrap();
    use std::{io::Write, os::unix::fs::OpenOptionsExt};

    use sha2::{Digest, Sha256};
    let scope = hex::encode(Sha256::digest(b"repo-104\ncopy-104"));
    for role in ["repository", "capture"] {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{scope}.{role}.watermark")))
            .unwrap()
            .write_all(b"0")
            .unwrap();
    }
    for op in operations {
        eprintln!("witnessing {op}");
        let generation = sqr_capture_witness::serve_run(
            &dir,
            &id,
            op,
            &spec.commands[op],
            &env,
            Some(tmp.path()),
        )
        .unwrap();
        assert_eq!(
            generation.digest,
            sqr_capture_witness::oracle(&tmp.path().join("repo"))
        );
    }
    let frozen = sqr_capture_witness::freeze(&dir, &id).unwrap();
    assert_eq!(
        (frozen.bridge_event_seq, frozen.bridge_link_seq),
        (Some(1), Some(0))
    );
    assert!(frozen.key_diff_empty);
    assert_eq!(w::accepts_while_invalid(&dir, &id).unwrap(), 0);
    assert_eq!(sqr_capture_witness::end(&dir, &id).unwrap().state, "ended");
    let storage = tmp.path().join("repo/.libra");
    let before = w::external_witness_calls();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let conn = store::open(&storage, Duration::from_secs(5)).await.unwrap();
            conn.execute_unprepared("UPDATE sqlite_sequence SET seq=seq+1")
                .await
                .unwrap();
            conn.close().await.unwrap();
        });
    assert_eq!(w::external_witness_calls(), before);
    for point in 1..=3 {
        let interrupted = tempfile::tempdir().unwrap();
        let root = interrupted.path();
        let ledger = root.join("ledger");
        let mut spec = sqr_capture_witness::witness_request(root, "repo", &["init", "split"]);
        for op in ["init", "split"] {
            spec.commands.insert(op.into(), command.clone());
        }
        let id = sqr_capture_witness::begin(&ledger, &spec)
            .unwrap()
            .registration_id;
        for role in ["repository", "capture"] {
            let name = format!("{scope}.{role}.watermark");
            std::fs::copy(dir.join(&name), ledger.join(name)).unwrap();
        }
        sqr_capture_witness::serve_run(&ledger, &id, "init", &command, &[], Some(root)).unwrap();
        std::fs::write(root.join("interrupt"), point.to_string()).unwrap();
        assert!(
            sqr_capture_witness::serve_run(&ledger, &id, "split", &command, &[], Some(root))
                .is_err()
        );
        assert!(std::process::Command::new("/usr/bin/python3").args(["-c","import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); assert all(c.execute('select count(*) from '+t).fetchone()==(0,) for t in ['agent_session','sqlite_sequence','capture_catalog_copy_receipt']); r=sqlite3.connect(sys.argv[2]); assert r.execute('select count(*) from agent_session').fetchone()==(3,); assert sorted(r.execute('select seq from sqlite_sequence where name like \\\'agent_bridge_%\\\'').fetchall())==[(3,),(7,)]"]).arg(root.join("repo/.libra/private/capture.db")).arg(root.join("repo/.libra/libra.db")).status().unwrap().success());
    }
    let other = tempfile::tempdir().unwrap();
    let ledger = other.path().join("ledger");
    let mut request = sqr_capture_witness::witness_request(other.path(), "repo", &operations);
    request.commands = spec.commands;
    request.commands.insert("init".into(), command.clone());
    let id = sqr_capture_witness::begin(&ledger, &request)
        .unwrap()
        .registration_id;
    for role in ["repository", "capture"] {
        let name = format!("{scope}.{role}.watermark");
        std::fs::copy(dir.join(&name), ledger.join(name)).unwrap();
    }
    for op in ["init", "split"] {
        sqr_capture_witness::serve_run(&ledger, &id, op, &command, &[], Some(other.path()))
            .unwrap();
    }
    std::fs::write(other.path().join("rollback"), []).unwrap();
    let rejected =
        sqr_capture_witness::serve_run(&ledger, &id, "write-a", &command, &[], Some(other.path()))
            .unwrap_err();
    assert!(rejected.contains("sequence regression"), "{rejected}");
    assert_eq!(w::completed_generation_count(&ledger, &id).unwrap(), 2);
}
