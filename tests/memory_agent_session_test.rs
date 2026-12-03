#![recursion_limit = "256"]

//! plan-20260926 DM-05: terminal `agent_session` adapter, horizon window,
//! checkpoint fingerprint, and stop/resume revocation reconciliation.
//!
//! All tests use isolated in-memory SQLite and/or isolated temporary Redb
//! repositories with zero process-global `cwd` or `env` mutation (no `#[serial]`).

use std::collections::BTreeMap;

use libra::internal::ai::memory::{
    Outcome, RawAgentCheckpoint, RawAgentSession, SourceKind, agent_session_fingerprint,
    derive_agent_session_episodes_from_raw, map_agent_session_outcome,
};

#[cfg(feature = "storage-sqlite")]
async fn setup_sqlite_session_db() -> sea_orm::DatabaseConnection {
    use sea_orm::{ConnectionTrait, Database};

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("connect sqlite memory");
    db.execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("pragma fk");
    db.execute_unprepared(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/sql/migrations/2026092901_memory_core.sql"
    )))
    .await
    .expect("migration 2026092901");
    db.execute_unprepared(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/sql/migrations/2026092902_memory_path_search.sql"
    )))
    .await
    .expect("migration 2026092902");
    // Capture tables matching `agent_session` + `agent_checkpoint` (nullable
    // `parent_commit`, `repo_id`, `sync_revision`). Omit CHECK on `state` here
    // only where unknown-state forward-compat is verified via a separate table
    // or insert; keep canonical columns exact.
    db.execute_unprepared(
        "CREATE TABLE agent_session (
            session_id TEXT PRIMARY KEY,
            agent_kind TEXT NOT NULL,
            provider_session_id TEXT NOT NULL,
            state TEXT NOT NULL,
            working_dir TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            last_event_at INTEGER NOT NULL,
            stopped_at INTEGER,
            sync_revision INTEGER NOT NULL DEFAULT 0,
            repo_id TEXT
        );
        CREATE TABLE agent_checkpoint (
            checkpoint_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            parent_checkpoint_id TEXT,
            scope TEXT NOT NULL,
            parent_commit TEXT,
            tree_oid TEXT NOT NULL,
            metadata_blob_oid TEXT NOT NULL,
            traces_commit TEXT NOT NULL,
            tool_use_id TEXT,
            subagent_session_id TEXT,
            description TEXT,
            created_at INTEGER NOT NULL,
            sync_revision INTEGER NOT NULL DEFAULT 0
        );",
    )
    .await
    .expect("create capture tables");
    db
}

#[cfg(feature = "storage-sqlite")]
#[allow(clippy::too_many_arguments)]
async fn insert_sqlite_session(
    db: &sea_orm::DatabaseConnection,
    session_id: &str,
    agent_kind: &str,
    state: &str,
    started_at: i64,
    last_event_at: i64,
    stopped_at: Option<i64>,
    sync_revision: i64,
    repo_id: Option<&str>,
) {
    use sea_orm::{ConnectionTrait, Statement};

    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT OR REPLACE INTO agent_session \
         (session_id, agent_kind, provider_session_id, state, working_dir, started_at, last_event_at, stopped_at, sync_revision, repo_id) \
         VALUES (?, ?, ?, ?, '/repo', ?, ?, ?, ?, ?)",
        [
            session_id.to_string().into(),
            agent_kind.to_string().into(),
            format!("prov-{session_id}").into(),
            state.to_string().into(),
            started_at.into(),
            last_event_at.into(),
            stopped_at.into(),
            sync_revision.into(),
            repo_id.map(str::to_string).into(),
        ],
    ))
    .await
    .expect("insert session");
}

#[cfg(feature = "storage-sqlite")]
#[allow(clippy::too_many_arguments)]
async fn insert_sqlite_checkpoint(
    db: &sea_orm::DatabaseConnection,
    checkpoint_id: &str,
    session_id: &str,
    scope: &str,
    parent_commit: Option<&str>,
    tree_oid: &str,
    description: Option<&str>,
    created_at: i64,
) {
    use sea_orm::{ConnectionTrait, Statement};

    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT OR REPLACE INTO agent_checkpoint \
         (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, description, created_at, sync_revision) \
         VALUES (?, ?, ?, ?, ?, 'meta-oid', 'traces-oid', ?, ?, 0)",
        [
            checkpoint_id.to_string().into(),
            session_id.to_string().into(),
            scope.to_string().into(),
            parent_commit.map(str::to_string).into(),
            tree_oid.to_string().into(),
            description.map(str::to_string).into(),
            created_at.into(),
        ],
    ))
    .await
    .expect("insert checkpoint");
}

#[cfg(feature = "storage-sqlite")]
async fn snapshot_sqlite_projection_tables(db: &sea_orm::DatabaseConnection) -> Vec<String> {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let mut rows = Vec::new();
    for sql in [
        "SELECT episode_id || '|' || repo_id || '|' || source_kind || '|' || source_key || '|' || outcome || '|' || COALESCE(actor,'') || '|' || started_at || '|' || ended_at || '|' || COALESCE(anchor_commit,'<NULL>') || '|' || COALESCE(change_id,'<NULL>') || '|' || title || '|' || body || '|' || content_digest || '|' || producer || '|' || rules_version AS v FROM memory_episode ORDER BY episode_id",
        "SELECT episode_id || '|' || ordinal || '|' || kind || '|' || ref_id || '|' || link_confidence || '|' || resolution_status AS v FROM memory_episode_evidence ORDER BY episode_id, ordinal",
        "SELECT episode_id || '|' || hex(code_path) || '|' || change_kind || '|' || COALESCE(blob_oid_at_end,'') || '|' || ended_at AS v FROM memory_episode_path ORDER BY episode_id, code_path",
        "SELECT episode_id || '|' || title || '|' || body || '|' || paths_text AS v FROM memory_episode_search_doc ORDER BY episode_id",
    ] {
        rows.push(sql.to_string());
        for row in db
            .query_all_raw(Statement::from_string(DbBackend::Sqlite, sql))
            .await
            .expect("snapshot query")
        {
            rows.push(row.try_get("", "v").expect("v col"));
        }
    }
    rows
}

#[cfg(feature = "storage-redb")]
async fn setup_redb_stores() -> (
    tempfile::TempDir,
    std::sync::Arc<dyn libra::storage::GitStateStore>,
    std::sync::Arc<dyn libra::storage::CaptureStore>,
) {
    use libra::storage::{
        opener::RedbRepairContext,
        runtime::{
            init_redb_repository_storage, open_capture_store_read_write,
            open_git_state_store_read_write,
        },
    };

    let dir = tempfile::tempdir().expect("redb session tempdir");
    let dot_libra = dir.path().join(".libra");
    std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
    init_redb_repository_storage(&dot_libra)
        .await
        .expect("init redb storage");
    let state_store = open_git_state_store_read_write(&dot_libra)
        .await
        .expect("open redb git state store");
    let capture_store = open_capture_store_read_write(&dot_libra, RedbRepairContext::WriteCommand)
        .await
        .expect("open redb capture store");
    (dir, state_store, capture_store)
}

#[cfg(feature = "storage-redb")]
fn redb_session_record(
    session_id: &str,
    state: libra::storage::CaptureSessionState,
    started_at: i64,
    last_event_at: i64,
    stopped_at: Option<i64>,
    sync_revision: i64,
    repo_id: &str,
) -> libra::storage::AgentSessionRecord {
    use libra::storage::{CaptureAgentKind, CaptureScopeState};

    libra::storage::AgentSessionRecord {
        session_id: session_id.to_string(),
        agent_kind: CaptureAgentKind::ClaudeCode,
        provider_session_id: format!("prov-{session_id}"),
        thread_id: None,
        state,
        working_dir: "/repo".to_string(),
        worktree_id: Some("wt-1".to_string()),
        parent_commit: None,
        parent_session_id: None,
        metadata_json: "{}".to_string(),
        redaction_report: "{}".to_string(),
        started_at,
        last_event_at,
        stopped_at,
        schema_version: 1,
        sync_revision,
        repo_id: Some(repo_id.to_string()),
        workspace_id: Some("ws-1".to_string()),
        workspace_fence: Some(1),
        scope_state: CaptureScopeState::Scoped,
    }
}

#[cfg(feature = "storage-redb")]
fn redb_checkpoint_record(
    checkpoint_id: &str,
    session_id: &str,
    parent_commit: Option<&str>,
    tree_oid: &str,
    description: Option<&str>,
    created_at: i64,
) -> libra::storage::AgentCheckpointRecord {
    libra::storage::AgentCheckpointRecord {
        checkpoint_id: checkpoint_id.to_string(),
        session_id: session_id.to_string(),
        parent_checkpoint_id: None,
        scope: libra::storage::CaptureCheckpointScope::Committed,
        parent_commit: parent_commit.map(str::to_string),
        tree_oid: tree_oid.to_string(),
        metadata_blob_oid: "meta-oid".to_string(),
        traces_commit: "traces-oid".to_string(),
        tool_use_id: None,
        subagent_session_id: None,
        description: description.map(str::to_string),
        created_at,
        sync_revision: 0,
    }
}

#[tokio::test]
async fn session_outcome_maps_every_agent_session_state() {
    // Pure normative table check covering every row in plan-20260926 "Outcome 映射".
    assert_eq!(map_agent_session_outcome("pending", None), None);
    assert_eq!(map_agent_session_outcome("active", None), None);
    assert_eq!(map_agent_session_outcome("condensed", Some(100)), None);
    assert_eq!(map_agent_session_outcome("stopped", None), None);
    assert_eq!(
        map_agent_session_outcome("stopped", Some(200)),
        Some(Outcome::Succeeded)
    );
    assert_eq!(
        map_agent_session_outcome("quarantined", None),
        Some(Outcome::Aborted)
    );
    assert_eq!(
        map_agent_session_outcome("quarantined", Some(200)),
        Some(Outcome::Aborted)
    );
    assert_eq!(
        map_agent_session_outcome("unexpected_future_state", Some(200)),
        Some(Outcome::Unknown)
    );

    let repo_id = "repo-outcomes";

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::derive_agent_session_episodes;

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "s-pending",
            "claude_code",
            "pending",
            10,
            20,
            None,
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-active",
            "claude_code",
            "active",
            10,
            20,
            None,
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-condensed",
            "claude_code",
            "condensed",
            10,
            20,
            Some(25),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-stopped-null",
            "claude_code",
            "stopped",
            10,
            20,
            None,
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-stopped-ok",
            "claude_code",
            "stopped",
            10,
            20,
            Some(300),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-quarantined",
            "codex",
            "quarantined",
            10,
            250,
            None,
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-unknown",
            "gemini",
            "mystery_state",
            10,
            150,
            None,
            1,
            Some(repo_id),
        )
        .await;

        let derived = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect("derive sqlite");
        let by_key: BTreeMap<String, Outcome> = derived
            .episodes
            .iter()
            .map(|ep| (ep.source_key.clone(), ep.outcome))
            .collect();

        assert_eq!(
            by_key.len(),
            3,
            "only stopped(non-null), quarantined, and unknown emit"
        );
        assert_eq!(by_key.get("s-stopped-ok"), Some(&Outcome::Succeeded));
        assert_eq!(by_key.get("s-quarantined"), Some(&Outcome::Aborted));
        assert_eq!(by_key.get("s-unknown"), Some(&Outcome::Unknown));
        assert!(!by_key.contains_key("s-pending"));
        assert!(!by_key.contains_key("s-active"));
        assert!(!by_key.contains_key("s-condensed"));
        assert!(!by_key.contains_key("s-stopped-null"));
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::derive_agent_session_episodes_with_store,
            storage::CaptureSessionState,
        };

        let (_tmp, _state, capture) = setup_redb_stores().await;
        for rec in [
            redb_session_record(
                "s-pending",
                CaptureSessionState::Pending,
                10,
                20,
                None,
                1,
                repo_id,
            ),
            redb_session_record(
                "s-active",
                CaptureSessionState::Active,
                10,
                20,
                None,
                1,
                repo_id,
            ),
            redb_session_record(
                "s-condensed",
                CaptureSessionState::Condensed,
                10,
                20,
                Some(25),
                1,
                repo_id,
            ),
            redb_session_record(
                "s-stopped-null",
                CaptureSessionState::Stopped,
                10,
                20,
                None,
                1,
                repo_id,
            ),
            redb_session_record(
                "s-stopped-ok",
                CaptureSessionState::Stopped,
                10,
                20,
                Some(300),
                1,
                repo_id,
            ),
            redb_session_record(
                "s-quarantined",
                CaptureSessionState::Quarantined,
                10,
                250,
                None,
                1,
                repo_id,
            ),
        ] {
            capture
                .upsert_session(&rec)
                .await
                .expect("upsert redb session");
        }
        let derived = derive_agent_session_episodes_with_store(capture.as_ref(), repo_id, 100)
            .await
            .expect("derive redb");
        let by_key: BTreeMap<String, Outcome> = derived
            .episodes
            .iter()
            .map(|ep| (ep.source_key.clone(), ep.outcome))
            .collect();
        assert_eq!(by_key.len(), 2);
        assert_eq!(by_key.get("s-stopped-ok"), Some(&Outcome::Succeeded));
        assert_eq!(by_key.get("s-quarantined"), Some(&Outcome::Aborted));
    }
}

#[tokio::test]
async fn checkpoint_appended_after_terminal_is_captured() {
    let repo_id = "repo-late-cp";

    // Pure same-second second terminalization check: identical stopped_at, bumped sync_revision.
    let s_v1 = RawAgentSession {
        session_id: "s-1".to_string(),
        agent_kind: "claude_code".to_string(),
        state: "stopped".to_string(),
        started_at: 100,
        last_event_at: 200,
        stopped_at: Some(200),
        sync_revision: 1,
        repo_id: Some(repo_id.to_string()),
    };
    let mut s_v2 = s_v1.clone();
    s_v2.sync_revision = 2; // Same stopped_at=200 second, second terminalization.
    assert_ne!(
        agent_session_fingerprint(&[s_v1], &BTreeMap::new()),
        agent_session_fingerprint(&[s_v2], &BTreeMap::new()),
        "same-second second terminalization must flip fingerprint"
    );

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{
            list_episodes, projection_is_stale_with_capture, session_meta, sync_agent_sessions,
        };

        let oid_1 = "1111111111111111111111111111111111111111";
        let oid_2 = "2222222222222222222222222222222222222222";
        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "s-late",
            "claude_code",
            "stopped",
            100,
            200,
            Some(200),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_checkpoint(
            &db,
            "cp-1",
            "s-late",
            "committed",
            Some(oid_1),
            "tree-1",
            Some("initial"),
            150,
        )
        .await;

        sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("initial sync");
        let fp_before = session_meta(&db, repo_id)
            .await
            .expect("meta before")
            .expect("meta row")
            .0;
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("freshness"),
            Some(false)
        );

        // Append a late checkpoint AFTER terminalization WITHOUT bumping sync_revision.
        insert_sqlite_checkpoint(
            &db,
            "cp-2",
            "s-late",
            "committed",
            Some(oid_2),
            "tree-2",
            Some("late note"),
            205,
        )
        .await;

        // Freshness oracle must detect staleness!
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("stale check"),
            Some(true),
            "late checkpoint must make session projection stale"
        );

        sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("resync");
        let fp_after = session_meta(&db, repo_id)
            .await
            .expect("meta after")
            .expect("meta row")
            .0;
        assert_ne!(
            fp_before, fp_after,
            "fingerprint must include checkpoint set"
        );

        let eps = list_episodes(&db, repo_id).await.expect("list");
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].anchor_commit.as_deref(), Some(oid_2));
        assert!(eps[0].body.contains("late note"));
        assert_eq!(eps[0].evidence.len(), 2);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                list_episodes_with_store, projection_is_stale_with_stores, session_meta_with_store,
                sync_agent_sessions_with_store,
            },
            storage::CaptureSessionState,
        };

        let oid_1 = "1111111111111111111111111111111111111111";
        let oid_2 = "2222222222222222222222222222222222222222";
        let (_tmp, state, capture) = setup_redb_stores().await;
        capture
            .upsert_session(&redb_session_record(
                "s-late",
                CaptureSessionState::Stopped,
                100,
                200,
                Some(200),
                1,
                repo_id,
            ))
            .await
            .expect("upsert session");
        capture
            .upsert_checkpoint(&redb_checkpoint_record(
                "cp-1",
                "s-late",
                Some(oid_1),
                "tree-1",
                Some("initial"),
                150,
            ))
            .await
            .expect("upsert cp-1");

        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 1");
        let fp1 = session_meta_with_store(state.as_ref(), repo_id)
            .await
            .expect("meta1")
            .expect("row1")
            .0;

        capture
            .upsert_checkpoint(&redb_checkpoint_record(
                "cp-2",
                "s-late",
                Some(oid_2),
                "tree-2",
                Some("late redb note"),
                205,
            ))
            .await
            .expect("upsert cp-2");
        assert_eq!(
            projection_is_stale_with_stores(state.as_ref(), Some(capture.as_ref()), repo_id)
                .await
                .expect("stale check redb"),
            Some(true)
        );
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 2");
        let fp2 = session_meta_with_store(state.as_ref(), repo_id)
            .await
            .expect("meta2")
            .expect("row2")
            .0;
        assert_ne!(fp1, fp2);
        let eps = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .expect("list redb");
        assert_eq!(eps[0].anchor_commit.as_deref(), Some(oid_2));
    }
}

#[tokio::test]
async fn stop_resume_reconciles_deletion() {
    // Consumer gate for DEP-DM-06: `stop -> resume` mutates the session back to
    // `state = 'active'`, `stopped_at = NULL`, `sync_revision + 1`; reconciliation
    // must delete the ghost Episode and persist `revoked_count = 1`.
    let repo_id = "repo-resume";

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{
            list_episodes, projection_is_stale_with_capture, session_meta, sync_agent_sessions,
        };

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "s-keep",
            "claude_code",
            "stopped",
            100,
            150,
            Some(150),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-resumed",
            "claude_code",
            "stopped",
            110,
            200,
            Some(200),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_checkpoint(
            &db,
            "cp-r",
            "s-resumed",
            "committed",
            Some("deadbeef"),
            "tree-r",
            Some("work"),
            190,
        )
        .await;

        let r1 = sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("sync before resume");
        assert_eq!(r1.projected, 2);
        assert_eq!(r1.revoked_count, 0);
        assert_eq!(r1.aged_out_count, 0);

        // Resume `s-resumed`: state -> active, stopped_at -> NULL, sync_revision -> 2.
        insert_sqlite_session(
            &db,
            "s-resumed",
            "claude_code",
            "active",
            110,
            250,
            None,
            2,
            Some(repo_id),
        )
        .await;

        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("stale after resume"),
            Some(true),
            "resume must invalidate freshness"
        );

        let r2 = sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("reconcile after resume");
        assert_eq!(r2.projected, 1);
        assert_eq!(
            r2.revoked_count, 1,
            "resumed session must be counted as revoked"
        );
        assert_eq!(r2.aged_out_count, 0);

        let (_, _, revoked, aged_out) = session_meta(&db, repo_id)
            .await
            .expect("meta")
            .expect("state row");
        assert_eq!(revoked, 1);
        assert_eq!(aged_out, 0);

        let eps = list_episodes(&db, repo_id).await.expect("list");
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].source_key, "s-keep");
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                list_episodes_with_store, session_meta_with_store, sync_agent_sessions_with_store,
            },
            storage::CaptureSessionState,
        };

        let (_tmp, state, capture) = setup_redb_stores().await;
        capture
            .upsert_session(&redb_session_record(
                "s-keep",
                CaptureSessionState::Stopped,
                100,
                150,
                Some(150),
                1,
                repo_id,
            ))
            .await
            .expect("upsert s-keep");
        capture
            .upsert_session(&redb_session_record(
                "s-resumed",
                CaptureSessionState::Stopped,
                110,
                200,
                Some(200),
                1,
                repo_id,
            ))
            .await
            .expect("upsert s-resumed");

        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 1");
        // Resume `s-resumed`.
        capture
            .upsert_session(&redb_session_record(
                "s-resumed",
                CaptureSessionState::Active,
                110,
                250,
                None,
                2,
                repo_id,
            ))
            .await
            .expect("resume s-resumed");
        let r2 = sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 2");
        assert_eq!(r2.revoked_count, 1);
        assert_eq!(r2.aged_out_count, 0);
        let (_, _, revoked, aged_out) = session_meta_with_store(state.as_ref(), repo_id)
            .await
            .expect("redb meta")
            .expect("row");
        assert_eq!(revoked, 1);
        assert_eq!(aged_out, 0);
        let eps = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .expect("list redb");
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].source_key, "s-keep");
    }
}

#[tokio::test]
async fn aged_out_session_is_deleted() {
    let repo_id = "repo-ageout";

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{list_episodes, session_meta, sync_agent_sessions};

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "s-old",
            "claude_code",
            "stopped",
            10,
            100,
            Some(100),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-mid",
            "claude_code",
            "stopped",
            20,
            200,
            Some(200),
            1,
            Some(repo_id),
        )
        .await;

        let r1 = sync_agent_sessions(&db, &db, repo_id, 2)
            .await
            .expect("sync horizon=2");
        assert_eq!(r1.projected, 2);
        assert!(!r1.horizon_truncated);
        assert_eq!(r1.aged_out_count, 0);

        // Add a newer 3rd terminal session -> `s-old` is still terminal, pushed outside top-2 window.
        insert_sqlite_session(
            &db,
            "s-new",
            "claude_code",
            "stopped",
            30,
            300,
            Some(300),
            1,
            Some(repo_id),
        )
        .await;

        let r2 = sync_agent_sessions(&db, &db, repo_id, 2)
            .await
            .expect("resync horizon=2");
        assert_eq!(r2.projected, 2);
        assert!(r2.horizon_truncated);
        assert_eq!(r2.revoked_count, 0);
        assert_eq!(
            r2.aged_out_count, 1,
            "displaced terminal session must be aged_out"
        );

        let (_, truncated, revoked, aged_out) = session_meta(&db, repo_id)
            .await
            .expect("meta")
            .expect("state");
        assert!(truncated);
        assert_eq!(revoked, 0);
        assert_eq!(aged_out, 1);

        let keys: Vec<String> = list_episodes(&db, repo_id)
            .await
            .expect("list")
            .into_iter()
            .map(|e| e.source_key)
            .collect();
        assert_eq!(keys, vec!["s-mid".to_string(), "s-new".to_string()]);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                list_episodes_with_store, session_meta_with_store, sync_agent_sessions_with_store,
            },
            storage::CaptureSessionState,
        };

        let (_tmp, state, capture) = setup_redb_stores().await;
        capture
            .upsert_session(&redb_session_record(
                "s-old",
                CaptureSessionState::Stopped,
                10,
                100,
                Some(100),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        capture
            .upsert_session(&redb_session_record(
                "s-mid",
                CaptureSessionState::Stopped,
                20,
                200,
                Some(200),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 2)
            .await
            .unwrap();
        capture
            .upsert_session(&redb_session_record(
                "s-new",
                CaptureSessionState::Stopped,
                30,
                300,
                Some(300),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        let r2 = sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 2)
            .await
            .unwrap();
        assert!(r2.horizon_truncated);
        assert_eq!(r2.revoked_count, 0);
        assert_eq!(r2.aged_out_count, 1);
        let (_, truncated, revoked, aged_out) = session_meta_with_store(state.as_ref(), repo_id)
            .await
            .unwrap()
            .unwrap();
        assert!(truncated);
        assert_eq!(revoked, 0);
        assert_eq!(aged_out, 1);
        let keys: Vec<String> = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.source_key)
            .collect();
        assert_eq!(keys, vec!["s-mid".to_string(), "s-new".to_string()]);
    }
}

#[tokio::test]
async fn incremental_session_matches_same_horizon_rebuild() {
    let repo_id = "repo-equiv";

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{session_meta, sync_agent_sessions};
        use sea_orm::ConnectionTrait;

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "s-1",
            "claude_code",
            "stopped",
            10,
            100,
            Some(100),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-2",
            "codex",
            "stopped",
            20,
            200,
            Some(200),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_checkpoint(
            &db,
            "cp-2",
            "s-2",
            "committed",
            Some("aaaabbbb"),
            "tree-2",
            Some("desc 2"),
            190,
        )
        .await;

        sync_agent_sessions(&db, &db, repo_id, 2).await.unwrap();
        // Resume s-1 (revoked), add s-3 and s-4 (age-out s-2).
        insert_sqlite_session(
            &db,
            "s-1",
            "claude_code",
            "active",
            10,
            250,
            None,
            2,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-3",
            "claude_code",
            "quarantined",
            30,
            300,
            None,
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-4",
            "claude_code",
            "stopped",
            40,
            400,
            Some(400),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_checkpoint(
            &db,
            "cp-4",
            "s-4",
            "temporary",
            None,
            "tree-4",
            Some("desc 4"),
            390,
        )
        .await;

        sync_agent_sessions(&db, &db, repo_id, 2).await.unwrap();
        let incremental_rows = snapshot_sqlite_projection_tables(&db).await;
        let incremental_meta = session_meta(&db, repo_id).await.unwrap().unwrap();

        // Wipe all 5 projection tables and rebuild from scratch with the same horizon=2.
        for table in [
            "memory_episode_path",
            "memory_episode_evidence",
            "memory_episode_search_doc",
            "memory_episode",
            "memory_projection_state",
        ] {
            db.execute_unprepared(&format!("DELETE FROM `{table}`"))
                .await
                .unwrap();
        }
        sync_agent_sessions(&db, &db, repo_id, 2).await.unwrap();
        let rebuilt_rows = snapshot_sqlite_projection_tables(&db).await;
        let rebuilt_meta = session_meta(&db, repo_id).await.unwrap().unwrap();

        assert_eq!(
            incremental_rows, rebuilt_rows,
            "GC-DM-01/GC-DM-03: incremental session sync must match same-horizon rebuild row-for-row"
        );
        assert_eq!(incremental_meta.0, rebuilt_meta.0, "fingerprint matches");
        assert_eq!(
            incremental_meta.1, rebuilt_meta.1,
            "horizon_truncated matches"
        );
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                list_episodes_with_store, session_meta_with_store, sync_agent_sessions_with_store,
            },
            storage::CaptureSessionState,
        };

        let (_tmp, state, capture) = setup_redb_stores().await;
        capture
            .upsert_session(&redb_session_record(
                "s-1",
                CaptureSessionState::Stopped,
                10,
                100,
                Some(100),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        capture
            .upsert_session(&redb_session_record(
                "s-2",
                CaptureSessionState::Stopped,
                20,
                200,
                Some(200),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 2)
            .await
            .unwrap();
        capture
            .upsert_session(&redb_session_record(
                "s-1",
                CaptureSessionState::Active,
                10,
                250,
                None,
                2,
                repo_id,
            ))
            .await
            .unwrap();
        capture
            .upsert_session(&redb_session_record(
                "s-3",
                CaptureSessionState::Quarantined,
                30,
                300,
                None,
                1,
                repo_id,
            ))
            .await
            .unwrap();
        capture
            .upsert_session(&redb_session_record(
                "s-4",
                CaptureSessionState::Stopped,
                40,
                400,
                Some(400),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 2)
            .await
            .unwrap();
        let inc_eps = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .unwrap();
        let inc_meta = session_meta_with_store(state.as_ref(), repo_id)
            .await
            .unwrap()
            .unwrap();

        // Wipe and rebuild from scratch on Redb.
        for ep in &inc_eps {
            state.delete_memory_episode(&ep.episode_id).await.unwrap();
        }
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 2)
            .await
            .unwrap();
        let reb_eps = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .unwrap();
        let reb_meta = session_meta_with_store(state.as_ref(), repo_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inc_eps, reb_eps);
        assert_eq!(inc_meta.0, reb_meta.0);
        assert_eq!(inc_meta.1, reb_meta.1);
    }
}

#[tokio::test]
async fn zero_commit_session_is_listable_and_emits_no_path_rows() {
    let repo_id = "repo-zero-commit";

    let assert_episode_mapping = |ep: &libra::internal::ai::memory::Episode| {
        assert_eq!(ep.repo_id, repo_id);
        assert_eq!(ep.source_kind, SourceKind::AgentSession);
        assert_eq!(ep.source_key, "sess-zero-commit");
        assert_eq!(ep.title, "claude_code session");
        assert_eq!(ep.body, "checkpoints: 0");
        assert_eq!(ep.actor, None);
        assert_eq!(ep.started_at, 100);
        assert_eq!(ep.ended_at, 500);
        assert_eq!(ep.anchor_commit, None);
        assert_eq!(ep.change_id, None);
        assert_eq!(ep.outcome, Outcome::Succeeded);
        assert_eq!(ep.producer, "derived-v1");
        assert_eq!(ep.rules_version, 1);
        assert!(ep.evidence.is_empty());
        assert!(
            ep.paths.is_empty(),
            "ADR-DM-04: agent_session emits zero path rows"
        );
    };

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{list_episodes, read_episode, sync_agent_sessions};
        use sea_orm::{ConnectionTrait, DbBackend, Statement};

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "sess-zero-commit",
            "claude_code",
            "stopped",
            100,
            450,
            Some(500),
            1,
            Some(repo_id),
        )
        .await;

        let report = sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("sync zero-commit session");
        assert_eq!(report.projected, 1);

        let listed = list_episodes(&db, repo_id).await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_episode_mapping(&listed[0]);

        let shown = read_episode(&db, repo_id, &listed[0].episode_id)
            .await
            .expect("show")
            .expect("episode exists");
        assert_episode_mapping(&shown);

        let path_count: i64 = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) AS c FROM memory_episode_path",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "c")
            .unwrap();
        assert_eq!(path_count, 0, "zero rows in memory_episode_path");
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                list_episodes_with_store, read_episode_with_store, sync_agent_sessions_with_store,
            },
            storage::CaptureSessionState,
        };

        let (_tmp, state, capture) = setup_redb_stores().await;
        capture
            .upsert_session(&redb_session_record(
                "sess-zero-commit",
                CaptureSessionState::Stopped,
                100,
                450,
                Some(500),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 100)
            .await
            .unwrap();
        let listed = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_episode_mapping(&listed[0]);
        let shown = read_episode_with_store(state.as_ref(), repo_id, &listed[0].episode_id)
            .await
            .unwrap()
            .unwrap();
        assert_episode_mapping(&shown);
        assert!(
            state
                .list_memory_episode_paths(&listed[0].episode_id)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn null_parent_commit_is_recorded_as_null() {
    let repo_id = "repo-null-parent";
    let non_code_tree_oid = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";

    // Pure derivation check first (proves tree_oid is never copied into anchor_commit).
    let mut cps = BTreeMap::new();
    cps.insert(
        "sess-unborn".to_string(),
        vec![RawAgentCheckpoint {
            checkpoint_id: "cp-unborn".to_string(),
            session_id: "sess-unborn".to_string(),
            scope: "temporary".to_string(),
            parent_commit: None,
            description: Some("before first commit".to_string()),
            created_at: 200,
            sync_revision: 0,
        }],
    );
    let pure = derive_agent_session_episodes_from_raw(
        repo_id,
        100,
        vec![RawAgentSession {
            session_id: "sess-unborn".to_string(),
            agent_kind: "claude_code".to_string(),
            state: "stopped".to_string(),
            started_at: 100,
            last_event_at: 250,
            stopped_at: Some(250),
            sync_revision: 1,
            repo_id: Some(repo_id.to_string()),
        }],
        cps,
    );
    assert_eq!(pure.episodes.len(), 1);
    assert_eq!(pure.episodes[0].anchor_commit, None);

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{list_episodes, sync_agent_sessions};
        use sea_orm::{ConnectionTrait, DbBackend, Statement};

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "sess-unborn",
            "claude_code",
            "stopped",
            100,
            250,
            Some(250),
            1,
            Some(repo_id),
        )
        .await;
        insert_sqlite_checkpoint(
            &db,
            "cp-unborn",
            "sess-unborn",
            "temporary",
            None,
            non_code_tree_oid,
            Some("before first commit"),
            200,
        )
        .await;

        sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("sync null parent");
        let eps = list_episodes(&db, repo_id).await.expect("list");
        assert_eq!(eps.len(), 1);
        assert_eq!(
            eps[0].anchor_commit, None,
            "NULL parent_commit must map to None, never tree_oid"
        );
        assert_ne!(
            eps[0].anchor_commit.as_deref(),
            Some(non_code_tree_oid),
            "ADR-DM-04: tree_oid must never be used as anchor_commit"
        );

        // Verify SQL column itself is literally SQL NULL (not empty string).
        let is_null: i64 = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) AS c FROM memory_episode WHERE anchor_commit IS NULL",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "c")
            .unwrap();
        assert_eq!(is_null, 1, "anchor_commit must be persisted as SQL NULL");
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{list_episodes_with_store, sync_agent_sessions_with_store},
            storage::CaptureSessionState,
        };

        let (_tmp, state, capture) = setup_redb_stores().await;
        capture
            .upsert_session(&redb_session_record(
                "sess-unborn",
                CaptureSessionState::Stopped,
                100,
                250,
                Some(250),
                1,
                repo_id,
            ))
            .await
            .unwrap();
        capture
            .upsert_checkpoint(&redb_checkpoint_record(
                "cp-unborn",
                "sess-unborn",
                None,
                non_code_tree_oid,
                Some("before first commit"),
                200,
            ))
            .await
            .unwrap();
        sync_agent_sessions_with_store(state.as_ref(), capture.as_ref(), repo_id, 100)
            .await
            .unwrap();
        let eps = list_episodes_with_store(state.as_ref(), repo_id)
            .await
            .unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].anchor_commit, None);
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqlite_corrupt_required_or_typed_session_columns_fail_closed() {
    use libra::internal::ai::memory::derive_agent_session_episodes;
    use sea_orm::{ConnectionTrait, Database};

    let repo_id = "repo-corrupt-decode";

    // Helper creates untyped/lax tables (no NOT NULL or TEXT affinity coercion)
    // to simulate schema drift / corrupt SQLite cell storage classes.
    async fn lax_db() -> sea_orm::DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect sqlite");
        db.execute_unprepared(
            "CREATE TABLE agent_session (
                session_id,
                agent_kind,
                state,
                started_at,
                last_event_at,
                stopped_at,
                sync_revision,
                repo_id
            );
            CREATE TABLE agent_checkpoint (
                checkpoint_id,
                session_id,
                scope,
                parent_commit,
                description,
                created_at
            );",
        )
        .await
        .expect("create lax tables");
        db
    }

    // 1. Corrupt `state` (NULL, empty string, BLOB, INTEGER) must fail closed
    // instead of silently producing an `unknown` episode.
    for (case_name, state_sql) in [
        ("null_state", "NULL"),
        ("empty_state", "''"),
        ("blob_state", "X'FFFE'"),
        ("integer_state", "12345"),
    ] {
        let db = lax_db().await;
        db.execute_unprepared(&format!(
            "INSERT INTO agent_session \
             (session_id, agent_kind, state, started_at, last_event_at, stopped_at, sync_revision, repo_id) \
             VALUES ('s-bad', 'claude_code', {state_sql}, 100, 200, 200, 1, '{repo_id}')"
        ))
        .await
        .expect("insert corrupt state row");
        let err = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect_err(&format!(
                "{case_name}: corrupt agent_session.state must fail closed"
            ));
        assert!(
            err.to_string().contains("agent_session.state"),
            "{case_name}: error should name offending column, got: {err}"
        );
    }

    // 2. Corrupt required integer column (`started_at` stored as TEXT) must fail closed.
    {
        let db = lax_db().await;
        db.execute_unprepared(&format!(
            "INSERT INTO agent_session \
             (session_id, agent_kind, state, started_at, last_event_at, stopped_at, sync_revision, repo_id) \
             VALUES ('s-bad-ts', 'claude_code', 'stopped', 'not-an-int', 200, 200, 1, '{repo_id}')"
        ))
        .await
        .expect("insert corrupt started_at");
        let err = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect_err("corrupt started_at must fail closed");
        assert!(
            err.to_string().contains("agent_session.started_at"),
            "error should name started_at, got: {err}"
        );
    }

    // 3. Corrupt nullable column (`stopped_at` stored as TEXT instead of NULL/INTEGER) must fail closed.
    {
        let db = lax_db().await;
        db.execute_unprepared(&format!(
            "INSERT INTO agent_session \
             (session_id, agent_kind, state, started_at, last_event_at, stopped_at, sync_revision, repo_id) \
             VALUES ('s-bad-opt', 'claude_code', 'stopped', 100, 200, 'bad-ts', 1, '{repo_id}')"
        ))
        .await
        .expect("insert corrupt stopped_at");
        let err = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect_err("corrupt optional stopped_at must fail closed");
        assert!(
            err.to_string().contains("agent_session.stopped_at"),
            "error should name stopped_at, got: {err}"
        );
    }

    // 4. Corrupt checkpoint required column (`created_at` NULL) and optional column (`description` BLOB).
    {
        let db = lax_db().await;
        db.execute_unprepared(&format!(
            "INSERT INTO agent_session \
             (session_id, agent_kind, state, started_at, last_event_at, stopped_at, sync_revision, repo_id) \
             VALUES ('s-ok', 'claude_code', 'stopped', 100, 200, 200, 1, '{repo_id}');
             INSERT INTO agent_checkpoint \
             (checkpoint_id, session_id, scope, parent_commit, description, created_at) \
             VALUES ('cp-bad', 's-ok', 'committed', NULL, NULL, NULL);"
        ))
        .await
        .expect("insert corrupt checkpoint");
        let err = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect_err("corrupt checkpoint.created_at must fail closed");
        assert!(
            err.to_string().contains("agent_checkpoint.created_at"),
            "error should name created_at, got: {err}"
        );
    }
    {
        let db = lax_db().await;
        db.execute_unprepared(&format!(
            "INSERT INTO agent_session \
             (session_id, agent_kind, state, started_at, last_event_at, stopped_at, sync_revision, repo_id) \
             VALUES ('s-ok', 'claude_code', 'stopped', 100, 200, 200, 1, '{repo_id}');
             INSERT INTO agent_checkpoint \
             (checkpoint_id, session_id, scope, parent_commit, description, created_at) \
             VALUES ('cp-bad-desc', 's-ok', 'committed', NULL, X'DEAD', 150);"
        ))
        .await
        .expect("insert corrupt checkpoint description");
        let err = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect_err("corrupt optional checkpoint.description must fail closed");
        assert!(
            err.to_string().contains("agent_checkpoint.description"),
            "error should name description, got: {err}"
        );
    }
}

/// Codex R2 #6: an unrecognized future `agent_session.state` must derive
/// identically to `Outcome::Unknown` across raw SQLite, `SqliteCaptureStore`,
/// and `RedbCaptureStore` (while empty state fails closed on both backends).
#[tokio::test]
async fn unknown_session_state_parity_across_sqlite_and_redb() {
    let repo_id = "repo-unknown-state-parity";
    let unknown_state = "future_paused_v9";
    let anchor_oid = "3333333333333333333333333333333333333333";

    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_episode: Option<libra::internal::ai::memory::Episode> = None;
    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_fingerprint: Option<String> = None;

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                derive_agent_session_episodes, derive_agent_session_episodes_with_store,
            },
            storage::SqliteCaptureStore,
        };

        let db = setup_sqlite_session_db().await;
        insert_sqlite_session(
            &db,
            "s-future",
            "claude_code",
            unknown_state,
            100,
            250,
            None,
            3,
            Some(repo_id),
        )
        .await;
        insert_sqlite_checkpoint(
            &db,
            "cp-future",
            "s-future",
            "committed",
            Some(anchor_oid),
            "tree-future",
            Some("future state note"),
            240,
        )
        .await;

        let raw_derived = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect("raw SQLite derivation must map unknown state to Outcome::Unknown");
        assert_eq!(raw_derived.episodes.len(), 1);
        assert_eq!(raw_derived.episodes[0].outcome, Outcome::Unknown);
        assert_eq!(raw_derived.episodes[0].ended_at, 250);
        assert_eq!(
            raw_derived.episodes[0].anchor_commit.as_deref(),
            Some(anchor_oid)
        );

        let sqlite_store = SqliteCaptureStore::from_connection(db.clone(), false);
        let store_derived = derive_agent_session_episodes_with_store(&sqlite_store, repo_id, 100)
            .await
            .expect("SqliteCaptureStore derivation must map unknown state to Outcome::Unknown");
        assert_eq!(store_derived.episodes, raw_derived.episodes);
        assert_eq!(store_derived.fingerprint, raw_derived.fingerprint);

        sqlite_episode = Some(raw_derived.episodes[0].clone());
        sqlite_fingerprint = Some(raw_derived.fingerprint);
        #[cfg(not(feature = "storage-redb"))]
        let _ = (&sqlite_episode, &sqlite_fingerprint);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                derive_agent_session_episodes_with_store, list_episodes_with_store,
                projection_is_stale_with_stores, sync_agent_sessions_with_store,
            },
            storage::{
                CaptureSessionState, RedbCaptureStore,
                runtime::{init_redb_repository_storage, open_git_state_store_read_write},
            },
        };

        let dir = tempfile::tempdir().expect("redb unknown-state tempdir");
        let dot_libra = dir.path().join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb storage");
        let state_store = open_git_state_store_read_write(&dot_libra)
            .await
            .expect("open redb git state store");
        let cap_path = dot_libra.join("private").join("capture.gen-000001.redb");
        let capture = RedbCaptureStore::create(&cap_path)
            .await
            .expect("create redb capture store");

        let base = redb_session_record(
            "s-future",
            CaptureSessionState::Active,
            100,
            250,
            None,
            3,
            repo_id,
        );

        // Empty state fails closed on Redb just like SQLite.
        let empty_err = capture
            .upsert_session_with_raw_state(&base, "")
            .await
            .expect_err("Redb must fail closed on empty agent_session.state");
        assert!(
            empty_err.to_string().contains("agent_session.state"),
            "unexpected empty state error: {empty_err}"
        );

        // Unknown future state persists and derives to Outcome::Unknown identically to SQLite.
        capture
            .upsert_session_with_raw_state(&base, unknown_state)
            .await
            .expect("upsert unknown future state in Redb");
        use libra::storage::CaptureStore as _;
        capture
            .upsert_checkpoint(&redb_checkpoint_record(
                "cp-future",
                "s-future",
                Some(anchor_oid),
                "tree-future",
                Some("future state note"),
                240,
            ))
            .await
            .expect("upsert checkpoint");

        let redb_derived = derive_agent_session_episodes_with_store(&capture, repo_id, 100)
            .await
            .expect("Redb derivation must map unknown state to Outcome::Unknown");
        assert_eq!(redb_derived.episodes.len(), 1);
        assert_eq!(redb_derived.episodes[0].outcome, Outcome::Unknown);
        assert_eq!(redb_derived.episodes[0].ended_at, 250);
        assert_eq!(
            redb_derived.episodes[0].anchor_commit.as_deref(),
            Some(anchor_oid)
        );

        // Syncing into Redb GitStateStore and checking freshness succeeds end-to-end.
        sync_agent_sessions_with_store(state_store.as_ref(), &capture, repo_id, 100)
            .await
            .expect("sync unknown-state session into Redb projection");
        let persisted = list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("list persisted Redb episodes");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].outcome, Outcome::Unknown);
        assert_eq!(
            projection_is_stale_with_stores(state_store.as_ref(), Some(&capture), repo_id)
                .await
                .expect("freshness check"),
            Some(false)
        );

        if let Some(ref sql_ep) = sqlite_episode {
            assert_eq!(
                &redb_derived.episodes[0], sql_ep,
                "Redb and SQLite must derive byte-identical Episodes for unknown future session state"
            );
        }
        if let Some(ref sql_fp) = sqlite_fingerprint {
            assert_eq!(
                &redb_derived.fingerprint, sql_fp,
                "Redb and SQLite must compute identical fingerprints for unknown future session state"
            );
        }
    }
}

/// Codex R4 #6: in-place checkpoint upserts updating `description`, `scope`, or
/// `sync_revision` under the same `checkpoint_id` must flip the fingerprint and
/// trigger freshness staleness across SQLite direct, `SqliteCaptureStore`, and
/// `RedbCaptureStore`.
#[tokio::test]
async fn checkpoint_in_place_update_flips_fingerprint_and_freshness_across_backends() {
    let repo_id = "repo-cp-in-place-update";
    let anchor_oid = "4444444444444444444444444444444444444444";

    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_fps: Vec<String> = Vec::new();
    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_final_body: Option<String> = None;

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                derive_agent_session_episodes, derive_agent_session_episodes_with_store,
                list_episodes, projection_is_stale_with_capture, sync_agent_sessions,
            },
            storage::SqliteCaptureStore,
        };
        use sea_orm::{ConnectionTrait, Statement};

        let db = setup_sqlite_session_db().await;
        let sqlite_store = SqliteCaptureStore::from_connection(db.clone(), false);

        insert_sqlite_session(
            &db,
            "s-cp-mut",
            "claude_code",
            "stopped",
            100,
            250,
            Some(250),
            1,
            Some(repo_id),
        )
        .await;
        let upsert_cp = |scope: &'static str, desc: &'static str, sync_rev: i64| {
            let db = db.clone();
            async move {
                db.execute_raw(Statement::from_sql_and_values(
                    db.get_database_backend(),
                    "INSERT OR REPLACE INTO agent_checkpoint \
                     (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, description, created_at, sync_revision) \
                     VALUES ('cp-mut', 's-cp-mut', ?, ?, 'tree-1', 'meta-1', 'traces-1', ?, 200, ?)",
                    [
                        scope.to_string().into(),
                        Some(anchor_oid.to_string()).into(),
                        Some(desc.to_string()).into(),
                        sync_rev.into(),
                    ],
                ))
                .await
                .expect("upsert sqlite checkpoint");
            }
        };

        // Initial state.
        upsert_cp("temporary", "initial draft", 1).await;
        sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("initial sync");
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("stale check 0"),
            Some(false)
        );
        let d0 = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect("derive 0");
        let s0 = derive_agent_session_episodes_with_store(&sqlite_store, repo_id, 100)
            .await
            .expect("store derive 0");
        assert_eq!(d0.fingerprint, s0.fingerprint);
        assert!(d0.episodes[0].body.contains("scope: temporary"));
        assert!(d0.episodes[0].body.contains("initial draft"));
        sqlite_fps.push(d0.fingerprint.clone());

        // 1. Update ONLY `description` under the same `checkpoint_id` (same sync_revision=1).
        upsert_cp("temporary", "updated description", 1).await;
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("stale check after description update"),
            Some(true),
            "SQLite freshness must detect in-place checkpoint description update"
        );
        let d1 = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect("derive 1");
        assert_ne!(d1.fingerprint, d0.fingerprint);
        sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("resync 1");
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("fresh check 1"),
            Some(false)
        );
        let eps1 = list_episodes(&db, repo_id).await.expect("list 1");
        assert!(eps1[0].body.contains("updated description"));
        sqlite_fps.push(d1.fingerprint.clone());

        // 2. Update ONLY `scope` under the same `checkpoint_id` (same description & sync_revision=1).
        upsert_cp("committed", "updated description", 1).await;
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("stale check after scope update"),
            Some(true),
            "SQLite freshness must detect in-place checkpoint scope update"
        );
        let d2 = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect("derive 2");
        assert_ne!(d2.fingerprint, d1.fingerprint);
        sync_agent_sessions(&db, &db, repo_id, 100)
            .await
            .expect("resync 2");
        let eps2 = list_episodes(&db, repo_id).await.expect("list 2");
        assert!(eps2[0].body.contains("scope: committed"));
        sqlite_fps.push(d2.fingerprint.clone());

        // 3. Bump ONLY `sync_revision` under the same `checkpoint_id`.
        upsert_cp("committed", "updated description", 2).await;
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("stale check after sync_revision bump"),
            Some(true),
            "SQLite freshness must detect checkpoint sync_revision bump"
        );
        let d3 = derive_agent_session_episodes(&db, repo_id, 100)
            .await
            .expect("derive 3");
        let s3 = derive_agent_session_episodes_with_store(&sqlite_store, repo_id, 100)
            .await
            .expect("store derive 3");
        assert_eq!(d3.fingerprint, s3.fingerprint);
        assert_ne!(d3.fingerprint, d2.fingerprint);
        sqlite_fps.push(d3.fingerprint.clone());
        sqlite_final_body = Some(d3.episodes[0].body.clone());
        #[cfg(not(feature = "storage-redb"))]
        let _ = (&sqlite_fps, &sqlite_final_body);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                derive_agent_session_episodes_with_store, list_episodes_with_store,
                projection_is_stale_with_stores, sync_agent_sessions_with_store,
            },
            storage::{AgentCheckpointRecord, CaptureCheckpointScope, CaptureSessionState},
        };

        let (_tmp, state_store, capture_store) = setup_redb_stores().await;
        capture_store
            .upsert_session(&redb_session_record(
                "s-cp-mut",
                CaptureSessionState::Stopped,
                100,
                250,
                Some(250),
                1,
                repo_id,
            ))
            .await
            .expect("upsert redb session");

        let make_cp =
            |scope: CaptureCheckpointScope, desc: &str, sync_rev: i64| AgentCheckpointRecord {
                checkpoint_id: "cp-mut".to_string(),
                session_id: "s-cp-mut".to_string(),
                parent_checkpoint_id: None,
                scope,
                parent_commit: Some(anchor_oid.to_string()),
                tree_oid: "tree-1".to_string(),
                metadata_blob_oid: "meta-1".to_string(),
                traces_commit: "traces-1".to_string(),
                tool_use_id: None,
                subagent_session_id: None,
                description: Some(desc.to_string()),
                created_at: 200,
                sync_revision: sync_rev,
            };

        let mut redb_fps = Vec::new();

        // Initial state.
        capture_store
            .upsert_checkpoint(&make_cp(
                CaptureCheckpointScope::Temporary,
                "initial draft",
                1,
            ))
            .await
            .expect("upsert redb cp 0");
        sync_agent_sessions_with_store(state_store.as_ref(), capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 0");
        assert_eq!(
            projection_is_stale_with_stores(
                state_store.as_ref(),
                Some(capture_store.as_ref()),
                repo_id
            )
            .await
            .expect("redb fresh 0"),
            Some(false)
        );
        let r0 = derive_agent_session_episodes_with_store(capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb derive 0");
        redb_fps.push(r0.fingerprint.clone());

        // 1. Update ONLY `description` under same checkpoint_id.
        capture_store
            .upsert_checkpoint(&make_cp(
                CaptureCheckpointScope::Temporary,
                "updated description",
                1,
            ))
            .await
            .expect("upsert redb cp 1");
        assert_eq!(
            projection_is_stale_with_stores(
                state_store.as_ref(),
                Some(capture_store.as_ref()),
                repo_id
            )
            .await
            .expect("redb stale 1"),
            Some(true),
            "Redb freshness must detect in-place checkpoint description update"
        );
        let r1 = derive_agent_session_episodes_with_store(capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb derive 1");
        assert_ne!(r1.fingerprint, r0.fingerprint);
        sync_agent_sessions_with_store(state_store.as_ref(), capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 1");
        let reps1 = list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("redb list 1");
        assert!(reps1[0].body.contains("updated description"));
        redb_fps.push(r1.fingerprint.clone());

        // 2. Update ONLY `scope` under same checkpoint_id.
        capture_store
            .upsert_checkpoint(&make_cp(
                CaptureCheckpointScope::Committed,
                "updated description",
                1,
            ))
            .await
            .expect("upsert redb cp 2");
        assert_eq!(
            projection_is_stale_with_stores(
                state_store.as_ref(),
                Some(capture_store.as_ref()),
                repo_id
            )
            .await
            .expect("redb stale 2"),
            Some(true),
            "Redb freshness must detect in-place checkpoint scope update"
        );
        let r2 = derive_agent_session_episodes_with_store(capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb derive 2");
        assert_ne!(r2.fingerprint, r1.fingerprint);
        sync_agent_sessions_with_store(state_store.as_ref(), capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb sync 2");
        let reps2 = list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("redb list 2");
        assert!(reps2[0].body.contains("scope: committed"));
        redb_fps.push(r2.fingerprint.clone());

        // 3. Bump ONLY `sync_revision` under same checkpoint_id.
        capture_store
            .upsert_checkpoint(&make_cp(
                CaptureCheckpointScope::Committed,
                "updated description",
                2,
            ))
            .await
            .expect("upsert redb cp 3");
        assert_eq!(
            projection_is_stale_with_stores(
                state_store.as_ref(),
                Some(capture_store.as_ref()),
                repo_id
            )
            .await
            .expect("redb stale 3"),
            Some(true),
            "Redb freshness must detect checkpoint sync_revision bump"
        );
        let r3 = derive_agent_session_episodes_with_store(capture_store.as_ref(), repo_id, 100)
            .await
            .expect("redb derive 3");
        assert_ne!(r3.fingerprint, r2.fingerprint);
        redb_fps.push(r3.fingerprint.clone());

        if !sqlite_fps.is_empty() {
            assert_eq!(
                redb_fps, sqlite_fps,
                "SQLite and Redb fingerprints must match byte-for-byte across all checkpoint updates"
            );
        }
        if let Some(ref sql_body) = sqlite_final_body {
            assert_eq!(&r3.episodes[0].body, sql_body);
        }
    }
}

/// Codex R4 #7: single-pass bulk session + checkpoint loading via
/// `CaptureStore::list_sessions_and_checkpoints_for_memory` must match across
/// SQLite direct, `SqliteCaptureStore`, and `RedbCaptureStore` across multiple
/// sessions and multiple checkpoints per session.
#[tokio::test]
async fn bulk_session_and_checkpoint_loading_parity_across_sqlite_and_redb() {
    let repo_a = "repo-bulk-a";
    let repo_b = "repo-bulk-b";
    let oid_1 = "5555555555555555555555555555555555555555";
    let oid_2 = "6666666666666666666666666666666666666666";

    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_bulk: Option<(
        Vec<libra::storage::AgentSessionMemoryRecord>,
        Vec<libra::storage::AgentCheckpointMemoryRecord>,
    )> = None;
    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_episodes: Option<Vec<libra::internal::ai::memory::Episode>> = None;
    #[allow(unused_mut, unused_variables, unused_assignments)]
    let mut sqlite_fp: Option<String> = None;

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                derive_agent_session_episodes, derive_agent_session_episodes_with_store,
            },
            storage::{CaptureStore as _, SqliteCaptureStore},
        };
        use sea_orm::{ConnectionTrait, Statement};

        let db = setup_sqlite_session_db().await;
        // 5 sessions: emitting with multiple cps, emitting with 0 cps, quarantined, active, other repo.
        insert_sqlite_session(
            &db,
            "s-multi",
            "claude_code",
            "stopped",
            100,
            300,
            Some(300),
            2,
            Some(repo_a),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-empty",
            "claude_code",
            "stopped",
            200,
            250,
            Some(250),
            1,
            Some(repo_a),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-quar",
            "claude_code",
            "quarantined",
            150,
            280,
            None,
            1,
            Some(repo_a),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-active",
            "claude_code",
            "active",
            400,
            410,
            None,
            1,
            Some(repo_a),
        )
        .await;
        insert_sqlite_session(
            &db,
            "s-other",
            "claude_code",
            "stopped",
            500,
            550,
            Some(550),
            1,
            Some(repo_b),
        )
        .await;

        let insert_cp = |cp_id: &'static str,
                         sid: &'static str,
                         scope: &'static str,
                         parent: Option<&'static str>,
                         desc: Option<&'static str>,
                         created_at: i64,
                         sync_rev: i64| {
            let db = db.clone();
            async move {
                db.execute_raw(Statement::from_sql_and_values(
                    db.get_database_backend(),
                    "INSERT INTO agent_checkpoint \
                     (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, description, created_at, sync_revision) \
                     VALUES (?, ?, ?, ?, 'tree-oid', 'meta-oid', 'traces-oid', ?, ?, ?)",
                    [
                        cp_id.to_string().into(),
                        sid.to_string().into(),
                        scope.to_string().into(),
                        parent.map(str::to_string).into(),
                        desc.map(str::to_string).into(),
                        created_at.into(),
                        sync_rev.into(),
                    ],
                ))
                .await
                .expect("insert sqlite cp");
            }
        };
        insert_cp(
            "cp-2",
            "s-multi",
            "committed",
            Some(oid_2),
            Some("final"),
            290,
            3,
        )
        .await;
        insert_cp(
            "cp-1",
            "s-multi",
            "temporary",
            Some(oid_1),
            Some("draft"),
            210,
            1,
        )
        .await;
        insert_cp(
            "cp-q",
            "s-quar",
            "subagent",
            None,
            Some("aborted work"),
            270,
            2,
        )
        .await;
        insert_cp(
            "cp-other",
            "s-other",
            "committed",
            Some(oid_1),
            Some("other repo"),
            540,
            1,
        )
        .await;

        let sqlite_store = SqliteCaptureStore::from_connection(db.clone(), false);
        let bulk = sqlite_store
            .list_sessions_and_checkpoints_for_memory()
            .await
            .expect("sqlite bulk load");
        assert_eq!(bulk.0.len(), 5);
        assert_eq!(bulk.1.len(), 4);

        let direct = derive_agent_session_episodes(&db, repo_a, 100)
            .await
            .expect("sqlite direct derive");
        let via_store = derive_agent_session_episodes_with_store(&sqlite_store, repo_a, 100)
            .await
            .expect("sqlite store derive");
        assert_eq!(direct.episodes, via_store.episodes);
        assert_eq!(direct.fingerprint, via_store.fingerprint);
        assert_eq!(direct.episodes.len(), 3);

        sqlite_bulk = Some(bulk);
        sqlite_episodes = Some(direct.episodes);
        sqlite_fp = Some(direct.fingerprint);
        #[cfg(not(feature = "storage-redb"))]
        let _ = (&sqlite_bulk, &sqlite_episodes, &sqlite_fp);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::derive_agent_session_episodes_with_store,
            storage::{AgentCheckpointRecord, CaptureCheckpointScope, CaptureSessionState},
        };

        let (_tmp, _state_store, capture_store) = setup_redb_stores().await;
        capture_store
            .upsert_session(&redb_session_record(
                "s-multi",
                CaptureSessionState::Stopped,
                100,
                300,
                Some(300),
                2,
                repo_a,
            ))
            .await
            .expect("redb s-multi");
        capture_store
            .upsert_session(&redb_session_record(
                "s-empty",
                CaptureSessionState::Stopped,
                200,
                250,
                Some(250),
                1,
                repo_a,
            ))
            .await
            .expect("redb s-empty");
        capture_store
            .upsert_session(&redb_session_record(
                "s-quar",
                CaptureSessionState::Quarantined,
                150,
                280,
                None,
                1,
                repo_a,
            ))
            .await
            .expect("redb s-quar");
        capture_store
            .upsert_session(&redb_session_record(
                "s-active",
                CaptureSessionState::Active,
                400,
                410,
                None,
                1,
                repo_a,
            ))
            .await
            .expect("redb s-active");
        capture_store
            .upsert_session(&redb_session_record(
                "s-other",
                CaptureSessionState::Stopped,
                500,
                550,
                Some(550),
                1,
                repo_b,
            ))
            .await
            .expect("redb s-other");

        let make_cp = |cp_id: &str,
                       sid: &str,
                       scope: CaptureCheckpointScope,
                       parent: Option<&str>,
                       desc: Option<&str>,
                       created_at: i64,
                       sync_rev: i64| AgentCheckpointRecord {
            checkpoint_id: cp_id.to_string(),
            session_id: sid.to_string(),
            parent_checkpoint_id: None,
            scope,
            parent_commit: parent.map(str::to_string),
            tree_oid: "tree-oid".to_string(),
            metadata_blob_oid: "meta-oid".to_string(),
            traces_commit: "traces-oid".to_string(),
            tool_use_id: None,
            subagent_session_id: None,
            description: desc.map(str::to_string),
            created_at,
            sync_revision: sync_rev,
        };
        capture_store
            .upsert_checkpoint(&make_cp(
                "cp-2",
                "s-multi",
                CaptureCheckpointScope::Committed,
                Some(oid_2),
                Some("final"),
                290,
                3,
            ))
            .await
            .expect("redb cp-2");
        capture_store
            .upsert_checkpoint(&make_cp(
                "cp-1",
                "s-multi",
                CaptureCheckpointScope::Temporary,
                Some(oid_1),
                Some("draft"),
                210,
                1,
            ))
            .await
            .expect("redb cp-1");
        capture_store
            .upsert_checkpoint(&make_cp(
                "cp-q",
                "s-quar",
                CaptureCheckpointScope::Subagent,
                None,
                Some("aborted work"),
                270,
                2,
            ))
            .await
            .expect("redb cp-q");
        capture_store
            .upsert_checkpoint(&make_cp(
                "cp-other",
                "s-other",
                CaptureCheckpointScope::Committed,
                Some(oid_1),
                Some("other repo"),
                540,
                1,
            ))
            .await
            .expect("redb cp-other");

        let redb_bulk = capture_store
            .list_sessions_and_checkpoints_for_memory()
            .await
            .expect("redb bulk load");
        assert_eq!(redb_bulk.0.len(), 5);
        assert_eq!(redb_bulk.1.len(), 4);

        let redb_derived =
            derive_agent_session_episodes_with_store(capture_store.as_ref(), repo_a, 100)
                .await
                .expect("redb derive");
        assert_eq!(redb_derived.episodes.len(), 3);

        if let Some(ref sql_bulk) = sqlite_bulk {
            assert_eq!(
                &redb_bulk, sql_bulk,
                "SQLite and Redb bulk memory session/checkpoint records must match identically"
            );
        }
        if let Some(ref sql_eps) = sqlite_episodes {
            assert_eq!(
                &redb_derived.episodes, sql_eps,
                "SQLite and Redb bulk-derived episodes must match byte-for-byte"
            );
        }
        if let Some(ref sql_fp) = sqlite_fp {
            assert_eq!(
                &redb_derived.fingerprint, sql_fp,
                "SQLite and Redb bulk-derived fingerprints must match identically"
            );
        }
    }
}
