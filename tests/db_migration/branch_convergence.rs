//! Convergence of the independently shipped operation-v2 and #472 branches.

use std::sync::Arc;

use libra::internal::db;
use sea_orm::ConnectionTrait;
use tokio::sync::Barrier;

use super::{MigrationRunner, all_builtin_runner, builtin_migrations, column_exists, table_exists};

#[path = "branch_convergence/fixtures.rs"]
mod fixtures;
use fixtures::{
    AI_TASK_RUN_BASE_COMMIT_REF, BOUNDARY_CLAIM_COLUMNS, CHANGE_AI_LINK,
    CHANGE_IDENTITY_PREFIX_INDEX_REPAIR, CONFIG_REPAIR, CONVERGENCE, MEMORY_CORE,
    MEMORY_PATH_SEARCH, OPERATION_V2, branch_database, operation_rows_without_boundary_columns,
    receipts, rows, snapshot,
};

#[test]
fn combined_registry_keeps_both_original_migrations_and_adds_a_forward_barrier() {
    let migrations = builtin_migrations();
    assert_eq!(migrations.len(), 80);
    let tail: Vec<_> = migrations
        .iter()
        .filter(|migration| migration.version >= OPERATION_V2)
        .map(|migration| (migration.version, migration.name))
        .collect();
    assert_eq!(
        tail,
        vec![
            (OPERATION_V2, "operation_v2"),
            (CONFIG_REPAIR, "legacy_config_table"),
            (CONVERGENCE, "operation_v2_branch_convergence"),
            (CHANGE_AI_LINK, "change_ai_link"),
            (
                CHANGE_IDENTITY_PREFIX_INDEX_REPAIR,
                "change_identity_prefix_index_repair"
            ),
            (2026091801, "operation_v1_retirement"),
            (2026091802, "operation_v2_dedup_index"),
            (BOUNDARY_CLAIM_COLUMNS, "operation_boundary_claim_columns"),
            (AI_TASK_RUN_BASE_COMMIT_REF, "ai_task_run_base_commit_ref"),
            (MEMORY_CORE, "memory_core"),
            (MEMORY_PATH_SEARCH, "memory_path_search"),
            (2026101901, "agent_kind_grok"),
            (2026101902, "worktree_layout_capability"),
            (2026102201, "agent_session_commit"),
            (2026103001, "agent_kind_hermes"),
            (2026103101, "agent_kind_pi"),
            (2026111702, "symbolic_ref"),
            (2026120101, "symbolic_reference"),
            (2026120102, "namespace_reference"),
            (2026120201, "agent_mcp_store"),
            (2026120301, "symbolic_reference_canonical"),
            (2026120302, "symbolic_reference_triggers"),
            (2026120601, "pseudo_reference"),
        ]
    );
    let commit = migrations
        .iter()
        .find(|migration| migration.version == 2026102201)
        .expect("session commit migration");
    assert!(commit.down.is_none(), "CX-11 stays forward-only");
    let ns = migrations
        .iter()
        .find(|migration| migration.version == 2026120102)
        .expect("namespace_reference migration");
    assert!(ns.down.is_none(), "I1048-05 stays forward-only");
    assert_eq!(migrations.last().unwrap().version, 2026120601);
    assert!(migrations.last().unwrap().down.is_some());
}

#[tokio::test]
async fn change_identity_prefix_index_repair_replays_after_old_receipt() {
    // Given a database that shipped with 0802 before its prefix index was
    // added to the immutable migration body.
    let (_dir, _path, conn) = branch_database(CONFIG_REPAIR).await;
    let mut shipped_runner = MigrationRunner::new();
    shipped_runner
        .extend(
            builtin_migrations()
                .into_iter()
                .filter(|migration| migration.version <= CHANGE_AI_LINK),
        )
        .unwrap();
    assert_eq!(
        shipped_runner.run_pending(&conn).await.unwrap(),
        vec![CONVERGENCE, CHANGE_AI_LINK]
    );
    conn.execute_unprepared("DROP INDEX idx_change_identity_v2_repo_change")
        .await
        .unwrap();

    // When the current binary opens the already-receipted database.
    let runner = super::all_builtin_runner().unwrap();
    assert_eq!(
        runner.run_pending(&conn).await.unwrap(),
        vec![
            CHANGE_IDENTITY_PREFIX_INDEX_REPAIR,
            2026091801,
            2026091802,
            BOUNDARY_CLAIM_COLUMNS,
            AI_TASK_RUN_BASE_COMMIT_REF,
            MEMORY_CORE,
            MEMORY_PATH_SEARCH,
            2026101901,
            2026101902,
            2026102201,
            2026103001,
            2026103101,
            2026111702,
            2026120101,
            2026120102,
            2026120201,
            2026120301,
            2026120302,
            2026120601,
        ]
    );

    // Then the repair is durable and subsequent opens are no-ops.
    let index_count = conn
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = \
             'idx_change_identity_v2_repo_change'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap();
    assert_eq!(index_count, 1);
    assert!(runner.run_pending(&conn).await.unwrap().is_empty());
}

#[tokio::test]
async fn config_branch_ordinary_open_catches_up_operations_without_rewriting_receipts() {
    // Given the actual #472 branch shape: 58 receipts, max0601, populated v1.
    let (_dir, path, conn) = branch_database(CONFIG_REPAIR).await;
    let before = receipts(&conn).await;
    assert_eq!(before.len(), 58);
    assert_eq!(before.last().unwrap().0, CONFIG_REPAIR);
    assert!(!before.iter().any(|row| row.0 == OPERATION_V2));
    assert!(column_exists(&conn, "operation", "view_id").await);
    let config = rows(&conn, "config").await;
    let modern = rows(&conn, "config_kv").await;
    conn.close().await.unwrap();

    // When an ordinary production open sees the higher compatibility barrier.
    let conn = db::establish_connection(path.to_str().unwrap())
        .await
        .unwrap();

    // Then v2 starts empty and the final runtime schema has retired the
    // temporary legacy namespace.
    assert!(column_exists(&conn, "operation", "format_version").await);
    assert!(table_exists(&conn, "operation_head").await);
    for table in [
        "legacy_operation",
        "legacy_operation_parent",
        "legacy_operation_view",
        "legacy_operation_view_ref",
        "legacy_operation_view_workspace",
    ] {
        assert!(!table_exists(&conn, table).await);
    }
    assert!(rows(&conn, "operation").await.is_empty());
    assert_eq!(rows(&conn, "config").await, config);
    assert_eq!(rows(&conn, "config_kv").await, modern);
    let after = receipts(&conn).await;
    assert_eq!(after.len(), 80);
    for (version, name) in [
        (OPERATION_V2, "operation_v2"),
        (CONVERGENCE, "operation_v2_branch_convergence"),
        (CHANGE_AI_LINK, "change_ai_link"),
        (
            CHANGE_IDENTITY_PREFIX_INDEX_REPAIR,
            "change_identity_prefix_index_repair",
        ),
        (2026091801, "operation_v1_retirement"),
        (2026091802, "operation_v2_dedup_index"),
        (BOUNDARY_CLAIM_COLUMNS, "operation_boundary_claim_columns"),
        (AI_TASK_RUN_BASE_COMMIT_REF, "ai_task_run_base_commit_ref"),
        (MEMORY_CORE, "memory_core"),
        (MEMORY_PATH_SEARCH, "memory_path_search"),
        (2026101901, "agent_kind_grok"),
        (2026101902, "worktree_layout_capability"),
        (2026102201, "agent_session_commit"),
        (2026103001, "agent_kind_hermes"),
        (2026103101, "agent_kind_pi"),
        (2026111702, "symbolic_ref"),
        (2026120101, "symbolic_reference"),
        (2026120102, "namespace_reference"),
        (2026120201, "agent_mcp_store"),
        (2026120301, "symbolic_reference_canonical"),
        (2026120302, "symbolic_reference_triggers"),
        (2026120601, "pseudo_reference"),
    ] {
        assert_eq!(after.iter().find(|row| row.0 == version).unwrap().1, name);
    }
    for receipt in &before {
        assert!(
            after.contains(receipt),
            "changed original receipt {receipt:?}"
        );
    }
    assert_eq!(after.last().unwrap().0, 2026120601);
    let unchanged = snapshot(&conn).await;
    conn.close().await.unwrap();
    let reopened = db::establish_connection(path.to_str().unwrap())
        .await
        .unwrap();
    assert!(
        db::upgrade_database_schema(&path)
            .await
            .unwrap()
            .applied_versions
            .is_empty()
    );
    assert_eq!(snapshot(&reopened).await, unchanged);
}

#[tokio::test]
async fn operation_v2_branch_keeps_modern_rows_without_recopying() {
    // Given the remote branch already copied legacy rows and recorded 0101.
    let (_dir, path, conn) = branch_database(OPERATION_V2).await;
    conn.execute_unprepared(
        "INSERT INTO operation (op_id,repo_id,kind,status,scope_kind,pre_view_oid,post_view_oid,start_ts) \
         VALUES ('v2-op','repo','command','succeeded','main','pre','post',20); \
         INSERT INTO operation_head VALUES ('repo','main','v2-op',7); \
         INSERT INTO operation_journal (journal_id,op_id,phase,owner,updated_at) \
         VALUES ('journal','v2-op','completed','fixture',21); \
         CREATE TRIGGER forbid_legacy_recopy BEFORE INSERT ON legacy_operation \
         BEGIN SELECT RAISE(ABORT,'legacy rows must not be recopied'); END;"
    ).await.unwrap();
    let before = receipts(&conn).await;
    let modern = operation_rows_without_boundary_columns(&conn).await;
    let heads = rows(&conn, "operation_head").await;
    let journals = rows(&conn, "operation_journal").await;

    // When config repair and the convergence barrier are applied.
    let report = db::upgrade_database_schema(&path).await.unwrap();

    // Then both histories and the original 0101 claim survive unchanged.
    assert_eq!(
        report.applied_versions,
        vec![
            CONFIG_REPAIR,
            CONVERGENCE,
            CHANGE_AI_LINK,
            CHANGE_IDENTITY_PREFIX_INDEX_REPAIR,
            2026091801,
            2026091802,
            BOUNDARY_CLAIM_COLUMNS,
            AI_TASK_RUN_BASE_COMMIT_REF,
            MEMORY_CORE,
            MEMORY_PATH_SEARCH,
            2026101901,
            2026101902,
            2026102201,
            2026103001,
            2026103101,
            2026111702,
            2026120101,
            2026120102,
            2026120201,
            2026120301,
            2026120302,
            2026120601,
        ]
    );
    assert_eq!(operation_rows_without_boundary_columns(&conn).await, modern);
    assert_eq!(rows(&conn, "operation_head").await, heads);
    assert_eq!(rows(&conn, "operation_journal").await, journals);
    for table in [
        "legacy_operation",
        "legacy_operation_parent",
        "legacy_operation_view",
        "legacy_operation_view_ref",
        "legacy_operation_view_workspace",
    ] {
        assert!(!table_exists(&conn, table).await);
    }
    let after = receipts(&conn).await;
    for receipt in before {
        assert!(after.contains(&receipt));
    }
}

#[tokio::test]
async fn catch_up_failure_rolls_back_schema_data_and_both_new_receipts() {
    // Given invalid v1 copy keys on the already repaired #472 branch.
    let (_dir, path, conn) = branch_database(CONFIG_REPAIR).await;
    conn.execute_unprepared("UPDATE operation SET repo_id = ''")
        .await
        .unwrap();
    let before = snapshot(&conn).await;

    // When ordinary open attempts the catch-up transaction.
    let error = db::establish_connection(path.to_str().unwrap())
        .await
        .expect_err("invalid v1 copy must refuse ordinary open");

    // Then neither claimed receipt nor staging/copy/drop work leaks out.
    assert!(error.to_string().contains("migration"), "{error}");
    assert_eq!(snapshot(&conn).await, before);
    assert!(
        !receipts(&conn)
            .await
            .iter()
            .any(|row| [OPERATION_V2, CONVERGENCE].contains(&row.0))
    );
}

#[tokio::test]
async fn convergence_barrier_refuses_rollback_below_the_old_binary_tip_atomically() {
    // Given a successfully converged repository with the legacy namespace
    // retired.
    let (_dir, path, conn) = branch_database(CONFIG_REPAIR).await;
    db::upgrade_database_schema(&path).await.unwrap();
    let before = snapshot(&conn).await;

    // When a downgrade would advertise compatibility with an old #472 binary.
    let mut runner = MigrationRunner::new();
    runner
        .extend(
            builtin_migrations()
                .into_iter()
                .filter(|migration| migration.version <= CONVERGENCE),
        )
        .unwrap();
    let error = runner.rollback_to(&conn, CONFIG_REPAIR).await.unwrap_err();

    // Then the forward-only fence refuses before any schema/data/receipt change.
    assert!(matches!(
        error,
        super::MigrationError::IrreversibleMigration {
            version: CONVERGENCE,
            ..
        }
    ));
    assert_eq!(snapshot(&conn).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_config_branch_upgraders_claim_the_copy_and_barrier_once() {
    // Given two callers that both observed max0601 before either claims 0801.
    let (_dir, path, setup) = branch_database(CONFIG_REPAIR).await;
    setup.close().await.unwrap();
    let url = format!("sqlite://{}", path.display());
    let left = super::connect_with_busy_timeout_secs(&url, 60).await;
    let right = super::connect_with_busy_timeout_secs(&url, 60).await;
    let rendezvous = Arc::new(Barrier::new(2));
    let other = Arc::clone(&rendezvous);
    let first = all_builtin_runner().unwrap();
    let second = all_builtin_runner().unwrap();

    // When both race through the runner's existing post-read synchronization seam.
    let (a, b) = tokio::join!(
        first.run_pending_with_post_read_gate(&left, || async {
            rendezvous.wait().await;
        }),
        second.run_pending_with_post_read_gate(&right, || async {
            other.wait().await;
        }),
    );

    // Then one barrier owner performs the catch-up; the loser does no copy DDL.
    // Each later version is claimed in its own transaction, so once the
    // barrier is past the two runners may split them (which one wins a claim
    // depends on scheduling): every version is applied exactly once, in some
    // partition between the two.
    let mut applied = a.unwrap();
    applied.extend(b.unwrap());
    applied.sort_unstable();
    assert_eq!(
        applied,
        vec![
            CONVERGENCE,
            CHANGE_AI_LINK,
            CHANGE_IDENTITY_PREFIX_INDEX_REPAIR,
            2026091801,
            2026091802,
            BOUNDARY_CLAIM_COLUMNS,
            AI_TASK_RUN_BASE_COMMIT_REF,
            MEMORY_CORE,
            MEMORY_PATH_SEARCH,
            2026101901,
            2026101902,
            2026102201,
            2026103001,
            2026103101,
            2026111702,
            2026120101,
            2026120102,
            2026120201,
            2026120301,
            2026120302,
            2026120601,
        ]
    );
    assert_eq!(receipts(&left).await.len(), 80);
}
