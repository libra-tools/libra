#![recursion_limit = "256"]

//! plan-20260926 DM-07: terminal `agent_run` (`review` / `investigate`) adapter,
//! bounded deterministic enumeration, findings sanitization, unresolved-edge
//! downgrade/recovery, and revoked/aged-out reconciliation.
//!
//! All tests use isolated tempdirs and in-memory SQLite / temporary Redb stores
//! with zero process-global `cwd` or `env` mutation (no `#[serial]`).

use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use git_internal::{
    hash::HashKind,
    internal::object::{
        blob::Blob,
        commit::Commit,
        signature::{Signature, SignatureType},
        tree::{Tree, TreeItem, TreeItemMode},
    },
};
use libra::{
    internal::ai::memory::{
        DEFAULT_HORIZON_RUNS, Outcome, SourceKind, current_agent_run_fingerprint,
        derive_agent_run_episodes, map_agent_run_outcome,
    },
    utils::client_storage::ClientStorage,
};
use libra_core::internal::object_io::save_object_to_storage;
use serde_json::json;

fn make_libra_dir(root: &Path) -> std::path::PathBuf {
    let libra_dir = root.join(".libra");
    fs::create_dir_all(libra_dir.join("objects")).expect("mkdir objects");
    fs::create_dir_all(libra_dir.join("sessions").join("agent-runs")).expect("mkdir agent-runs");
    libra_dir
}

fn write_findings_blob(libra_dir: &Path, content: &str) -> String {
    let storage = ClientStorage::init_local_existing(libra_dir.join("objects"));
    let blob = Blob::from_content_bytes(content.as_bytes().to_vec());
    save_object_to_storage(&storage, &blob, &blob.id).expect("save findings blob");
    blob.id.to_string()
}

fn remove_loose_object(libra_dir: &Path, oid: &str) {
    let path = libra_dir.join("objects").join(&oid[..2]).join(&oid[2..]);
    if path.exists() {
        fs::remove_file(&path).expect("remove loose blob");
    }
}

#[allow(clippy::too_many_arguments)]
fn write_run_dir(
    libra_dir: &Path,
    run_id: &str,
    kind: &str,
    agents: &[&str],
    starting_sha: &str,
    target_scope: &str,
    terminal_state: Option<&str>,
    pending_turn: Option<serde_json::Value>,
    findings_oid: Option<&str>,
    created_at: &str,
    updated_at: &str,
) {
    let dir = libra_dir.join("sessions").join("agent-runs").join(run_id);
    fs::create_dir_all(&dir).expect("mkdir run dir");

    let state_json = if kind == "review" {
        let agent_entries: Vec<serde_json::Value> = agents
            .iter()
            .map(|slug| json!({ "slug": slug, "outcome": "ok", "exit_code": 0 }))
            .collect();
        json!({
            "schema_version": 2,
            "run_id": run_id,
            "kind": kind,
            "agents": agent_entries,
            "starting_sha": starting_sha,
            "target_scope": target_scope,
            "terminal_state": terminal_state,
            "created_at": created_at,
            "updated_at": updated_at,
            "cancel_requested": false,
        })
    } else {
        json!({
            "schema_version": 2,
            "run_id": run_id,
            "topic": target_scope,
            "kind": kind,
            "agents": agents,
            "max_turns": 4,
            "quorum": 2,
            "completed_rounds": 1,
            "turn": 1,
            "next_agent_idx": 0,
            "stances": [],
            "findings_doc": "findings.md",
            "starting_sha": starting_sha,
            "started_at": created_at,
            "updated_at": updated_at,
            "pending_turn": pending_turn,
            "terminal_state": terminal_state,
            "cancel_requested": false,
        })
    };
    fs::write(
        dir.join("state.json"),
        serde_json::to_vec_pretty(&state_json).expect("serialize state"),
    )
    .expect("write state.json");

    let manifest_json = json!({
        "schema_version": 2,
        "run_id": run_id,
        "kind": kind,
        "agents": agents,
        "starting_sha": starting_sha,
        "target_scope": target_scope,
        "terminal_state": terminal_state,
        "created_at": created_at,
        "updated_at": updated_at,
        "findings_oid": findings_oid,
        "redaction_report": { "matches": 0, "bytes_scanned": 0, "bytes_redacted": 0 },
        "manual_attach": [],
    });
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest_json).expect("serialize manifest"),
    )
    .expect("write manifest.json");
}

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

#[cfg(feature = "storage-redb")]
async fn setup_redb_state_store(
    libra_dir: &Path,
) -> std::sync::Arc<dyn libra::storage::GitStateStore> {
    use libra::storage::runtime::{init_redb_repository_storage, open_git_state_store_read_write};

    init_redb_repository_storage(libra_dir)
        .await
        .expect("init redb storage");
    open_git_state_store_read_write(libra_dir)
        .await
        .expect("open redb state store")
}

/// DM-07 AC1: Every `ReviewTerminalState` and `InvestigateTerminalState` value
/// plus unrecognized future strings map deterministically per "Outcome 映射".
#[tokio::test]
async fn terminal_state_mapping_is_total() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let sha = "1111111111111111111111111111111111111111";

    let cases: &[(&str, &str, &str, Outcome)] = &[
        ("rev-01-success", "review", "success", Outcome::Succeeded),
        ("rev-02-error", "review", "error", Outcome::Failed),
        ("rev-03-cancelled", "review", "cancelled", Outcome::Aborted),
        ("rev-04-timeout", "review", "timeout", Outcome::Aborted),
        ("rev-05-partial", "review", "partial", Outcome::Partial),
        (
            "rev-06-unknown",
            "review",
            "future_review_terminal",
            Outcome::Unknown,
        ),
        ("inv-01-quorum", "investigate", "quorum", Outcome::Succeeded),
        (
            "inv-02-max-turns",
            "investigate",
            "max_turns",
            Outcome::Partial,
        ),
        (
            "inv-03-cancelled",
            "investigate",
            "cancelled",
            Outcome::Aborted,
        ),
        ("inv-04-timeout", "investigate", "timeout", Outcome::Aborted),
        ("inv-05-error", "investigate", "error", Outcome::Failed),
        (
            "inv-06-unknown",
            "investigate",
            "future_investigate_terminal",
            Outcome::Unknown,
        ),
    ];

    for (run_id, kind, state, expected) in cases {
        assert_eq!(map_agent_run_outcome(kind, Some(state)), Some(*expected));
        write_run_dir(
            &libra_dir,
            run_id,
            kind,
            &["claude", "codex"],
            sha,
            "investigate topic",
            Some(state),
            None,
            None,
            "2026-09-29T10:00:00.000000Z",
            "2026-09-29T10:05:00.000000Z",
        );
    }

    let derived = derive_agent_run_episodes(&libra_dir, "repo-1", DEFAULT_HORIZON_RUNS, None)
        .expect("derive agent runs");
    assert_eq!(derived.episodes.len(), cases.len());
    for (run_id, kind, _, expected) in cases {
        let ep = derived
            .episodes
            .iter()
            .find(|e| e.source_key == *run_id)
            .unwrap_or_else(|| panic!("missing episode for {run_id}"));
        assert_eq!(ep.source_kind, SourceKind::AgentRun);
        assert_eq!(ep.outcome, *expected, "wrong outcome for {run_id}");
        assert_eq!(ep.title, format!("{kind} run: claude, codex"));
        assert_eq!(ep.actor, None);
        assert_eq!(ep.change_id, None);
        assert_eq!(ep.anchor_commit.as_deref(), Some(sha));
    }

    #[cfg(feature = "storage-sqlite")]
    {
        let db = setup_sqlite_memory_db().await;
        let report = libra::internal::ai::memory::sync_agent_runs(
            &db,
            &libra_dir,
            "repo-1",
            DEFAULT_HORIZON_RUNS,
            None,
        )
        .await
        .expect("sync agent runs sqlite");
        assert_eq!(report.projected, cases.len());
        let unknown = libra::internal::ai::memory::count_unknown_outcomes(&db, "repo-1")
            .await
            .expect("count unknown");
        assert_eq!(
            unknown, 2,
            "two unrecognized terminal states map to unknown"
        );
    }
}

/// DM-07 AC2: Paused (and in-flight) investigate runs with `terminal_state == None`
/// must NEVER emit an Episode.
#[tokio::test]
async fn paused_investigate_is_not_terminal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let sha = "2222222222222222222222222222222222222222";

    write_run_dir(
        &libra_dir,
        "inv-paused-01",
        "investigate",
        &["claude"],
        sha,
        "why is cache stale?",
        None,
        Some(json!({
            "turn": 2,
            "agent_idx": 0,
            "slug": "claude",
            "reason": "stalled",
            "detail": "empty output"
        })),
        None,
        "2026-09-29T10:00:00.000000Z",
        "2026-09-29T10:01:00.000000Z",
    );
    write_run_dir(
        &libra_dir,
        "rev-inflight-01",
        "review",
        &["codex"],
        sha,
        "HEAD~1..HEAD",
        None,
        None,
        None,
        "2026-09-29T10:00:00.000000Z",
        "2026-09-29T10:01:00.000000Z",
    );
    write_run_dir(
        &libra_dir,
        "inv-done-01",
        "investigate",
        &["claude"],
        sha,
        "completed investigation",
        Some("quorum"),
        None,
        None,
        "2026-09-29T10:00:00.000000Z",
        "2026-09-29T10:02:00.000000Z",
    );

    let derived = derive_agent_run_episodes(&libra_dir, "repo-1", DEFAULT_HORIZON_RUNS, None)
        .expect("derive");
    assert_eq!(derived.episodes.len(), 1);
    assert_eq!(derived.episodes[0].source_key, "inv-done-01");
    assert!(derived.non_terminal_run_ids.contains("inv-paused-01"));
    assert!(derived.non_terminal_run_ids.contains("rev-inflight-01"));
}

/// DM-07 AC3: Findings stored with ANSI CSI, OSC, and raw control characters
/// MUST pass through `render_untrusted_findings` before entering `body` and
/// `memory_episode_search_doc`.
#[tokio::test]
async fn ansi_osc_control_canary_is_normalized() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let raw_findings = "Heading\n\x1b[31mRED ALERT\x1b[0m \x1b]0;forged-title\x07\x1b]52;c;ZGF0YQ==\x1b\\ctrl:\x01\x02ok";
    let oid = write_findings_blob(&libra_dir, raw_findings);

    write_run_dir(
        &libra_dir,
        "run-canary-01",
        "review",
        &["claude"],
        "3333333333333333333333333333333333333333",
        "free-text review scope",
        Some("success"),
        None,
        Some(&oid),
        "2026-09-29T11:00:00.000000Z",
        "2026-09-29T11:05:00.000000Z",
    );

    let expected = libra::internal::ai::review::sink::render_untrusted_findings(raw_findings);
    assert!(!expected.contains('\x1b'), "sanitizer strips all ESC");
    assert!(
        !expected.contains("forged-title"),
        "sanitizer strips OSC payload"
    );

    let derived = derive_agent_run_episodes(&libra_dir, "repo-1", DEFAULT_HORIZON_RUNS, None)
        .expect("derive canary");
    assert_eq!(derived.episodes.len(), 1);
    assert_eq!(derived.episodes[0].body, expected);
    assert!(!derived.episodes[0].body.contains('\x1b'));
    assert!(!derived.episodes[0].body.contains('\x07'));

    #[cfg(feature = "storage-sqlite")]
    {
        use sea_orm::{ConnectionTrait, Statement};
        let db = setup_sqlite_memory_db().await;
        libra::internal::ai::memory::sync_agent_runs(
            &db,
            &libra_dir,
            "repo-1",
            DEFAULT_HORIZON_RUNS,
            None,
        )
        .await
        .expect("sync canary");
        let row = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                "SELECT body FROM memory_episode_search_doc",
            ))
            .await
            .expect("query search_doc")
            .expect("search_doc row");
        let stored_body: String = row.try_get("", "body").expect("body col");
        assert_eq!(stored_body, expected);
        assert!(!stored_body.contains('\x1b'));
    }
}

/// DM-07 AC4: Natural-language `target_scope` emits ZERO path rows, while a
/// valid `<commit1>..<commit2>` revision range derives actual pruned tree-diff
/// path rows.
#[tokio::test]
async fn natural_language_scope_yields_no_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let storage = ClientStorage::init_local_existing(libra_dir.join("objects"));

    let blob_a = Blob::from_content_bytes(b"v1\n".to_vec());
    let blob_b = Blob::from_content_bytes(b"v2\n".to_vec());
    save_object_to_storage(&storage, &blob_a, &blob_a.id).expect("save blob_a");
    save_object_to_storage(&storage, &blob_b, &blob_b.id).expect("save blob_b");

    let tree1 = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Blob,
        blob_a.id,
        "lib.rs".to_string(),
    )])
    .expect("tree1");
    let tree2 = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Blob,
        blob_b.id,
        "lib.rs".to_string(),
    )])
    .expect("tree2");
    save_object_to_storage(&storage, &tree1, &tree1.id).expect("save tree1");
    save_object_to_storage(&storage, &tree2, &tree2.id).expect("save tree2");

    let author = Signature::new(
        SignatureType::Author,
        "Test".to_string(),
        "t@libra.test".to_string(),
    );
    let committer = Signature::new(
        SignatureType::Committer,
        "Test".to_string(),
        "t@libra.test".to_string(),
    );
    let c1 = Commit::new(
        author.clone(),
        committer.clone(),
        tree1.id,
        vec![],
        "base commit",
    );
    let c2 = Commit::new(author, committer, tree2.id, vec![c1.id], "update lib.rs");
    save_object_to_storage(&storage, &c1, &c1.id).expect("save c1");
    save_object_to_storage(&storage, &c2, &c2.id).expect("save c2");

    // 1. Natural language topic -> ZERO paths.
    write_run_dir(
        &libra_dir,
        "run-01-natural",
        "investigate",
        &["claude"],
        &c2.id.to_string(),
        "investigate why lib.rs fails on stale cache",
        Some("quorum"),
        None,
        None,
        "2026-09-29T12:00:00.000000Z",
        "2026-09-29T12:01:00.000000Z",
    );
    // 2. Valid revision range `c1..c2` -> emits `lib.rs` modified path row.
    let range_scope = format!("{}..{}", c1.id, c2.id);
    write_run_dir(
        &libra_dir,
        "run-02-range",
        "review",
        &["codex"],
        &c2.id.to_string(),
        &range_scope,
        Some("success"),
        None,
        None,
        "2026-09-29T12:00:00.000000Z",
        "2026-09-29T12:02:00.000000Z",
    );

    let derived = derive_agent_run_episodes(&libra_dir, "repo-1", DEFAULT_HORIZON_RUNS, None)
        .expect("derive");
    let nat = derived
        .episodes
        .iter()
        .find(|e| e.source_key == "run-01-natural")
        .expect("natural episode");
    assert!(
        nat.paths.is_empty(),
        "natural language topic must emit zero path rows"
    );

    let rng = derived
        .episodes
        .iter()
        .find(|e| e.source_key == "run-02-range")
        .expect("range episode");
    assert_eq!(rng.paths.len(), 1);
    assert_eq!(rng.paths[0].code_path, b"lib.rs");
    assert_eq!(rng.paths[0].change_kind, "modified");
    assert_eq!(
        rng.paths[0].blob_oid_at_end.as_deref(),
        Some(blob_b.id.to_string().as_str())
    );
}

/// DM-07 AC6 & AC8: An unresolvable `findings_oid` keeps the Episode with empty
/// body and an `unresolved` evidence edge; restoring the blob flips
/// `findings_resolvable` in the fingerprint so staleness is detected and the
/// next reconciliation restores `body` and turns the edge back to `resolved`.
#[tokio::test]
async fn unresolvable_findings_oid_downgrades_then_recovers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let findings_text = "Confirmed memory leak in retry loop.";
    let oid = write_findings_blob(&libra_dir, findings_text);

    // Delete the blob BEFORE first sync so `findings_oid` is unresolvable.
    remove_loose_object(&libra_dir, &oid);

    write_run_dir(
        &libra_dir,
        "run-missing-blob",
        "review",
        &["claude"],
        "4444444444444444444444444444444444444444",
        "audit retry loop",
        Some("success"),
        None,
        Some(&oid),
        "2026-09-29T13:00:00.000000Z",
        "2026-09-29T13:05:00.000000Z",
    );

    let fp_missing = current_agent_run_fingerprint(&libra_dir, DEFAULT_HORIZON_RUNS, None)
        .expect("fp while missing");

    #[cfg(not(feature = "storage-sqlite"))]
    {
        let restored_oid = write_findings_blob(&libra_dir, findings_text);
        assert_eq!(restored_oid, oid);
        let fp_restored = current_agent_run_fingerprint(&libra_dir, DEFAULT_HORIZON_RUNS, None)
            .expect("fp after restore");
        assert_ne!(
            fp_missing, fp_restored,
            "agent_run fingerprint must include findings_resolvable and flip on blob recovery"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    {
        let db = setup_sqlite_memory_db().await;
        libra::internal::ai::memory::sync_agent_runs(
            &db,
            &libra_dir,
            "repo-1",
            DEFAULT_HORIZON_RUNS,
            None,
        )
        .await
        .expect("sync missing");

        let episodes = libra::internal::ai::memory::list_episodes(&db, "repo-1")
            .await
            .expect("list");
        assert_eq!(episodes.len(), 1, "episode must NOT be dropped");
        assert_eq!(episodes[0].body, "", "missing findings yields empty body");
        assert!(
            episodes[0]
                .evidence
                .iter()
                .any(|e| e.ref_id == oid && e.resolution_status == "unresolved"),
            "findings edge must be marked unresolved"
        );
        assert_eq!(
            libra::internal::ai::memory::count_unresolved_evidence(&db, "repo-1")
                .await
                .expect("count unresolved"),
            1
        );

        // Now restore the blob into `.libra/objects` without touching manifest.json!
        let restored_oid = write_findings_blob(&libra_dir, findings_text);
        assert_eq!(restored_oid, oid);

        let fp_restored = current_agent_run_fingerprint(&libra_dir, DEFAULT_HORIZON_RUNS, None)
            .expect("fp after restore");
        assert_ne!(
            fp_missing, fp_restored,
            "agent_run fingerprint must include findings_resolvable and flip on blob recovery"
        );

        // Freshness oracle must now report stale!
        assert_eq!(
            libra::internal::ai::memory::projection_is_stale_with_sources(
                &db,
                None::<&sea_orm::DatabaseConnection>,
                Some(&libra_dir),
                "repo-1",
                DEFAULT_HORIZON_RUNS,
            )
            .await
            .expect("stale check"),
            Some(true)
        );

        // Reconcile again: body and edge resolution_status must recover!
        libra::internal::ai::memory::sync_agent_runs(
            &db,
            &libra_dir,
            "repo-1",
            DEFAULT_HORIZON_RUNS,
            None,
        )
        .await
        .expect("sync recovered");
        let recovered = libra::internal::ai::memory::list_episodes(&db, "repo-1")
            .await
            .expect("list recovered");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].body, findings_text);
        assert!(
            recovered[0]
                .evidence
                .iter()
                .all(|e| e.resolution_status == "resolved"),
            "all edges must recover to resolved"
        );
        assert_eq!(
            libra::internal::ai::memory::count_unresolved_evidence(&db, "repo-1")
                .await
                .expect("count unresolved after recovery"),
            0
        );
    }

    #[cfg(feature = "storage-redb")]
    {
        let redb_dir = tempfile::tempdir().expect("redb tempdir");
        let redb_libra = make_libra_dir(redb_dir.path());
        let state_store = setup_redb_state_store(&redb_libra).await;
        let oid_rb = write_findings_blob(&redb_libra, findings_text);
        remove_loose_object(&redb_libra, &oid_rb);
        write_run_dir(
            &redb_libra,
            "run-missing-blob",
            "review",
            &["claude"],
            "4444444444444444444444444444444444444444",
            "audit retry loop",
            Some("success"),
            None,
            Some(&oid_rb),
            "2026-09-29T13:00:00.000000Z",
            "2026-09-29T13:05:00.000000Z",
        );

        libra::internal::ai::memory::sync_agent_runs_with_store(
            state_store.as_ref(),
            &redb_libra,
            "repo-rb",
            DEFAULT_HORIZON_RUNS,
            None,
        )
        .await
        .expect("redb sync missing");
        let (unres, _) = libra::internal::ai::memory::count_diagnostics_with_store(
            state_store.as_ref(),
            "repo-rb",
        )
        .await
        .expect("redb diagnostics");
        assert_eq!(unres, 1);

        let _ = write_findings_blob(&redb_libra, findings_text);
        assert_eq!(
            libra::internal::ai::memory::projection_is_stale_with_stores_and_runs(
                state_store.as_ref(),
                None,
                Some(&redb_libra),
                "repo-rb",
                DEFAULT_HORIZON_RUNS,
            )
            .await
            .expect("redb stale check"),
            Some(true)
        );
        libra::internal::ai::memory::sync_agent_runs_with_store(
            state_store.as_ref(),
            &redb_libra,
            "repo-rb",
            DEFAULT_HORIZON_RUNS,
            None,
        )
        .await
        .expect("redb sync recovered");
        let (unres_after, _) = libra::internal::ai::memory::count_diagnostics_with_store(
            state_store.as_ref(),
            "repo-rb",
        )
        .await
        .expect("redb diagnostics after");
        assert_eq!(unres_after, 0);
    }
}

/// DM-07 AC5: Enumeration sorts dirents ascending by `run_id`, bounds
/// `state.json` parses strictly by `horizon_runs`, reports `horizon_truncated`,
/// and selects the deterministic `run_id` prefix (NOT newest-N).
#[test]
fn enumeration_is_deterministic_and_parse_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let total = 40usize;
    let horizon_runs = 12usize;

    // Deliberately create runs in reverse timestamp / scrambled creation order
    // so lex-prefix selection is distinct from newest-N selection.
    for idx in (0..total).rev() {
        let run_id = format!("run-{idx:04}");
        let ts = format!("2026-09-29T10:{:02}:00.000000Z", idx % 60);
        write_run_dir(
            &libra_dir,
            &run_id,
            "review",
            &["claude"],
            "5555555555555555555555555555555555555555",
            "bounded scan",
            Some("success"),
            None,
            None,
            &ts,
            &ts,
        );
    }

    let parse_counter = AtomicUsize::new(0);
    let first = derive_agent_run_episodes(&libra_dir, "repo-1", horizon_runs, Some(&parse_counter))
        .expect("first bounded derive");
    assert_eq!(
        parse_counter.load(Ordering::SeqCst),
        horizon_runs,
        "state.json parses must never exceed memory.horizon_runs"
    );
    assert_eq!(first.state_files_parsed, horizon_runs);
    assert!(
        first.horizon_truncated,
        "exceeding horizon_runs must set horizon_truncated=true"
    );

    let expected_ids: Vec<String> = (0..horizon_runs).map(|i| format!("run-{i:04}")).collect();
    let actual_ids: Vec<String> = first
        .episodes
        .iter()
        .map(|ep| ep.source_key.clone())
        .collect();
    assert_eq!(
        actual_ids, expected_ids,
        "selection must be the deterministic ascending run_id prefix"
    );

    // Repeat derivation and verify identical fingerprint & episode order.
    let second_counter = AtomicUsize::new(0);
    let second =
        derive_agent_run_episodes(&libra_dir, "repo-1", horizon_runs, Some(&second_counter))
            .expect("second bounded derive");
    assert_eq!(second_counter.load(Ordering::SeqCst), horizon_runs);
    assert_eq!(first.fingerprint, second.fingerprint);
    assert_eq!(first.episodes, second.episodes);

    // Fingerprint-only check must honor the same parse cap.
    let fp_counter = AtomicUsize::new(0);
    let fp = current_agent_run_fingerprint(&libra_dir, horizon_runs, Some(&fp_counter))
        .expect("bounded fingerprint");
    assert_eq!(fp_counter.load(Ordering::SeqCst), horizon_runs);
    assert_eq!(fp, first.fingerprint);
}

/// DM-07 AC7: Reconciliation classifies deleted or newly-paused runs as
/// `revoked_count`, classifies still-terminal runs displaced past `horizon_runs`
/// as `aged_out_count`, persists both counts to `memory_projection_state`, and
/// deletes displaced rows from all projection tables.
#[tokio::test]
async fn run_window_revoked_and_aged_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let sha = "6666666666666666666666666666666666666666";

    // Initial 3 terminal runs inside `horizon_runs = 3`:
    // - `run-10`: will be deleted (revoked)
    // - `run-20`: will transition to paused (revoked)
    // - `run-30`: remains terminal, but will be displaced by `run-01`, `run-02`, `run-03` (aged_out)
    for id in ["run-10", "run-20", "run-30"] {
        write_run_dir(
            &libra_dir,
            id,
            "investigate",
            &["claude"],
            sha,
            "initial window",
            Some("quorum"),
            None,
            None,
            "2026-09-29T14:00:00.000000Z",
            "2026-09-29T14:01:00.000000Z",
        );
    }

    #[cfg(feature = "storage-sqlite")]
    {
        let db = setup_sqlite_memory_db().await;
        let initial =
            libra::internal::ai::memory::sync_agent_runs(&db, &libra_dir, "repo-1", 3, None)
                .await
                .expect("initial sqlite sync");
        assert_eq!(initial.projected, 3);
        assert_eq!(initial.revoked_count, 0);
        assert_eq!(initial.aged_out_count, 0);

        // Mutate disk state:
        // 1. Delete `run-10` -> revoked
        fs::remove_dir_all(libra_dir.join("sessions/agent-runs/run-10")).expect("delete run-10");
        // 2. Rewrite `run-20` as paused (non-terminal) -> revoked
        write_run_dir(
            &libra_dir,
            "run-20",
            "investigate",
            &["claude"],
            sha,
            "paused again",
            None,
            Some(json!({ "turn": 2, "agent_idx": 0, "slug": "claude", "reason": "stalled" })),
            None,
            "2026-09-29T14:00:00.000000Z",
            "2026-09-29T14:02:00.000000Z",
        );
        // 3. Add 3 lex-earlier terminal runs so `run-30` is pushed beyond horizon_runs=3 -> aged_out
        for id in ["run-01", "run-02", "run-03"] {
            write_run_dir(
                &libra_dir,
                id,
                "review",
                &["codex"],
                sha,
                "newer lex-earlier run",
                Some("success"),
                None,
                None,
                "2026-09-29T14:03:00.000000Z",
                "2026-09-29T14:04:00.000000Z",
            );
        }

        let after =
            libra::internal::ai::memory::sync_agent_runs(&db, &libra_dir, "repo-1", 3, None)
                .await
                .expect("reconcile sqlite");
        assert_eq!(after.projected, 3);
        assert!(after.horizon_truncated);
        assert_eq!(after.revoked_count, 2, "deleted + paused = 2 revoked");
        assert_eq!(
            after.aged_out_count, 1,
            "displaced terminal run-30 = 1 aged_out"
        );

        let meta = libra::internal::ai::memory::run_meta(&db, "repo-1")
            .await
            .expect("run_meta")
            .expect("run_meta present");
        assert!(meta.1, "horizon_truncated persisted");
        assert_eq!(meta.2, 2, "revoked_count persisted");
        assert_eq!(meta.3, 1, "aged_out_count persisted");

        let listed = libra::internal::ai::memory::list_episodes(&db, "repo-1")
            .await
            .expect("list after reconcile");
        let keys: Vec<&str> = listed.iter().map(|e| e.source_key.as_str()).collect();
        assert_eq!(keys, vec!["run-01", "run-02", "run-03"]);
    }

    #[cfg(feature = "storage-redb")]
    {
        let rb_dir = tempfile::tempdir().expect("rb tempdir");
        let rb_libra = make_libra_dir(rb_dir.path());
        let state_store = setup_redb_state_store(&rb_libra).await;
        for id in ["run-10", "run-20", "run-30"] {
            write_run_dir(
                &rb_libra,
                id,
                "investigate",
                &["claude"],
                sha,
                "initial window",
                Some("quorum"),
                None,
                None,
                "2026-09-29T14:00:00.000000Z",
                "2026-09-29T14:01:00.000000Z",
            );
        }
        libra::internal::ai::memory::sync_agent_runs_with_store(
            state_store.as_ref(),
            &rb_libra,
            "repo-rb",
            3,
            None,
        )
        .await
        .expect("initial redb sync");

        fs::remove_dir_all(rb_libra.join("sessions/agent-runs/run-10")).expect("delete run-10");
        write_run_dir(
            &rb_libra,
            "run-20",
            "investigate",
            &["claude"],
            sha,
            "paused",
            None,
            Some(json!({ "turn": 2, "agent_idx": 0, "slug": "claude", "reason": "stalled" })),
            None,
            "2026-09-29T14:00:00.000000Z",
            "2026-09-29T14:02:00.000000Z",
        );
        for id in ["run-01", "run-02", "run-03"] {
            write_run_dir(
                &rb_libra,
                id,
                "review",
                &["codex"],
                sha,
                "newer lex-earlier",
                Some("success"),
                None,
                None,
                "2026-09-29T14:03:00.000000Z",
                "2026-09-29T14:04:00.000000Z",
            );
        }

        let after = libra::internal::ai::memory::sync_agent_runs_with_store(
            state_store.as_ref(),
            &rb_libra,
            "repo-rb",
            3,
            None,
        )
        .await
        .expect("reconcile redb");
        assert_eq!(after.revoked_count, 2);
        assert_eq!(after.aged_out_count, 1);
        let meta =
            libra::internal::ai::memory::run_meta_with_store(state_store.as_ref(), "repo-rb")
                .await
                .expect("redb run_meta")
                .expect("redb run_meta present");
        assert!(meta.1);
        assert_eq!(meta.2, 2);
        assert_eq!(meta.3, 1);
    }

    // Silence unused-import warning when only one storage feature is enabled.
    let _ = HashKind::Sha1;
}

/// Regression (Codex Wave U R1 #3): Bounded top-K run discovery retains only
/// the `horizon_runs` lexicographically smallest `run_id`s in `O(horizon_runs)`
/// memory, sets `horizon_truncated = true`, parses `<= horizon_runs`
/// `state.json` files, and fails closed when the hard dirent cap is exceeded.
#[test]
fn bounded_top_k_discovery_and_hard_dirent_cap_fail_closed() {
    use libra::internal::ai::memory::{
        MemoryError,
        derive_agent_run::{
            current_agent_run_fingerprint_with_dir_cap, derive_agent_run_episodes_with_dir_cap,
            enumerate_run_ids_bounded_with_cap,
        },
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let libra_dir = make_libra_dir(dir.path());
    let sha = "7777777777777777777777777777777777777777";
    let total = 25usize;
    let horizon_runs = 5usize;

    // Create 25 terminal runs in scrambled order.
    for idx in (0..total).rev() {
        let run_id = format!("run-{idx:03}");
        write_run_dir(
            &libra_dir,
            &run_id,
            "review",
            &["codex"],
            sha,
            "bounded top-k check",
            Some("success"),
            None,
            None,
            "2026-09-29T15:00:00.000000Z",
            "2026-09-29T15:01:00.000000Z",
        );
    }

    let discovered =
        enumerate_run_ids_bounded_with_cap(&libra_dir, horizon_runs, 100).expect("bounded top-k");
    assert_eq!(
        discovered.run_ids,
        vec!["run-000", "run-001", "run-002", "run-003", "run-004"]
    );
    assert!(discovered.horizon_truncated);
    assert_eq!(discovered.dir_entries_scanned, total);

    let parse_counter = AtomicUsize::new(0);
    let derived = derive_agent_run_episodes_with_dir_cap(
        &libra_dir,
        "repo-topk",
        horizon_runs,
        100,
        Some(&parse_counter),
    )
    .expect("derive top-5");
    assert_eq!(parse_counter.load(Ordering::SeqCst), horizon_runs);
    assert_eq!(derived.state_files_parsed, horizon_runs);
    assert!(derived.horizon_truncated);
    let keys: Vec<&str> = derived
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();
    assert_eq!(
        keys,
        vec!["run-000", "run-001", "run-002", "run-003", "run-004"]
    );

    let fp_counter = AtomicUsize::new(0);
    let fp = current_agent_run_fingerprint_with_dir_cap(
        &libra_dir,
        horizon_runs,
        100,
        Some(&fp_counter),
    )
    .expect("fingerprint top-5");
    assert_eq!(fp_counter.load(Ordering::SeqCst), horizon_runs);
    assert_eq!(fp, derived.fingerprint);

    // Exceeding the hard dirent scan cap fails closed before parsing any state.json.
    let cap_parse_counter = AtomicUsize::new(0);
    let err = derive_agent_run_episodes_with_dir_cap(
        &libra_dir,
        "repo-topk",
        horizon_runs,
        10,
        Some(&cap_parse_counter),
    )
    .expect_err("exceeding hard dirent cap must fail closed");
    assert!(matches!(err, MemoryError::Projection(_)));
    assert_eq!(
        cap_parse_counter.load(Ordering::SeqCst),
        0,
        "failing closed on hard dirent cap must not parse any state.json"
    );

    let fp_err = current_agent_run_fingerprint_with_dir_cap(&libra_dir, horizon_runs, 10, None)
        .expect_err("fingerprint check must also fail closed past hard dirent cap");
    assert!(matches!(fp_err, MemoryError::Projection(_)));
}
