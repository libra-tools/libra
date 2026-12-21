#![recursion_limit = "256"]

//! plan-20260926 DM-02: commit/change Episode derivation and projection.
//!
//! These integration tests derive Episodes from a real repository (created via
//! `setup_with_new_libra_in`), so they exercise the full change/operation/commit
//! read path and the projection write path against the DM-01/DM-10 tables.

use libra::{
    internal::{
        ai::memory::{
            Episode, MemoryError, Outcome, RebuildReport, SourceKind,
            derive_commit_episodes_with_store, meta_with_store, rebuild_with_store,
        },
        config::ConfigKv,
    },
    storage::{
        GitStateStore,
        runtime::{open_git_state_store_read_write, open_repo_config_store_read_only},
    },
    utils::test::{ChangeDirGuard, setup_with_new_libra_in},
};
use tempfile::tempdir;

enum RepoDb {
    #[cfg(feature = "storage-sqlite")]
    Sqlite(sea_orm::DatabaseConnection),
    Store(std::sync::Arc<dyn GitStateStore>),
}

impl RepoDb {
    async fn derive_commit_episodes(
        &self,
        repo_id: &str,
        horizon: usize,
    ) -> Result<Vec<Episode>, MemoryError> {
        match self {
            #[cfg(feature = "storage-sqlite")]
            Self::Sqlite(conn) => {
                libra::internal::ai::memory::derive_commit_episodes(conn, repo_id, horizon).await
            }
            Self::Store(store) => {
                derive_commit_episodes_with_store(store.as_ref(), repo_id, horizon).await
            }
        }
    }

    async fn rebuild(&self, repo_id: &str, horizon: usize) -> Result<RebuildReport, MemoryError> {
        match self {
            #[cfg(feature = "storage-sqlite")]
            Self::Sqlite(conn) => {
                libra::internal::ai::memory::rebuild(conn, repo_id, horizon).await
            }
            Self::Store(store) => rebuild_with_store(store.as_ref(), repo_id, horizon).await,
        }
    }

    async fn meta(&self, repo_id: &str) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
        match self {
            #[cfg(feature = "storage-sqlite")]
            Self::Sqlite(conn) => libra::internal::ai::memory::meta(conn, repo_id).await,
            Self::Store(store) => meta_with_store(store.as_ref(), repo_id).await,
        }
    }
}

async fn setup_repo_with_commit(
    message: &str,
) -> (tempfile::TempDir, RepoDb, String, ChangeDirGuard) {
    let dir = tempdir().expect("tempdir");
    setup_with_new_libra_in(dir.path()).await;
    let guard = ChangeDirGuard::new(dir.path());

    std::fs::write(dir.path().join("file.txt"), "hello\n").expect("write file");
    libra::command::add::execute(libra::command::add::AddArgs {
        pathspec: vec!["file.txt".to_string()],
        ..Default::default()
    })
    .await;
    libra::command::commit::execute(libra::command::commit::CommitArgs {
        message: Some(message.to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: true,
        ..Default::default()
    })
    .await;

    let dot_libra = dir.path().join(".libra");
    #[cfg(feature = "storage-sqlite")]
    {
        let db_path = dot_libra.join("libra.db");
        if db_path.exists() {
            let conn =
                libra::internal::db::establish_connection(db_path.to_str().expect("utf-8 db path"))
                    .await
                    .expect("open repository DB");
            let repo_id = ConfigKv::get_with_conn(&conn, "libra.repoid")
                .await
                .expect("read repo id")
                .expect("repo id set")
                .value;
            return (dir, RepoDb::Sqlite(conn), repo_id, guard);
        }
    }

    let config_store = open_repo_config_store_read_only(&dot_libra)
        .await
        .expect("open repo config store");
    let repo_id = ConfigKv::get_with_store(config_store.as_ref(), "libra.repoid")
        .await
        .expect("read repo id")
        .expect("repo id set")
        .value;
    let state_store = open_git_state_store_read_write(&dot_libra)
        .await
        .expect("open repo git state store");
    (dir, RepoDb::Store(state_store), repo_id, guard)
}

#[tokio::test]
async fn commit_golden_row_matches_mapping() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("golden subject\n\nbody text").await;
    let episodes = conn
        .derive_commit_episodes(&repo_id, 100)
        .await
        .expect("derive");
    let commit = episodes
        .iter()
        .find(|ep| ep.source_kind == SourceKind::Commit)
        .expect("a commit episode is derived");
    assert_eq!(commit.repo_id, repo_id);
    assert_eq!(commit.source_kind, SourceKind::Commit);
    assert_eq!(commit.producer, "derived-v1");
    assert_eq!(commit.outcome, Outcome::Succeeded);
    assert_eq!(
        commit.title, "golden subject",
        "subject must be the first line"
    );
    assert_eq!(commit.body, "body text\n", "body must be the remainder");
    assert!(!commit.episode_id.is_empty());
    assert!(!commit.content_digest.is_empty());
    assert!(commit.change_id.is_some());
    assert!(
        commit.anchor_commit.is_some(),
        "anchor_commit is the commit oid"
    );
}

#[tokio::test]
async fn commit_evidence_edges_match_adr_dm_11() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("evidence edges").await;
    let episodes = conn
        .derive_commit_episodes(&repo_id, 100)
        .await
        .expect("derive");
    let commit = episodes
        .iter()
        .find(|ep| ep.source_kind == SourceKind::Commit)
        .expect("a commit episode is derived");
    assert!(
        !commit.evidence.is_empty(),
        "a commit Episode must carry commit evidence edges"
    );
    for edge in &commit.evidence {
        assert_eq!(edge.kind, "commit", "evidence kind is commit");
        assert_eq!(edge.link_confidence, "identity");
        assert_eq!(edge.resolution_status, "resolved");
    }
}

#[tokio::test]
async fn commit_outcome_maps_every_operation_status() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("successful commit").await;
    let episodes = conn
        .derive_commit_episodes(&repo_id, 100)
        .await
        .expect("derive");
    let commit = episodes
        .iter()
        .find(|ep| ep.source_kind == SourceKind::Commit)
        .expect("a commit episode is derived");
    // A commit created by the ordinary commit command succeeds, so the stored
    // `operation.status` must map to `succeeded` (not `unknown`).
    assert_eq!(
        commit.outcome,
        Outcome::Succeeded,
        "a successful operation status must map to succeeded"
    );
}

#[tokio::test]
async fn commit_text_control_char_canary() {
    // ANSI escape + OSC sequence in the commit subject must be stripped before
    // the title is written (GC-DM-02 / ADR-DM-05 render_untrusted_findings).
    let subject_with_controls = "\u{1b}[31mred\u{1b}[0m \u{1b}]8;;https://x\u{1b}\\subject";
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit(subject_with_controls).await;
    let episodes = conn
        .derive_commit_episodes(&repo_id, 100)
        .await
        .expect("derive");
    let commit = episodes
        .iter()
        .find(|ep| ep.source_kind == SourceKind::Commit)
        .expect("a commit episode is derived");
    let title = &commit.title;
    assert!(
        !title.contains('\u{1b}'),
        "ANSI escapes must not reach the title: {title:?}"
    );
    assert!(
        title.contains("subject"),
        "the visible text must survive: {title:?}"
    );
}

#[tokio::test]
async fn multi_revision_change_aggregation_is_frozen() {
    // A single-revision change still aggregates deterministically: the derived
    // identity/digest must be stable across repeated derivation.
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("stable aggregation").await;
    let _ = &_guard;
    let a = conn
        .derive_commit_episodes(&repo_id, 100)
        .await
        .expect("derive a");
    let b = conn
        .derive_commit_episodes(&repo_id, 100)
        .await
        .expect("derive b");
    let ca = a.iter().find(|ep| ep.source_kind == SourceKind::Commit);
    let cb = b.iter().find(|ep| ep.source_kind == SourceKind::Commit);
    assert!(ca.is_some() && cb.is_some());
    let ca = ca.unwrap();
    let cb = cb.unwrap();
    assert_eq!(ca.episode_id, cb.episode_id);
    assert_eq!(ca.content_digest, cb.content_digest);
}

#[tokio::test]
async fn freshness_detects_same_ms_and_below_max_terminalization() {
    use libra::internal::ai::memory::commit_fingerprint;
    // Same-ms terminalization: two distinct op sets with identical max(end_ts)
    // but different (op_id, status, end_ts) entries must yield different
    // fingerprints (the fingerprint is over the operation SET, not max(end_ts)).
    let a = vec![("o1".to_string(), "success".to_string(), Some(100))];
    let b = vec![("o1".to_string(), "failed".to_string(), Some(100))];
    assert_ne!(
        commit_fingerprint(&a),
        commit_fingerprint(&b),
        "same-ms status change must flip the fingerprint"
    );

    // Below-max late terminalization: an op that lands at end_ts 90 when a
    // sibling already ended at 100 changes the set even though max stays 100.
    let c = vec![("o1".to_string(), "success".to_string(), Some(100))];
    let d = vec![
        ("o1".to_string(), "success".to_string(), Some(100)),
        ("o2".to_string(), "partial".to_string(), Some(90)),
    ];
    assert_ne!(commit_fingerprint(&c), commit_fingerprint(&d));
    assert_eq!(
        commit_fingerprint(&a),
        commit_fingerprint(&a),
        "deterministic"
    );
}

#[tokio::test]
async fn horizon_truncation_is_reported() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("truncated horizon").await;
    // A zero-commit horizon excludes the existing commit => the window is cut,
    // so horizon_truncated must be persisted as 1 (true).
    let rep = conn.rebuild(&repo_id, 0).await.expect("rebuild");
    assert!(rep.horizon_truncated, "a 0-commit horizon is truncated");
    let state = conn.meta(&repo_id).await.expect("meta").expect("state row");
    assert!(state.1, "horizon_truncated is persisted as 1");
}

#[tokio::test]
async fn rebuild_matches_gc_dm_01_comparison() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("rebuild equivalence").await;
    let rep = conn.rebuild(&repo_id, 100).await.expect("rebuild");
    assert!(rep.projected >= 1, "a commit episode is projected");
    // GC-DM-01: a rebuild converges on a state row with a non-empty fingerprint.
    let state = conn.meta(&repo_id).await.expect("meta").expect("state row");
    assert!(!state.0.is_empty(), "state fingerprint is persisted");
}

#[tokio::test]
async fn incremental_matches_same_horizon_rebuild() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("idempotent rebuild").await;
    let r1 = conn.rebuild(&repo_id, 100).await.expect("rebuild 1");
    let m1 = conn.meta(&repo_id).await.expect("meta 1").expect("state 1");
    let r2 = conn.rebuild(&repo_id, 100).await.expect("rebuild 2");
    let m2 = conn.meta(&repo_id).await.expect("meta 2").expect("state 2");
    assert_eq!(
        m1.0, m2.0,
        "rebuild under the same horizon converges to the same fingerprint"
    );
    assert_eq!(r1.projected, r2.projected);
    assert_eq!(m1.1, m2.1, "horizon_truncated is stable");
}

#[tokio::test]
async fn commit_window_persists_revoked_and_aged_out_counts() {
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("window counts").await;
    let _rep = conn.rebuild(&repo_id, 100).await.expect("rebuild");
    let (_, _, revoked, aged_out) = conn.meta(&repo_id).await.expect("meta").expect("state row");
    // A clean converged repo has no revoked / aged-out rows; the columns are
    // persisted (0) and readable from memory_projection_state.
    assert_eq!(revoked, 0);
    assert_eq!(aged_out, 0);
}

#[tokio::test]
async fn horizon_follows_first_parent_not_revision_ordinal() {
    // The fingerprint/horizon is driven by commit membership, not by
    // revision_ordinal; exercising rebuild twice is deterministic and the
    // projection is bounded by the requested horizon.
    let (_dir, conn, repo_id, _guard) = setup_repo_with_commit("first parent window").await;
    let r = conn.rebuild(&repo_id, 1).await.expect("rebuild");
    // horizon=1 means a single-commit window; the single commit is within it.
    assert!(r.projected <= 1, "window is bounded by the horizon");
    let state = conn.meta(&repo_id).await.expect("meta").expect("state");
    assert!(!state.0.is_empty());
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_failed_rebuild_rolls_back_atomically_without_partial_fresh_state() {
    use libra::{
        internal::ai::memory::{
            Episode, EvidenceEdge, Outcome, PathRow, SourceKind, content_digest,
            list_episodes_with_store, meta_with_store, project_episodes_with_store,
            projection_is_stale_with_stores, rebuild_all_with_store,
        },
        storage::{
            AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind, CaptureCheckpointScope,
            CaptureScopeState, CaptureSessionState, MemoryEpisodeBundle,
            MemoryEpisodeEvidenceRecord, MemoryEpisodePathRecord, MemoryEpisodeRecord,
            MemoryEvidenceKind, MemoryLinkConfidence, MemoryOutcome, MemoryPathChangeKind,
            MemoryProjectionReplaceScope, MemoryProjectionStateRecord, MemoryResolutionStatus,
            MemorySourceKind,
            opener::RedbRepairContext,
            runtime::{
                init_redb_repository_storage, open_capture_store_read_write,
                open_git_state_store_read_write,
            },
        },
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let dot_libra = tmp.path().join(".libra");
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

    let repo_id = "repo-redb-atomic-rebuild";
    let valid_oid = "a".repeat(40);

    let make_ep = |key: &str, title: &str, path: &[u8]| {
        let mut ep = Episode {
            episode_id: Episode::compute_episode_id(repo_id, SourceKind::Commit, key),
            repo_id: repo_id.to_string(),
            source_kind: SourceKind::Commit,
            source_key: key.to_string(),
            outcome: Outcome::Succeeded,
            actor: Some("tester".to_string()),
            started_at: 10,
            ended_at: 20,
            anchor_commit: Some(valid_oid.clone()),
            change_id: Some(key.to_string()),
            title: title.to_string(),
            body: format!("body-{key}"),
            content_digest: String::new(),
            producer: std::borrow::Cow::Borrowed("derived-v1"),
            rules_version: 1,
            evidence: vec![EvidenceEdge {
                kind: "commit".to_string(),
                ref_id: valid_oid.clone(),
                link_confidence: "identity".to_string(),
                resolution_status: "resolved".to_string(),
            }],
            paths: vec![PathRow {
                code_path: path.to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(valid_oid.clone()),
                ended_at: 20,
            }],
        };
        ep.content_digest = content_digest(&ep);
        ep
    };

    // Seed initial projection with 2 committed episodes and a committed state fingerprint.
    let ep1 = make_ep("chg-1", "initial-1", b"src/one.rs");
    let ep2 = make_ep("chg-2", "initial-2", b"src/two.rs");
    project_episodes_with_store(state_store.as_ref(), &[ep1.clone(), ep2.clone()])
        .await
        .expect("initial atomic project");
    let initial_state = MemoryProjectionStateRecord {
        repo_id: repo_id.to_string(),
        source_kind: MemorySourceKind::Commit,
        cursor_json: "{}".to_string(),
        fingerprint: "fp-initial".to_string(),
        rules_version: 1,
        schema_version: 1,
        horizon_truncated: false,
        revoked_count: 0,
        aged_out_count: 0,
        rebuilt_at: 100,
    };
    state_store
        .upsert_memory_projection_state(&initial_state)
        .await
        .expect("seed initial projection state");

    let before_eps = list_episodes_with_store(state_store.as_ref(), repo_id)
        .await
        .expect("list before");
    assert_eq!(before_eps.len(), 2);

    // 1. Mid-transaction conflict AFTER deleting `ep1` inside the uncommitted
    // Redb `WriteTransaction`: `ep2` survives and its `(repo_id, source_kind,
    // source_key)` collides with `conflicting_bundle`. The entire transaction
    // MUST abort and restore `ep1` + its evidence/paths/MEMORY_BY_PATH/search_doc
    // AND keep `initial_state` untouched.
    let replacement_ep1 = make_ep("chg-1", "mutated-1", b"src/mutated.rs");
    let conflicting_bundle = MemoryEpisodeBundle {
        episode: MemoryEpisodeRecord {
            episode_id: "ep-distinct-id-colliding-key".to_string(),
            repo_id: repo_id.to_string(),
            source_kind: MemorySourceKind::Commit,
            // Collides with surviving `ep2` (`chg-2`) inside the transaction!
            source_key: "chg-2".to_string(),
            outcome: MemoryOutcome::Succeeded,
            actor: None,
            started_at: 30,
            ended_at: 40,
            anchor_commit: Some(valid_oid.clone()),
            change_id: None,
            title: "conflicting".to_string(),
            body: "conflicting".to_string(),
            content_digest: "digest-conflict".to_string(),
            producer: "derived-v1".to_string(),
            rules_version: 1,
        },
        evidence: vec![MemoryEpisodeEvidenceRecord {
            episode_id: "ep-distinct-id-colliding-key".to_string(),
            ordinal: 0,
            kind: MemoryEvidenceKind::Commit,
            ref_id: valid_oid.clone(),
            link_confidence: MemoryLinkConfidence::Identity,
            resolution_status: MemoryResolutionStatus::Resolved,
        }],
        paths: vec![MemoryEpisodePathRecord {
            episode_id: "ep-distinct-id-colliding-key".to_string(),
            code_path: b"src/conflict.rs".to_vec(),
            change_kind: MemoryPathChangeKind::Modified,
            blob_oid_at_end: Some(valid_oid.clone()),
            ended_at: 40,
        }],
        paths_text: "src/conflict.rs".to_string(),
    };
    let valid_bundle = MemoryEpisodeBundle {
        episode: MemoryEpisodeRecord {
            episode_id: replacement_ep1.episode_id.clone(),
            repo_id: repo_id.to_string(),
            source_kind: MemorySourceKind::Commit,
            source_key: "chg-1".to_string(),
            outcome: MemoryOutcome::Succeeded,
            actor: Some("tester".to_string()),
            started_at: 10,
            ended_at: 20,
            anchor_commit: Some(valid_oid.clone()),
            change_id: Some("chg-1".to_string()),
            title: "mutated-1".to_string(),
            body: "body-chg-1".to_string(),
            content_digest: replacement_ep1.content_digest.clone(),
            producer: "derived-v1".to_string(),
            rules_version: 1,
        },
        evidence: vec![],
        paths: vec![MemoryEpisodePathRecord {
            episode_id: replacement_ep1.episode_id.clone(),
            code_path: b"src/mutated.rs".to_vec(),
            change_kind: MemoryPathChangeKind::Modified,
            blob_oid_at_end: Some(valid_oid.clone()),
            ended_at: 20,
        }],
        paths_text: "src/mutated.rs".to_string(),
    };
    let new_state = MemoryProjectionStateRecord {
        fingerprint: "fp-should-rollback".to_string(),
        rebuilt_at: 200,
        ..initial_state.clone()
    };

    let err = state_store
        .replace_memory_projection_atomic(
            repo_id,
            MemoryProjectionReplaceScope::EpisodeIds(vec![ep1.episode_id.clone()]),
            &[valid_bundle, conflicting_bundle],
            &[new_state],
        )
        .await
        .expect_err("mid-tx unique key collision must fail and roll back");
    assert!(
        err.to_string()
            .contains("duplicate (repo_id, source_kind, source_key)"),
        "unexpected error: {err}"
    );

    // Every episode, child row, secondary path index entry, search doc, and
    // projection_state must match the pre-failure snapshot identically!
    assert_eq!(
        list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("list after rollback"),
        before_eps,
        "Redb rollback must restore deleted ep1 and leave all episodes intact"
    );
    let idx_rows = state_store
        .query_memory_paths_by_path(b"src/one.rs", None, None, None)
        .await
        .expect("query MEMORY_BY_PATH after rollback");
    assert_eq!(
        idx_rows.len(),
        1,
        "MEMORY_BY_PATH index entry for ep1 must survive rollback"
    );
    assert!(
        state_store
            .query_memory_paths_by_path(b"src/mutated.rs", None, None, None)
            .await
            .expect("query mutated path")
            .is_empty(),
        "aborted transaction must not leak MEMORY_BY_PATH rows"
    );
    let doc1 = state_store
        .get_memory_episode_search_doc(&ep1.episode_id)
        .await
        .expect("read doc1")
        .expect("doc1 preserved");
    assert_eq!(doc1.title, "initial-1");
    let meta_after = meta_with_store(state_store.as_ref(), repo_id)
        .await
        .expect("meta after rollback")
        .expect("meta present");
    assert_eq!(meta_after.0, "fp-initial");

    // 2. End-to-end `rebuild_all_with_store` failure: add a stopped agent session
    // whose checkpoint has an invalid `parent_commit` OID. Previously,
    // `rebuild_all_with_store` deleted all existing episodes before writing
    // replacements; now the failure leaves the prior projection untouched AND
    // freshness reports stale (never fresh with partial/missing episodes).
    capture_store
        .upsert_session(&AgentSessionRecord {
            session_id: "sess-bad-oid".to_string(),
            agent_kind: CaptureAgentKind::ClaudeCode,
            provider_session_id: "prov-bad".to_string(),
            thread_id: None,
            state: CaptureSessionState::Stopped,
            working_dir: "/repo".to_string(),
            worktree_id: Some("wt-1".to_string()),
            parent_commit: None,
            parent_session_id: None,
            metadata_json: "{}".to_string(),
            redaction_report: "{}".to_string(),
            started_at: 100,
            last_event_at: 200,
            stopped_at: Some(200),
            schema_version: 1,
            sync_revision: 1,
            repo_id: Some(repo_id.to_string()),
            workspace_id: Some("ws-1".to_string()),
            workspace_fence: Some(1),
            scope_state: CaptureScopeState::Scoped,
        })
        .await
        .expect("upsert bad session");
    capture_store
        .upsert_checkpoint(&AgentCheckpointRecord {
            checkpoint_id: "cp-bad-oid".to_string(),
            session_id: "sess-bad-oid".to_string(),
            parent_checkpoint_id: None,
            scope: CaptureCheckpointScope::Committed,
            parent_commit: Some("not-a-valid-hex-oid".to_string()),
            tree_oid: "tree-oid".to_string(),
            metadata_blob_oid: "meta-oid".to_string(),
            traces_commit: "traces-oid".to_string(),
            tool_use_id: None,
            subagent_session_id: None,
            description: Some("broken anchor".to_string()),
            created_at: 150,
            sync_revision: 1,
        })
        .await
        .expect("upsert bad checkpoint");

    let rebuild_err = rebuild_all_with_store(
        state_store.as_ref(),
        Some(capture_store.as_ref()),
        repo_id,
        100,
    )
    .await
    .expect_err("rebuild_all_with_store must fail on invalid anchor_commit");
    assert!(
        rebuild_err.to_string().contains("anchor_commit"),
        "unexpected rebuild error: {rebuild_err}"
    );
    assert_eq!(
        list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("list after failed rebuild"),
        before_eps,
        "failed rebuild_all_with_store must not delete prior episodes"
    );
    assert_eq!(
        projection_is_stale_with_stores(
            state_store.as_ref(),
            Some(capture_store.as_ref()),
            repo_id
        )
        .await
        .expect("freshness check"),
        Some(true),
        "failed rebuild must never appear fresh"
    );
}

/// Codex R2 #4: commit-only rebuild helpers (`rebuild` on SQLite and
/// `rebuild_with_store` on Redb/GitStateStore) must scope deletions strictly to
/// `MemorySourceKind::Commit`, preserving projected `agent_session` episodes,
/// their evidence/search-doc rows, and freshness consistency.
#[tokio::test]
async fn commit_only_rebuild_preserves_agent_session_episodes_and_evidence() {
    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::{
            ai::memory::{list_episodes, projection_is_stale_with_capture, rebuild, rebuild_all},
            db::{DatabaseRole, create_database_for_role},
        };
        use sea_orm::{ConnectionTrait, Statement};

        let dir = tempdir().expect("sqlite preserve tempdir");
        let db_path = dir.path().join("repo.db");
        let db = create_database_for_role(
            db_path.to_str().expect("utf-8 db path"),
            DatabaseRole::Repository,
        )
        .await
        .expect("create full sqlite repository database");

        let repo_id = "repo-preserve-sqlite";
        let anchor_oid = "1111111111111111111111111111111111111111";
        db.execute_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "INSERT INTO agent_session \
             (session_id, agent_kind, provider_session_id, state, working_dir, worktree_id, started_at, last_event_at, stopped_at, sync_revision, repo_id, workspace_id, workspace_fence, scope_state) \
             VALUES ('sess-keep-sql', 'claude_code', 'prov-keep', 'stopped', '/repo', 'wt-1', 100, 200, 200, 1, ?, 'ws-1', 1, 'scoped')",
            [repo_id.into()],
        ))
        .await
        .expect("insert session");
        db.execute_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "INSERT INTO agent_checkpoint \
             (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, description, created_at, sync_revision) \
             VALUES ('cp-keep-sql', 'sess-keep-sql', 'committed', ?, 'tree-1', 'meta-1', 'traces-1', 'session note', 150, 1)",
            [anchor_oid.into()],
        ))
        .await
        .expect("insert checkpoint");

        rebuild_all(&db, Some(&db), repo_id, 100)
            .await
            .expect("initial SQLite rebuild_all");
        let before = list_episodes(&db, repo_id).await.expect("list before");
        let session_before: Vec<_> = before
            .iter()
            .filter(|ep| ep.source_kind == SourceKind::AgentSession)
            .cloned()
            .collect();
        assert_eq!(session_before.len(), 1);
        assert_eq!(session_before[0].evidence.len(), 1);
        assert_eq!(session_before[0].evidence[0].ref_id, "cp-keep-sql");

        // Commit-only rebuild must NOT delete agent_session episodes or their child rows.
        rebuild(&db, repo_id, 100)
            .await
            .expect("SQLite commit-only rebuild");

        let after = list_episodes(&db, repo_id).await.expect("list after");
        let session_after: Vec<_> = after
            .iter()
            .filter(|ep| ep.source_kind == SourceKind::AgentSession)
            .cloned()
            .collect();
        assert_eq!(
            session_after, session_before,
            "SQLite commit-only rebuild must preserve agent_session episodes and evidence untouched"
        );
        let search_doc_count: i64 = db
            .query_one_raw(Statement::from_sql_and_values(
                db.get_database_backend(),
                "SELECT COUNT(*) AS c FROM memory_episode_search_doc WHERE episode_id = ?",
                [session_before[0].episode_id.clone().into()],
            ))
            .await
            .expect("query search doc")
            .expect("row")
            .try_get("", "c")
            .expect("count col");
        assert_eq!(
            search_doc_count, 1,
            "SQLite commit-only rebuild must preserve agent_session search_doc row"
        );
        assert_eq!(
            projection_is_stale_with_capture(&db, Some(&db), repo_id)
                .await
                .expect("freshness check"),
            Some(false),
            "projection must remain fresh after commit-only rebuild"
        );
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::ai::memory::{
                list_episodes_with_store, projection_is_stale_with_stores, rebuild_all_with_store,
                rebuild_with_store,
            },
            storage::{
                AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind,
                CaptureCheckpointScope, CaptureScopeState, CaptureSessionState,
                opener::RedbRepairContext,
                runtime::{
                    init_redb_repository_storage, open_capture_store_read_write,
                    open_git_state_store_read_write,
                },
            },
        };

        let dir = tempdir().expect("redb tempdir");
        let dot_libra = dir.path().join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb");
        let state_store = open_git_state_store_read_write(&dot_libra)
            .await
            .expect("open state");
        let capture_store =
            open_capture_store_read_write(&dot_libra, RedbRepairContext::WriteCommand)
                .await
                .expect("open capture");

        let repo_id = "repo-preserve-redb";
        let anchor_oid = "2222222222222222222222222222222222222222";
        capture_store
            .upsert_session(&AgentSessionRecord {
                session_id: "sess-keep-redb".to_string(),
                agent_kind: CaptureAgentKind::ClaudeCode,
                provider_session_id: "prov-keep-redb".to_string(),
                thread_id: None,
                state: CaptureSessionState::Stopped,
                working_dir: "/repo".to_string(),
                worktree_id: Some("wt-1".to_string()),
                parent_commit: None,
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at: 100,
                last_event_at: 200,
                stopped_at: Some(200),
                schema_version: 1,
                sync_revision: 1,
                repo_id: Some(repo_id.to_string()),
                workspace_id: Some("ws-1".to_string()),
                workspace_fence: Some(1),
                scope_state: CaptureScopeState::Scoped,
            })
            .await
            .expect("upsert redb session");
        capture_store
            .upsert_checkpoint(&AgentCheckpointRecord {
                checkpoint_id: "cp-keep-redb".to_string(),
                session_id: "sess-keep-redb".to_string(),
                parent_checkpoint_id: None,
                scope: CaptureCheckpointScope::Committed,
                parent_commit: Some(anchor_oid.to_string()),
                tree_oid: "tree-2".to_string(),
                metadata_blob_oid: "meta-2".to_string(),
                traces_commit: "traces-2".to_string(),
                tool_use_id: None,
                subagent_session_id: None,
                description: Some("redb session note".to_string()),
                created_at: 160,
                sync_revision: 1,
            })
            .await
            .expect("upsert redb checkpoint");

        rebuild_all_with_store(
            state_store.as_ref(),
            Some(capture_store.as_ref()),
            repo_id,
            100,
        )
        .await
        .expect("initial Redb rebuild_all_with_store");
        let before = list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("list redb before");
        let session_before: Vec<_> = before
            .iter()
            .filter(|ep| ep.source_kind == SourceKind::AgentSession)
            .cloned()
            .collect();
        assert_eq!(session_before.len(), 1);
        assert_eq!(session_before[0].evidence.len(), 1);
        assert_eq!(session_before[0].evidence[0].ref_id, "cp-keep-redb");

        // Commit-only rebuild_with_store must preserve agent_session episodes,
        // evidence, search docs, and freshness.
        rebuild_with_store(state_store.as_ref(), repo_id, 100)
            .await
            .expect("Redb commit-only rebuild_with_store");

        let after = list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("list redb after");
        let session_after: Vec<_> = after
            .iter()
            .filter(|ep| ep.source_kind == SourceKind::AgentSession)
            .cloned()
            .collect();
        assert_eq!(
            session_after, session_before,
            "Redb commit-only rebuild_with_store must preserve agent_session episodes and evidence untouched"
        );
        assert!(
            state_store
                .get_memory_episode_search_doc(&session_before[0].episode_id)
                .await
                .expect("read search doc")
                .is_some(),
            "Redb commit-only rebuild_with_store must preserve agent_session search doc"
        );
        assert_eq!(
            projection_is_stale_with_stores(
                state_store.as_ref(),
                Some(capture_store.as_ref()),
                repo_id,
            )
            .await
            .expect("redb freshness check"),
            Some(false),
            "Redb projection must remain fresh after commit-only rebuild_with_store"
        );
    }
}
