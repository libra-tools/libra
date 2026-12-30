//! plan-20260926 DM-08: on-demand SQLite FTS5 external-content virtual table,
//! frozen BM25(8.0, 4.0, 2.0) ranking, transactional posting updates, literal
//! query escaping (`LBR-MEMORY-003`), graceful FTS unavailability degradation
//! (`LBR-MEMORY-004`), Repository-role isolation, and `memory status`
//! integrity-check verification.

use std::{borrow::Cow, fs, path::Path, process::Command};

use libra::internal::ai::memory::{
    Episode, EvidenceEdge, MAX_FTS_QUERY_BYTES, MAX_FTS_TERM_BYTES, MAX_FTS_TERMS, MemoryError,
    Outcome, PathRow, SourceKind, content_digest, normalize_and_escape_fts_query,
};
#[cfg(feature = "storage-sqlite")]
use libra::internal::ai::memory::{
    FTS_UNAVAILABLE_INJECT_ENV, FtsIntegrityStatus, check_fts_integrity, ensure_fts_table,
    fts_table_exists, project_episodes, search_episodes_fts,
};

#[cfg(feature = "storage-sqlite")]
async fn setup_sqlite_memory_db() -> sea_orm::DatabaseConnection {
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
    db
}

#[allow(dead_code)]
fn make_episode(
    repo_id: &str,
    key: &str,
    ended_at: i64,
    title: &str,
    body: &str,
    paths: &[&[u8]],
) -> Episode {
    let mut ep = Episode {
        episode_id: Episode::compute_episode_id(repo_id, SourceKind::Commit, key),
        repo_id: repo_id.to_string(),
        source_kind: SourceKind::Commit,
        source_key: key.to_string(),
        outcome: Outcome::Succeeded,
        actor: Some("tester".to_string()),
        started_at: ended_at - 10,
        ended_at,
        anchor_commit: Some("1111111111111111111111111111111111111111".to_string()),
        change_id: Some(key.to_string()),
        title: title.to_string(),
        body: body.to_string(),
        content_digest: String::new(),
        producer: Cow::Borrowed("derived-v1"),
        rules_version: 1,
        evidence: vec![EvidenceEdge {
            kind: "commit".to_string(),
            ref_id: "1111111111111111111111111111111111111111".to_string(),
            link_confidence: "identity".to_string(),
            resolution_status: "resolved".to_string(),
        }],
        paths: paths
            .iter()
            .map(|p| PathRow {
                code_path: p.to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some("2222222222222222222222222222222222222222".to_string()),
                ended_at,
            })
            .collect(),
    };
    ep.content_digest = content_digest(&ep);
    ep
}

fn run_libra_isolated(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("mkdir isolated config home");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra/system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.env("HOME", &home).env("USERPROFILE", &home);
    cmd.output().expect("spawn libra binary")
}

fn init_committed_repo(dir: &Path, backend_env: &[(&str, &str)]) {
    let init = run_libra_isolated(dir, &["init"], backend_env);
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let cfg_name = run_libra_isolated(dir, &["config", "user.name", "Test User"], backend_env);
    assert!(cfg_name.status.success());
    let cfg_email = run_libra_isolated(
        dir,
        &["config", "user.email", "test@libra.test"],
        backend_env,
    );
    assert!(cfg_email.status.success());
    fs::write(dir.join("alpha.rs"), "pub fn alpha_signal() {}\n").expect("write alpha.rs");
    let add = run_libra_isolated(dir, &["add", "alpha.rs"], backend_env);
    assert!(add.status.success());
    let commit = run_libra_isolated(
        dir,
        &[
            "commit",
            "-m",
            "feat: alpha_signal projection search fixture\n\nDetailed search body token.",
            "--no-verify",
        ],
        backend_env,
    );
    assert!(
        commit.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

/// DM-08 VER: Assert that bundled SQLite in this build has FTS5 compiled in.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn fts5_is_available_in_this_build() {
    let db = setup_sqlite_memory_db().await;
    assert!(!fts_table_exists(&db).await.expect("check fts absence"));
    let created = ensure_fts_table(&db)
        .await
        .expect("bundled SQLite must support FTS5");
    assert!(created, "first ensure_fts_table must create virtual table");
    assert!(fts_table_exists(&db).await.expect("check fts presence"));
    assert_eq!(
        check_fts_integrity(&db).await.expect("integrity check"),
        FtsIntegrityStatus::Ok
    );
}

/// DM-08 AC1: Creating `memory_episode_fts` for the first time backfills all
/// pre-existing `memory_episode_search_doc` rows inside the same transaction.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn first_create_backfills_existing_rows() {
    let db = setup_sqlite_memory_db().await;
    let ep = make_episode(
        "repo-1",
        "chg-preexisting",
        1_700_000_100,
        "Preexisting quarantine recovery",
        "Backfilled automatically when FTS5 virtual table is first created.",
        &[b"src/recovery.rs"],
    );
    project_episodes(&db, std::slice::from_ref(&ep))
        .await
        .expect("project before FTS exists");
    assert!(
        !fts_table_exists(&db).await.expect("check fts"),
        "project_episodes must not eagerly create FTS before first use"
    );

    let res = search_episodes_fts(&db, "repo-1", "quarantine", 10, false)
        .await
        .expect("first search tops up and backfills");
    assert!(fts_table_exists(&db).await.expect("fts now exists"));
    assert_eq!(res.hits.len(), 1);
    assert_eq!(res.hits[0].episode_id, ep.episode_id);
    assert_eq!(
        check_fts_integrity(&db).await.expect("integrity check"),
        FtsIntegrityStatus::Ok
    );
}

/// DM-08 AC2: Updates and deletes against `memory_episode_search_doc` maintain
/// FTS5 postings transactionally (including external-content `'delete'` backfill
/// of old values), keeping `'integrity-check'` clean.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn posting_updates_are_transactional() {
    let db = setup_sqlite_memory_db().await;
    ensure_fts_table(&db).await.expect("create fts");

    let ep_v1 = make_episode(
        "repo-1",
        "chg-txn",
        1_700_000_200,
        "obsolete_canary_title",
        "obsolete_canary_body",
        &[b"src/old.rs"],
    );
    project_episodes(&db, std::slice::from_ref(&ep_v1))
        .await
        .expect("project v1");

    let hit_v1 = search_episodes_fts(&db, "repo-1", "obsolete_canary_title", 10, false)
        .await
        .expect("search v1");
    assert_eq!(hit_v1.hits.len(), 1);

    // Replace the same episode in-place with completely different title/body.
    let ep_v2 = make_episode(
        "repo-1",
        "chg-txn",
        1_700_000_300,
        "fresh_replacement_title",
        "fresh_replacement_body",
        &[b"src/new.rs"],
    );
    project_episodes(&db, std::slice::from_ref(&ep_v2))
        .await
        .expect("project v2");

    let old_hits = search_episodes_fts(&db, "repo-1", "obsolete_canary_title", 10, false)
        .await
        .expect("search old token");
    assert!(
        old_hits.hits.is_empty(),
        "old external-content posting must have been backfilled-deleted"
    );
    let new_hits = search_episodes_fts(&db, "repo-1", "fresh_replacement_title", 10, false)
        .await
        .expect("search new token");
    assert_eq!(new_hits.hits.len(), 1);
    assert_eq!(new_hits.hits[0].episode_id, ep_v2.episode_id);
    assert_eq!(
        check_fts_integrity(&db).await.expect("integrity check"),
        FtsIntegrityStatus::Ok
    );
}

/// DM-08 AC3: BM25 ordering is frozen at `bm25(memory_episode_fts, 8.0, 4.0, 2.0)`
/// (`title > body > paths_text`) with deterministic tie-break
/// `ended_at DESC, episode_id ASC`.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn bm25_order_is_frozen() {
    let db = setup_sqlite_memory_db().await;
    // Construct three episodes with identical total lengths per column except
    // which column holds the query token `zephyr`, so BM25 weights (8, 4, 2)
    // uniquely separate title > body > paths_text.
    let ep_title = make_episode(
        "repo-1",
        "chg-rank-title",
        100,
        "zephyr",
        "alpha",
        &[b"plain.rs"],
    );
    let ep_body = make_episode(
        "repo-1",
        "chg-rank-body",
        200,
        "alpha",
        "zephyr",
        &[b"plain.rs"],
    );
    let ep_path = make_episode(
        "repo-1",
        "chg-rank-path",
        300,
        "alpha",
        "alpha",
        &[b"zephyr.rs"],
    );

    // Also add two identical-text episodes to verify tie-break:
    // ended_at DESC, then episode_id ASC.
    let ep_tie_newer = make_episode(
        "repo-1",
        "chg-tie-newer",
        500,
        "tiebreaker",
        "same",
        &[b"same.rs"],
    );
    let ep_tie_a = make_episode(
        "repo-1",
        "chg-tie-a",
        400,
        "tiebreaker",
        "same",
        &[b"same.rs"],
    );
    let ep_tie_b = make_episode(
        "repo-1",
        "chg-tie-b",
        400,
        "tiebreaker",
        "same",
        &[b"same.rs"],
    );

    project_episodes(
        &db,
        &[
            ep_path.clone(),
            ep_body.clone(),
            ep_title.clone(),
            ep_tie_b.clone(),
            ep_tie_a.clone(),
            ep_tie_newer.clone(),
        ],
    )
    .await
    .expect("project bm25 fixture");

    let ranked = search_episodes_fts(&db, "repo-1", "zephyr", 10, false)
        .await
        .expect("search zephyr");
    let ranked_ids: Vec<&str> = ranked.hits.iter().map(|h| h.episode_id.as_str()).collect();
    assert_eq!(
        ranked_ids,
        vec![
            ep_title.episode_id.as_str(),
            ep_body.episode_id.as_str(),
            ep_path.episode_id.as_str(),
        ],
        "BM25 weights (8.0, 4.0, 2.0) must rank title > body > paths_text"
    );
    assert!(ranked.hits[0].bm25_score < ranked.hits[1].bm25_score);
    assert!(ranked.hits[1].bm25_score < ranked.hits[2].bm25_score);

    let ties = search_episodes_fts(&db, "repo-1", "tiebreaker", 10, false)
        .await
        .expect("search tiebreaker");
    assert_eq!(ties.hits.len(), 3);
    assert_eq!(
        ties.hits[0].episode_id, ep_tie_newer.episode_id,
        "ended_at DESC breaks equal BM25 scores first"
    );
    let mut expected_same_ts = [ep_tie_a.episode_id.as_str(), ep_tie_b.episode_id.as_str()];
    expected_same_ts.sort();
    assert_eq!(
        [
            ties.hits[1].episode_id.as_str(),
            ties.hits[2].episode_id.as_str()
        ],
        expected_same_ts,
        "episode_id ASC breaks equal BM25 and equal ended_at"
    );
}

/// DM-08 AC4: Adversarial FTS5 operators/quotes are escaped safely as double-
/// quoted literals; queries exceeding 4 KiB, 256 B per term, or 32 terms (or
/// empty/NUL) fail closed with `LBR-MEMORY-003`.
#[tokio::test]
async fn query_literal_escaping_is_adversarial_safe() {
    // Pure boundary checks work on every feature configuration (SQLite + Redb).
    let over_bytes = "a ".repeat((MAX_FTS_QUERY_BYTES / 2) + 1);
    assert!(matches!(
        normalize_and_escape_fts_query(&over_bytes),
        Err(MemoryError::InvalidSearchQuery(_))
    ));
    let over_term = "z".repeat(MAX_FTS_TERM_BYTES + 1);
    assert!(matches!(
        normalize_and_escape_fts_query(&over_term),
        Err(MemoryError::InvalidSearchQuery(_))
    ));
    let over_terms = (0..=MAX_FTS_TERMS)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(matches!(
        normalize_and_escape_fts_query(&over_terms),
        Err(MemoryError::InvalidSearchQuery(_))
    ));
    assert!(matches!(
        normalize_and_escape_fts_query("  "),
        Err(MemoryError::InvalidSearchQuery(_))
    ));
    assert!(matches!(
        normalize_and_escape_fts_query("bad\0query"),
        Err(MemoryError::InvalidSearchQuery(_))
    ));

    // SQLite execution of adversarial operator-laden queries must not raise syntax errors.
    #[cfg(feature = "storage-sqlite")]
    {
        let db = setup_sqlite_memory_db().await;
        let ep = make_episode(
            "repo-1",
            "chg-adv",
            1_700_000_500,
            "Literal OR NOT title:bar \"quoted\"",
            "Body with NEAR/3 (parens*) ^caret -minus",
            &[b"src/main.rs"],
        );
        project_episodes(&db, &[ep]).await.expect("project adv");

        for adversarial in [
            r#"OR NOT "quoted" title:bar"#,
            r#"(parens*) ^caret -minus NEAR/3"#,
            r#"""""""#,
            r#"foo:bar AND OR NOT ("unbalanced"#,
        ] {
            let res = search_episodes_fts(&db, "repo-1", adversarial, 10, false);
            assert!(
                res.await.is_ok(),
                "adversarial query `{adversarial}` must never fail with FTS5 syntax error"
            );
        }

        // CLI check: over-limit queries emit LBR-MEMORY-003.
        let dir = tempfile::tempdir().expect("tempdir");
        let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
        init_committed_repo(dir.path(), &env);
        let reb = run_libra_isolated(dir.path(), &["memory", "rebuild"], &env);
        assert!(reb.status.success());

        for bad in [&over_bytes, &over_term, &over_terms] {
            let out = run_libra_isolated(dir.path(), &["memory", "search", bad], &env);
            assert!(!out.status.success(), "oversized query must fail");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-MEMORY-003"),
                "expected LBR-MEMORY-003, got stderr: {stderr}"
            );
        }
    }
}

/// DM-08 AC5: When FTS capability is unavailable (injected via `LIBRA_TEST=1` +
/// `LIBRA_TEST_MEMORY_FTS_UNAVAILABLE=1` on SQLite, or on a Redb repository),
/// ONLY `memory search` fails with `LBR-MEMORY-004` while `status`, `list`,
/// `show`, `recall`, and `rebuild` all continue working cleanly.
#[test]
fn injected_capability_failure_degrades_search_only() {
    #[cfg(feature = "storage-sqlite")]
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
        init_committed_repo(dir.path(), &base_env);

        let injected_env = [
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            (FTS_UNAVAILABLE_INJECT_ENV, "1"),
        ];

        // rebuild, status, list, show, recall must ALL succeed even with FTS disabled!
        let reb = run_libra_isolated(dir.path(), &["memory", "rebuild"], &injected_env);
        assert!(
            reb.status.success(),
            "rebuild must succeed when FTS is disabled: {}",
            String::from_utf8_lossy(&reb.stderr)
        );
        let st = run_libra_isolated(dir.path(), &["--json", "memory", "status"], &injected_env);
        assert!(
            st.status.success(),
            "status must succeed when FTS is disabled: {}",
            String::from_utf8_lossy(&st.stderr)
        );
        let st_json: serde_json::Value =
            serde_json::from_slice(&st.stdout).expect("parse status json");
        assert_eq!(
            st_json["data"]["fts_integrity"].as_str(),
            Some("unavailable")
        );

        let lst = run_libra_isolated(dir.path(), &["--json", "memory", "list"], &injected_env);
        assert!(lst.status.success());
        let lst_json: serde_json::Value =
            serde_json::from_slice(&lst.stdout).expect("parse list json");
        let ep_id = lst_json["data"]["episodes"][0]["episode_id"]
            .as_str()
            .expect("episode_id");

        let sh = run_libra_isolated(dir.path(), &["memory", "show", ep_id], &injected_env);
        assert!(
            sh.status.success(),
            "show must succeed when FTS is disabled"
        );

        let rec = run_libra_isolated(
            dir.path(),
            &["memory", "recall", "--path", "alpha.rs"],
            &injected_env,
        );
        assert!(
            rec.status.success(),
            "recall must succeed when FTS is disabled"
        );

        // ONLY `search` returns LBR-MEMORY-004!
        let srch = run_libra_isolated(
            dir.path(),
            &["memory", "search", "alpha_signal"],
            &injected_env,
        );
        assert!(
            !srch.status.success(),
            "search must fail when FTS capability is unavailable"
        );
        let stderr = String::from_utf8_lossy(&srch.stderr);
        assert!(
            stderr.contains("LBR-MEMORY-004"),
            "search must emit LBR-MEMORY-004, got: {stderr}"
        );
    }

    #[cfg(feature = "storage-redb")]
    {
        let dir = tempfile::tempdir().expect("redb tempdir");
        let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];
        init_committed_repo(dir.path(), &redb_env);

        let reb = run_libra_isolated(dir.path(), &["memory", "rebuild"], &redb_env);
        assert!(
            reb.status.success(),
            "redb rebuild must succeed: {}",
            String::from_utf8_lossy(&reb.stderr)
        );
        let st = run_libra_isolated(dir.path(), &["--json", "memory", "status"], &redb_env);
        assert!(st.status.success());
        let st_json: serde_json::Value =
            serde_json::from_slice(&st.stdout).expect("parse redb status json");
        assert_eq!(
            st_json["data"]["fts_integrity"].as_str(),
            Some("unavailable")
        );

        let srch = run_libra_isolated(dir.path(), &["memory", "search", "alpha_signal"], &redb_env);
        assert!(!srch.status.success());
        let stderr = String::from_utf8_lossy(&srch.stderr);
        assert!(
            stderr.contains("LBR-MEMORY-004"),
            "redb memory search must degrade cleanly to LBR-MEMORY-004, got: {stderr}"
        );
    }
}

/// DM-08 AC6: The FTS5 virtual table top-up is strictly Repository-role only;
/// global and system config databases never receive `memory_episode_fts*`.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial_test::serial(env)]
async fn fts_top_up_is_repository_role_only() {
    use libra::{
        internal::db::{self, DatabaseRole},
        utils::test::ConfigDbFixture,
    };
    use sea_orm::{ConnectionTrait, Statement};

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
        let err = ensure_fts_table(&conn)
            .await
            .expect_err("FTS top-up must refuse non-Repository config databases");
        assert!(matches!(err, MemoryError::FtsUnavailable(_)));
        let rows = conn
            .query_all_raw(Statement::from_string(
                conn.get_database_backend(),
                "SELECT name FROM sqlite_master WHERE name LIKE 'memory_episode_fts%'",
            ))
            .await
            .expect("query sqlite_master");
        assert!(
            rows.is_empty(),
            "config database must have zero memory_episode_fts* objects"
        );
        conn.close().await.expect("close config db");
    }

    let repo_path = fixture.root().join("repo.db");
    let repo_conn = db::create_database(repo_path.to_str().unwrap())
        .await
        .expect("create repo db");
    let created = ensure_fts_table(&repo_conn)
        .await
        .expect("FTS top-up must succeed on Repository role");
    assert!(created);
    assert!(fts_table_exists(&repo_conn).await.expect("fts exists"));
    repo_conn.close().await.expect("close repo db");
}

/// DM-08 AC8: After `libra memory rebuild`, `libra memory status --json` runs
/// the FTS5 `'integrity-check'` and reports success (`fts_integrity == "ok"`),
/// and `libra --json memory search` returns byte-identical deterministic JSON.
#[cfg(feature = "storage-sqlite")]
#[test]
fn status_runs_fts_integrity_check() {
    let dir = tempfile::tempdir().expect("tempdir");
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    init_committed_repo(dir.path(), &env);

    let reb = run_libra_isolated(dir.path(), &["memory", "rebuild"], &env);
    assert!(
        reb.status.success(),
        "rebuild failed: {}",
        String::from_utf8_lossy(&reb.stderr)
    );

    let st = run_libra_isolated(dir.path(), &["--json", "memory", "status"], &env);
    assert!(
        st.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let st_json: serde_json::Value = serde_json::from_slice(&st.stdout).expect("parse status json");
    assert_eq!(st_json["data"]["stale"].as_bool(), Some(false));
    assert_eq!(st_json["data"]["fts_integrity"].as_str(), Some("ok"));
    assert_eq!(st_json["data"]["fts_integrity_ok"].as_bool(), Some(true));

    // Byte-identical deterministic `memory search --json` on unchanged repo state.
    let s1 = run_libra_isolated(
        dir.path(),
        &["--json", "memory", "search", "alpha_signal"],
        &env,
    );
    assert!(
        s1.status.success(),
        "search 1 failed: {}",
        String::from_utf8_lossy(&s1.stderr)
    );
    let s2 = run_libra_isolated(
        dir.path(),
        &["--json", "memory", "search", "alpha_signal"],
        &env,
    );
    assert!(s2.status.success());
    assert_eq!(
        s1.stdout, s2.stdout,
        "memory search --json must be byte-for-byte deterministic"
    );
    let s_json: serde_json::Value = serde_json::from_slice(&s1.stdout).expect("parse search json");
    let hits = s_json["data"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert!(
        hits[0]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("alpha_signal")
    );
}

/// Regression (Codex Wave U R1 #1): Deleting/replacing more episodes than
/// `FTS_DELETE_ROWID_PAGE_SIZE` must span multiple keyset-paginated FTS5
/// deletion batches, leave zero stale external-content postings, preserve
/// out-of-scope episodes, and pass `'integrity-check'`.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn multi_batch_fts_deletion_and_replacement_preserves_integrity() {
    use libra::internal::ai::memory::{fts::FTS_DELETE_ROWID_PAGE_SIZE, rebuild};
    use sea_orm::ConnectionTrait;

    let db = setup_sqlite_memory_db().await;
    // Provide empty commit source tables so `rebuild` exercises
    // `fts_delete_search_docs_for_scope` across all seeded commit rows.
    db.execute_unprepared(
        "CREATE TABLE change_identity (change_id TEXT, repo_id TEXT); \
         CREATE TABLE change_revision (change_id TEXT, commit_oid TEXT, created_op_id TEXT, visibility TEXT, revision_ordinal INTEGER); \
         CREATE TABLE ai_operation_link (operation_id TEXT PRIMARY KEY, change_id TEXT, session_id TEXT, run_id TEXT, tool_invocation_id TEXT, intent_id TEXT, repo_id TEXT, worktree_id TEXT, workspace_id TEXT, lease_generation INTEGER, config_provenance_digest TEXT, redaction_version TEXT)",
    )
    .await
    .expect("create empty commit source tables");

    ensure_fts_table(&db).await.expect("create fts");

    let count = FTS_DELETE_ROWID_PAGE_SIZE * 2 + 17;
    let mut initial = Vec::with_capacity(count + 2);
    for idx in 0..count {
        initial.push(make_episode(
            "repo-batch",
            &format!("chg-batch-{idx:04}"),
            1_700_000_000 + idx as i64,
            &format!("stale_multibatch_title_{idx:04}"),
            &format!("stale_multibatch_body shared_obsolete_token idx_{idx:04}"),
            &[b"src/batch.rs"],
        ));
    }
    // Keep one agent_session episode in the same repo and one commit episode in
    // a different repo to confirm multi-batch scope filtering is exact.
    let mut kept_session = make_episode(
        "repo-batch",
        "sess-keep-001",
        1_700_010_000,
        "kept_session_survivor",
        "session body must survive commit rebuild",
        &[],
    );
    kept_session.source_kind = SourceKind::AgentSession;
    kept_session.episode_id =
        Episode::compute_episode_id("repo-batch", SourceKind::AgentSession, "sess-keep-001");
    kept_session.content_digest = content_digest(&kept_session);
    initial.push(kept_session);

    initial.push(make_episode(
        "repo-other",
        "chg-other-001",
        1_700_010_001,
        "other_repo_survivor",
        "other repo body must survive repo-batch rebuild",
        &[b"src/other.rs"],
    ));

    project_episodes(&db, &initial)
        .await
        .expect("project multi-batch initial corpus");

    // Sanity check before deletion: first and last batch items are searchable.
    assert_eq!(
        search_episodes_fts(&db, "repo-batch", "stale_multibatch_title_0000", 5, false)
            .await
            .expect("search first")
            .hits
            .len(),
        1
    );
    assert_eq!(
        search_episodes_fts(
            &db,
            "repo-batch",
            &format!("stale_multibatch_title_{:04}", count - 1),
            5,
            false
        )
        .await
        .expect("search last")
        .hits
        .len(),
        1
    );

    // Trigger commit-only rebuild on `repo-batch` -> deletes all `count` commit
    // search docs across multiple keyset pages.
    let report = rebuild(&db, "repo-batch", 1000)
        .await
        .expect("multi-batch rebuild");
    assert_eq!(report.projected, 0);

    // Zero stale postings remain for the deleted multi-batch corpus.
    assert!(
        search_episodes_fts(&db, "repo-batch", "shared_obsolete_token", 10, false)
            .await
            .expect("search obsolete token")
            .hits
            .is_empty(),
        "multi-batch deletion must leave zero stale FTS postings"
    );

    // Out-of-scope episodes remain intact and searchable.
    assert_eq!(
        search_episodes_fts(&db, "repo-batch", "kept_session_survivor", 5, false)
            .await
            .expect("search kept session")
            .hits
            .len(),
        1
    );
    assert_eq!(
        search_episodes_fts(&db, "repo-other", "other_repo_survivor", 5, false)
            .await
            .expect("search other repo")
            .hits
            .len(),
        1
    );

    // Re-populate with replacement episodes across > page_size and verify
    // integrity check stays clean.
    let mut replacements = Vec::with_capacity(FTS_DELETE_ROWID_PAGE_SIZE + 5);
    for idx in 0..(FTS_DELETE_ROWID_PAGE_SIZE + 5) {
        replacements.push(make_episode(
            "repo-batch",
            &format!("chg-repl-{idx:04}"),
            1_700_020_000 + idx as i64,
            &format!("fresh_multibatch_title_{idx:04}"),
            "fresh_multibatch_token",
            &[b"src/fresh.rs"],
        ));
    }
    project_episodes(&db, &replacements)
        .await
        .expect("project replacements");

    assert_eq!(
        search_episodes_fts(&db, "repo-batch", "fresh_multibatch_token", 10, false)
            .await
            .expect("search fresh token")
            .hits
            .len(),
        10
    );
    assert_eq!(
        check_fts_integrity(&db).await.expect("integrity check"),
        FtsIntegrityStatus::Ok
    );
}

/// Regression (Codex Wave U R1 #2): Real SQLite errors during FTS5 `'rebuild'`
/// inside `memory rebuild` must propagate as errors and roll back the
/// transaction rather than silently returning `Ok(())`.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn rebuild_propagates_real_fts_rebuild_error_and_rolls_back() {
    use libra::internal::ai::memory::{list_episodes, meta, rebuild};
    use sea_orm::ConnectionTrait;

    // 1. Restrict shadow deletion specifically during `REBUILD_FTS_SQL`: seed only an
    //    `agent_session` episode so commit-only `rebuild` performs zero FTS
    //    scope deletes/inserts and reaches `fts_sync_after_rebuild_in_txn`.
    let db = setup_sqlite_memory_db().await;
    db.execute_unprepared(
        "CREATE TABLE change_identity (change_id TEXT, repo_id TEXT); \
         CREATE TABLE change_revision (change_id TEXT, commit_oid TEXT, created_op_id TEXT, visibility TEXT, revision_ordinal INTEGER); \
         CREATE TABLE ai_operation_link (operation_id TEXT PRIMARY KEY, change_id TEXT, session_id TEXT, run_id TEXT, tool_invocation_id TEXT, intent_id TEXT, repo_id TEXT, worktree_id TEXT, workspace_id TEXT, lease_generation INTEGER, config_provenance_digest TEXT, redaction_version TEXT)",
    )
    .await
    .expect("create source tables");

    let mut initial = make_episode(
        "repo-fts-err",
        "sess-committed",
        1_700_030_000,
        "committed_before_failure",
        "must survive failed rebuild",
        &[],
    );
    initial.source_kind = SourceKind::AgentSession;
    initial.episode_id =
        Episode::compute_episode_id("repo-fts-err", SourceKind::AgentSession, "sess-committed");
    initial.content_digest = content_digest(&initial);
    project_episodes(&db, std::slice::from_ref(&initial))
        .await
        .expect("project initial episode");
    db.execute_unprepared(
        "INSERT INTO memory_projection_state \
         VALUES ('repo-fts-err', 'commit', '{}', 'fp-before-failure', 1, 1, 0, 0, 0, 12345)",
    )
    .await
    .expect("seed projection state");
    ensure_fts_table(&db).await.expect("create fts table");

    // Inject a deterministic SQLite failure specifically when FTS5 `'rebuild'`
    // clears `memory_episode_fts_data`.
    db.execute_unprepared(
        "CREATE TABLE restrict_rebuild(id INTEGER REFERENCES memory_episode_fts_data(id) ON DELETE RESTRICT);
         INSERT INTO restrict_rebuild VALUES(1)",
    ).await.unwrap();
    let err = rebuild(&db, "repo-fts-err", 100).await.unwrap_err();
    assert!(
        matches!(err, MemoryError::Database(_)) && err.to_string().contains("constraint"),
        "{err}"
    );

    // Prior committed projection and projection state must remain intact.
    let episodes_after = list_episodes(&db, "repo-fts-err")
        .await
        .expect("list episodes after rollback");
    assert_eq!(episodes_after.len(), 1);
    assert_eq!(episodes_after[0].episode_id, initial.episode_id);
    let state_after = meta(&db, "repo-fts-err")
        .await
        .expect("read meta after rollback")
        .expect("meta must still exist");
    assert_eq!(state_after.0, "fp-before-failure");

    // 2. Corrupt/missing FTS5 shadow table must also fail rebuild and roll back.
    db.execute_unprepared("DROP TABLE restrict_rebuild")
        .await
        .expect("drop restriction");
    db.execute_unprepared("DROP TABLE memory_episode_fts_data")
        .await
        .expect("drop shadow table");
    let corrupt_err = rebuild(&db, "repo-fts-err", 100)
        .await
        .expect_err("rebuild must fail when FTS5 shadow table is missing");
    assert!(
        matches!(corrupt_err, MemoryError::Database(_)),
        "expected MemoryError::Database for corrupt FTS5 table, got: {corrupt_err}"
    );
    let state_after_corrupt = meta(&db, "repo-fts-err")
        .await
        .expect("read meta after corrupt rollback")
        .expect("meta must still exist");
    assert_eq!(state_after_corrupt.0, "fp-before-failure");
}

#[cfg(feature = "storage-sqlite")]
#[path = "helpers/sqr450_fts.rs"]
mod sqr450_fts;

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqr450_alternating_writers_persist_exact_postings() {
    use libra::internal::{
        ai::memory::{project_episodes_with_store, rebuild},
        db::{DatabaseRole, create_database_for_role},
    };
    use libra_core::storage::{
        GitStateStore, MemoryProjectionReplaceScope as Scope, MemorySourceKind, SqliteGitStateStore,
    };
    use sqr450_fts::{Doc, fixture, open, verify};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repo.db");
    let f = fixture();
    let mut docs = f.initial;
    let db = create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();
    project_episodes(&db, &docs.iter().map(Doc::episode).collect::<Vec<_>>())
        .await
        .unwrap();
    db.close().await.unwrap();
    verify(&path, &docs, false).await;
    for (name, build) in [("unbuilt.db", false), ("rebuilt.db", true)] {
        let copy = dir.path().join(name);
        fs::copy(&path, &copy).unwrap();
        if build {
            let db = open(&copy).await;
            rebuild(&db, "two", 100).await.unwrap();
            db.close().await.unwrap();
        }
        verify(&copy, &docs, build).await;
    }
    let db = open(&path).await;
    assert_eq!(
        search_episodes_fts(&db, "one", "oldtitle", 10, false)
            .await
            .unwrap()
            .hits
            .len(),
        1
    );
    db.close().await.unwrap();
    verify(&path, &docs, true).await;

    // Replacing the current maximum permits SQLite to reuse the same key.
    let db = open(&path).await;
    docs[3].title = "retainedword".into();
    project_episodes(&db, &[docs[3].episode()]).await.unwrap();
    db.close().await.unwrap();
    verify(&path, &docs, true).await;

    for (step, term) in f.changes.into_iter().enumerate() {
        let db = open(&path).await;
        let d = &mut docs[0];
        match step {
            0 => d.title = term,
            1 => d.body = term,
            _ => d.paths = term,
        }
        let store = SqliteGitStateStore::from_connection(db.clone(), false);
        let updated = store
            .upsert_memory_episode_search_doc(&d.id, &d.title, &d.body, &d.paths)
            .await
            .unwrap();
        assert_eq!(updated.rowid, 1);
        drop(store);
        db.close().await.unwrap();
        verify(&path, &docs, true).await;
    }
    let db = open(&path).await;
    let store = SqliteGitStateStore::from_connection(db.clone(), false);
    project_episodes_with_store(
        &store,
        &f.reversed.iter().map(Doc::episode).collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    drop(store);
    db.close().await.unwrap();
    docs.drain(..2);
    docs.extend(f.reversed);
    verify(&path, &docs, true).await;

    let db = open(&path).await;
    let replacement = f.reuse.episode();
    let store = SqliteGitStateStore::from_connection(db.clone(), false);
    assert!(
        project_episodes_with_store(&store, std::slice::from_ref(&replacement))
            .await
            .is_err()
    );
    drop(store);
    db.close().await.unwrap();
    verify(&path, &docs, true).await;
    let db = open(&path).await;
    project_episodes(&db, &[replacement]).await.unwrap();
    db.close().await.unwrap();
    docs.pop();
    docs.push(f.reuse);
    verify(&path, &docs, true).await;

    // Lose the successful response. Inspect the committed image before
    // issuing another operation, without retrying the same replacement.
    let db = open(&path).await;
    let store = SqliteGitStateStore::from_connection(db.clone(), false);
    let mut fresh = docs[0].clone();
    fresh.id = "fresh".into();
    fresh.key = "fresh".into();
    fresh.title = "insertword".into();
    fresh.rowid = 7;
    let _response = project_episodes_with_store(&store, &[fresh.episode()]).await;
    drop(store);
    db.close().await.unwrap();
    docs.push(fresh);
    verify(&path, &docs, true).await;

    for (scope, id) in [
        (Some(Scope::EpisodeIds(vec!["b".into(), "d".into()])), "b"),
        (
            Some(Scope::BySourceKind(MemorySourceKind::Commit)),
            "alternate",
        ),
        (None, "fresh"),
        (Some(Scope::AllForRepo), "c"),
    ] {
        let db = open(&path).await;
        let store = SqliteGitStateStore::from_connection(db.clone(), false);
        if let Some(scope) = scope {
            store
                .replace_memory_projection_atomic("one", scope, &[], &[])
                .await
                .unwrap();
        } else {
            assert!(store.delete_memory_episode(id).await.unwrap());
        }
        drop(store);
        db.close().await.unwrap();
        docs.retain(|d| d.id != id);
        verify(&path, &docs, true).await;
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqr450_external_check_detects_missing_and_stale_postings() {
    use sea_orm::ConnectionTrait;
    for mutation in [
        "INSERT INTO memory_episode_fts(memory_episode_fts,rowid,title,body,paths_text) SELECT 'delete',rowid,title,body,paths_text FROM memory_episode_search_doc",
        "INSERT INTO memory_episode_fts(rowid,title,body,paths_text) SELECT rowid,'lostoldword',body,paths_text FROM memory_episode_search_doc",
    ] {
        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &[sqr450_fts::fixture().initial[0].episode()])
            .await
            .unwrap();
        ensure_fts_table(&db).await.unwrap();
        db.execute_unprepared(sqr450_fts::CHECK).await.unwrap();
        db.execute_unprepared(mutation).await.unwrap();
        assert!(db.execute_unprepared(sqr450_fts::CHECK).await.is_err());
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqr450_cross_page_failure_restores_committed_generation() {
    use libra::internal::db::{DatabaseRole, create_database_for_role};
    use libra_core::storage::{GitStateStore, MemoryProjectionReplaceScope, SqliteGitStateStore};
    use sea_orm::ConnectionTrait;
    use sqr450_fts::{Doc, fixture, open, verify};
    let f = fixture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repo.db");
    let db = create_database_for_role(path.to_str().unwrap(), DatabaseRole::Repository)
        .await
        .unwrap();
    let mut docs: Vec<_> = (1..=f.page_rows)
        .map(|i| Doc {
            rowid: i as i64,
            repo: "one".into(),
            source: "commit".into(),
            id: format!("key{i}"),
            key: format!("key{i}"),
            title: format!("unique{i}"),
            body: String::new(),
            paths: "edge".into(),
        })
        .collect();
    docs[64].body = "x".repeat(f.large_bytes);
    project_episodes(&db, &docs.iter().map(Doc::episode).collect::<Vec<_>>())
        .await
        .unwrap();
    ensure_fts_table(&db).await.unwrap();
    db.execute_unprepared("INSERT INTO memory_projection_state VALUES ('one','commit','{}','prior',1,1,0,0,0,123);
        CREATE TABLE restrict_later_page(id INTEGER REFERENCES memory_episode_search_doc(rowid) ON DELETE RESTRICT); INSERT INTO restrict_later_page VALUES(66)").await.unwrap();
    let store = SqliteGitStateStore::from_connection(db.clone(), false);
    let error = store
        .replace_memory_projection_atomic("one", MemoryProjectionReplaceScope::AllForRepo, &[], &[])
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("maintain Memory index"),
        "{error}"
    );
    drop(store);
    db.close().await.unwrap();
    verify(&path, &docs, true).await;
    let db = open(&path).await;
    for (table, n) in [
        ("memory_episode_evidence", f.page_rows),
        ("memory_episode_path", f.page_rows),
        ("memory_projection_state WHERE fingerprint='prior'", 1),
    ] {
        let row = db
            .query_one_raw(sea_orm::Statement::from_string(
                db.get_database_backend(),
                format!("SELECT count(*) FROM {table}"),
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), n as i64);
    }
    db.close().await.unwrap();
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqr450_search_disabled_still_maintains_initialized_index() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let sqlite = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert!(run_libra_isolated(cwd, &["init"], &sqlite).status.success());
    assert!(
        run_libra_isolated(cwd, &["memory", "rebuild"], &sqlite)
            .status
            .success()
    );
    let path = cwd.join(".libra/libra.db");
    let db = sqr450_fts::open(&path).await;
    assert!(fts_table_exists(&db).await.unwrap());
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT repo_id FROM memory_projection_state WHERE source_kind='commit'",
        ))
        .await
        .unwrap()
        .unwrap();
    let repo: String = row.try_get_by_index(0).unwrap();
    let old = make_episode(&repo, "aged", 100, "oldtitle", "", &[]);
    project_episodes(&db, &[old]).await.unwrap();
    db.close().await.unwrap();
    let disabled = [sqlite[0], (FTS_UNAVAILABLE_INJECT_ENV, "1")];
    let result = run_libra_isolated(cwd, &["memory", "rebuild"], &disabled);
    assert!(result.status.success(), "disabled-search rebuild failed");
    sqr450_fts::verify(&path, &[], true).await;
}

/// ER-05 P1-02: End-to-end CLI contract test proving an initialized SQLite FTS5
/// maintenance failure during `libra memory rebuild` maps to `LBR-REPO-002`
/// (with preservation guidance and rollback), search-only unavailability maps
/// to `LBR-MEMORY-004`, and embedded `libra help error-codes` agrees.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqr450_cli_rebuild_fts_failure_maps_to_repo_corrupt_and_embedded_help_agrees() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    fn parse_cli_error_json(out: &std::process::Output) -> serde_json::Value {
        let candidates = [&out.stderr, &out.stdout];
        for bytes in candidates {
            let text = String::from_utf8_lossy(bytes);
            let trimmed = text.trim();
            if !trimmed.is_empty()
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
            {
                return val;
            }
            if let Some(last) = trimmed
                .lines()
                .rev()
                .find(|l| l.trim_start().starts_with('{'))
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(last)
            {
                return val;
            }
        }
        panic!(
            "expected JSON error payload in CLI output\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let sqlite = [("LIBRA_STORAGE_BACKEND", "sqlite")];

    // 1. Seed a healthy SQLite repo, initialize FTS via rebuild, then seed an
    //    agent_session episode and corrupt `memory_episode_fts_data`.
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path();
    init_committed_repo(cwd, &sqlite);
    let reb_ok = run_libra_isolated(cwd, &["memory", "rebuild"], &sqlite);
    assert!(
        reb_ok.status.success(),
        "initial rebuild must succeed: {}",
        String::from_utf8_lossy(&reb_ok.stderr)
    );
    let db_path = cwd.join(".libra/libra.db");
    let db = sqr450_fts::open(&db_path).await;
    assert!(fts_table_exists(&db).await.expect("check fts table"));
    let state_row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT repo_id, fingerprint FROM memory_projection_state WHERE source_kind='commit'",
        ))
        .await
        .expect("query state row")
        .expect("commit state row must exist");
    let repo_id: String = state_row.try_get_by_index(0).expect("repo_id");
    let prior_fingerprint: String = state_row.try_get_by_index(1).expect("fingerprint");

    let mut seeded = make_episode(
        &repo_id,
        "sess-er05-rebuild",
        1_700_040_000,
        "preserved_before_rebuild_failure",
        "must remain intact after rollback",
        &[],
    );
    seeded.source_kind = SourceKind::AgentSession;
    seeded.episode_id =
        Episode::compute_episode_id(&repo_id, SourceKind::AgentSession, "sess-er05-rebuild");
    seeded.content_digest = content_digest(&seeded);
    project_episodes(&db, std::slice::from_ref(&seeded))
        .await
        .expect("seed agent_session episode");

    db.execute_unprepared("DROP TABLE memory_episode_fts_data")
        .await
        .expect("drop FTS5 shadow table to force maintenance failure");
    db.close().await.expect("close db");

    // 2. `--json memory rebuild` must fail with `LBR-REPO-002` (not `LBR-MEMORY-004`).
    let reb_json = run_libra_isolated(cwd, &["--json", "memory", "rebuild"], &sqlite);
    assert!(
        !reb_json.status.success(),
        "corrupt FTS rebuild must fail under --json"
    );
    let payload = parse_cli_error_json(&reb_json);
    assert_eq!(
        payload["error_code"].as_str(),
        Some("LBR-REPO-002"),
        "expected LBR-REPO-002 for initialized FTS maintenance failure, got: {payload}"
    );
    assert_ne!(payload["error_code"].as_str(), Some("LBR-MEMORY-004"));

    // 3. Human `memory rebuild` must surface preservation guidance and forbid deleting the index.
    let reb_human = run_libra_isolated(cwd, &["memory", "rebuild"], &sqlite);
    assert!(!reb_human.status.success(), "corrupt FTS rebuild must fail");
    let stderr = String::from_utf8_lossy(&reb_human.stderr);
    for needle in [
        "LBR-REPO-002",
        "Preserve the original database and logs",
        "Verify a copy",
        "Do not delete the index",
    ] {
        assert!(
            stderr.contains(needle),
            "human rebuild diagnostic missing {needle:?}: {stderr}"
        );
    }
    let lowered = stderr.to_ascii_lowercase();
    assert!(
        !lowered
            .replace("do not delete the index", "")
            .contains("delete the index")
            && !lowered.contains("drop the index"),
        "rebuild diagnostic must never recommend deleting or dropping the index: {stderr}"
    );

    // 4. Verify the previously committed episode and projection fingerprint survived rollback.
    let db = sqr450_fts::open(&db_path).await;
    let kept_ep = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT count(*) FROM memory_episode WHERE episode_id = ?",
            [seeded.episode_id.clone().into()],
        ))
        .await
        .expect("query preserved episode")
        .expect("count row");
    assert_eq!(kept_ep.try_get_by_index::<i64>(0).expect("count"), 1);
    let kept_fp = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT fingerprint FROM memory_projection_state WHERE source_kind='commit'",
        ))
        .await
        .expect("query preserved fingerprint")
        .expect("fingerprint row");
    assert_eq!(
        kept_fp.try_get_by_index::<String>(0).expect("fingerprint"),
        prior_fingerprint
    );
    db.close().await.expect("close db after verification");

    // 5. Search-only unavailability control on a separate healthy SQLite repo must emit LBR-MEMORY-004.
    let healthy_dir = tempfile::tempdir().expect("healthy tempdir");
    init_committed_repo(healthy_dir.path(), &sqlite);
    let unavailable = [sqlite[0], (FTS_UNAVAILABLE_INJECT_ENV, "1")];
    let srch_json = run_libra_isolated(
        healthy_dir.path(),
        &["--json", "memory", "search", "needle"],
        &unavailable,
    );
    assert!(
        !srch_json.status.success(),
        "search with unavailable FTS must fail"
    );
    let srch_payload = parse_cli_error_json(&srch_json);
    assert_eq!(
        srch_payload["error_code"].as_str(),
        Some("LBR-MEMORY-004"),
        "search unavailability must emit LBR-MEMORY-004, got: {srch_payload}"
    );

    // 6. Embedded `libra help error-codes` must match both classifications and escape table pipes.
    let help = run_libra_isolated(healthy_dir.path(), &["help", "error-codes"], &sqlite);
    assert!(
        help.status.success(),
        "libra help error-codes failed: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_out = String::from_utf8_lossy(&help.stdout);
    let repo_lines: Vec<&str> = help_out
        .lines()
        .filter(|l| {
            l.starts_with("| `128` | `LBR-REPO-002` | `repo` |")
                || l.starts_with(
                    "| `LBR-REPO-002` | Repository metadata is corrupt or incompatible.",
                )
        })
        .collect();
    assert!(
        repo_lines.len() == 2
            && repo_lines
                .iter()
                .all(|l| l.contains("SQLite FTS5 memory index")),
        "embedded help LBR-REPO-002 summary/category rows must document FTS5 maintenance failure: {repo_lines:#?}"
    );
    let mem_lines: Vec<&str> = help_out
        .lines()
        .filter(|l| l.contains("| `LBR-MEMORY-004` |"))
        .collect();
    assert!(
        mem_lines.len() >= 2
            && mem_lines
                .iter()
                .all(|l| l.contains("unavailable") && l.contains("LBR-REPO-002")),
        "embedded help LBR-MEMORY-004 rows must stay search-unavailable and cross-reference LBR-REPO-002: {mem_lines:#?}"
    );
    assert!(
        !help_out.contains("LIBRA_READ_POLICY=offline|local"),
        "embedded help must not contain unescaped markdown table pipe in LIBRA_READ_POLICY"
    );
}
