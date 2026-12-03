#![recursion_limit = "256"]

//! plan-20260926 DM-04: path fanout, `recall --path`, read-time drift, and
//! frozen `selector_version=1` ordering.
//!
//! All tests use isolated in-memory SQLite and/or isolated temporary Redb
//! repositories with zero process-global `cwd` or `env` mutation (no `#[serial]`).

use std::{collections::HashMap, sync::atomic::AtomicUsize};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use git_internal::{errors::GitError, hash::ObjectHash, internal::object::types::ObjectType};
use libra::internal::{
    ai::memory::{
        CountingTreeReader, DEFAULT_RECALL_LIMIT, DriftState, EPISODE_SELECTOR_VERSION, Episode,
        EvidenceEdge, Outcome, PathRow, SourceKind, code_path_utf8_text, content_digest,
        diff_trees_pruned, encode_code_path_b64, quote_code_path, render_recall_hit_human,
    },
    tree_plumbing::TreeObjectReader,
};

#[derive(Default)]
struct MemTreeStore {
    objects: HashMap<ObjectHash, (Vec<u8>, ObjectType)>,
}

impl MemTreeStore {
    fn put_blob(&mut self, data: &[u8]) -> ObjectHash {
        let id = ObjectHash::from_type_and_data(ObjectType::Blob, data);
        self.objects.insert(id, (data.to_vec(), ObjectType::Blob));
        id
    }

    fn put_tree(&mut self, entries: &[(Vec<u8>, bool, ObjectHash)]) -> ObjectHash {
        let mut sorted: Vec<(Vec<u8>, bool, ObjectHash)> = entries.to_vec();
        sorted.sort_by(|a, b| {
            let mut ka = a.0.clone();
            if a.1 {
                ka.push(b'/');
            }
            let mut kb = b.0.clone();
            if b.1 {
                kb.push(b'/');
            }
            ka.cmp(&kb)
        });
        let mut raw = Vec::new();
        for (name, is_tree, oid) in sorted {
            if is_tree {
                raw.extend_from_slice(b"40000 ");
            } else {
                raw.extend_from_slice(b"100644 ");
            }
            raw.extend_from_slice(&name);
            raw.push(0);
            raw.extend_from_slice(oid.as_ref());
        }
        let id = ObjectHash::from_type_and_data(ObjectType::Tree, &raw);
        self.objects.insert(id, (raw, ObjectType::Tree));
        id
    }
}

impl TreeObjectReader for MemTreeStore {
    fn get_tree_object(&self, object_id: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        self.objects
            .get(object_id)
            .cloned()
            .ok_or_else(|| GitError::ObjectNotFound(object_id.to_string()))
    }
}

fn make_episode(
    repo_id: &str,
    episode_id: Option<&str>,
    source_key: &str,
    outcome: Outcome,
    ended_at: i64,
    paths: Vec<PathRow>,
    evidence: Vec<EvidenceEdge>,
) -> Episode {
    let ep_id = episode_id
        .map(str::to_string)
        .unwrap_or_else(|| Episode::compute_episode_id(repo_id, SourceKind::Commit, source_key));
    let mut ep = Episode {
        episode_id: ep_id,
        repo_id: repo_id.to_string(),
        source_kind: SourceKind::Commit,
        source_key: source_key.to_string(),
        outcome,
        actor: Some("tester".to_string()),
        started_at: ended_at.saturating_sub(10),
        ended_at,
        anchor_commit: Some("a".repeat(40)),
        change_id: Some(source_key.to_string()),
        title: format!("commit {source_key}"),
        body: format!("body {source_key}"),
        content_digest: String::new(),
        producer: std::borrow::Cow::Borrowed("derived-v1"),
        rules_version: 1,
        evidence,
        paths,
    };
    ep.content_digest = content_digest(&ep);
    ep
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
async fn setup_redb_state_store() -> (
    tempfile::TempDir,
    std::sync::Arc<dyn libra::storage::GitStateStore>,
) {
    use libra::storage::runtime::{init_redb_repository_storage, open_git_state_store_read_write};

    let dir = tempfile::tempdir().expect("redb tempdir");
    let dot_libra = dir.path().join(".libra");
    std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
    init_redb_repository_storage(&dot_libra)
        .await
        .expect("init redb storage");
    let store = open_git_state_store_read_write(&dot_libra)
        .await
        .expect("open redb git state store");
    (dir, store)
}

#[tokio::test]
async fn recall_by_path_frozen_order() {
    let golden_raw = include_str!("fixtures/memory/recall_golden.json");
    let golden: serde_json::Value = serde_json::from_str(golden_raw).expect("parse golden json");
    assert_eq!(
        golden["selector_version"].as_i64(),
        Some(EPISODE_SELECTOR_VERSION)
    );
    let query_path = golden["query_path"]
        .as_str()
        .expect("query_path")
        .as_bytes();
    let expected_keys: Vec<String> = golden["expected_source_keys"]
        .as_array()
        .expect("expected_source_keys array")
        .iter()
        .map(|v| v.as_str().expect("key str").to_string())
        .collect();

    let repo_id = "repo-recall-order";
    let mut store = MemTreeStore::default();
    let b1 = store.put_blob(b"login");
    let b2 = store.put_blob(b"session");
    let b3 = store.put_blob(b"util");
    let auth_tree = store.put_tree(&[
        (b"login.rs".to_vec(), false, b1),
        (b"session.rs".to_vec(), false, b2),
    ]);
    let core_tree = store.put_tree(&[(b"util.rs".to_vec(), false, b3)]);
    let src_tree = store.put_tree(&[
        (b"auth".to_vec(), true, auth_tree),
        (b"core".to_vec(), true, core_tree),
    ]);
    let head_tree = store.put_tree(&[(b"src".to_vec(), true, src_tree)]);
    let b1_hex = b1.to_string();
    let b2_hex = b2.to_string();
    let b3_hex = b3.to_string();

    // Seed deliberately scrambled order covering every tier of selector_version=1:
    // exact > nearest ancestor (src/auth) > farther ancestor (src) >
    // ended_at DESC > outcome weight (failed>partial>aborted>unknown>succeeded) >
    // episode_id ASC; unrelated top-level path excluded.
    let episodes = vec![
        make_episode(
            repo_id,
            None,
            "unrelated-docs",
            Outcome::Failed,
            9999,
            vec![PathRow {
                code_path: b"docs/guide.md".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b3_hex.clone()),
                ended_at: 9999,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "ancestor-far",
            Outcome::Failed,
            5000,
            vec![PathRow {
                code_path: b"src/core/util.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b3_hex),
                ended_at: 5000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "ancestor-near-older",
            Outcome::Failed,
            2000,
            vec![PathRow {
                code_path: b"src/auth/session.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b2_hex.clone()),
                ended_at: 2000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "ancestor-near-newer",
            Outcome::Succeeded,
            4000,
            vec![PathRow {
                code_path: b"src/auth/session.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b2_hex),
                ended_at: 4000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            Some("ep-tie-b"),
            "exact-tie-b",
            Outcome::Succeeded,
            100,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 100,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            Some("ep-tie-a"),
            "exact-tie-a",
            Outcome::Succeeded,
            100,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 100,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "exact-older-failed",
            Outcome::Failed,
            500,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 500,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "exact-newer-succeeded",
            Outcome::Succeeded,
            1000,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 1000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "exact-newer-unknown",
            Outcome::Unknown,
            1000,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 1000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "exact-newer-aborted",
            Outcome::Aborted,
            1000,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 1000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "exact-newer-partial",
            Outcome::Partial,
            1000,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex.clone()),
                ended_at: 1000,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "exact-newer-failed",
            Outcome::Failed,
            1000,
            vec![PathRow {
                code_path: b"src/auth/login.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(b1_hex),
                ended_at: 1000,
            }],
            vec![],
        ),
    ];

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite");
        let res = recall_by_path(
            &db,
            repo_id,
            query_path,
            DEFAULT_RECALL_LIMIT,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite recall");
        assert_eq!(res.selector_version, 1);
        let got_keys: Vec<String> = res.hits.iter().map(|h| h.source_key.clone()).collect();
        assert_eq!(
            got_keys, expected_keys,
            "SQLite recall order must match frozen golden fixture"
        );
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), &episodes)
            .await
            .expect("project redb");
        let res = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            query_path,
            DEFAULT_RECALL_LIMIT,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("redb recall");
        assert_eq!(res.selector_version, 1);
        let got_keys: Vec<String> = res.hits.iter().map(|h| h.source_key.clone()).collect();
        assert_eq!(
            got_keys, expected_keys,
            "Redb recall order must match frozen golden fixture identically to SQLite"
        );
    }
}

#[tokio::test]
async fn path_bytes_roundtrip_canary() {
    // Exact canary byte set mandated by GC-DM-02 / DM-04:
    // ESC (\x1b), OSC (\x1b]0;title\x07), newline (\n), backslash (\), non-UTF-8 byte 0xFF.
    let canary_dir = b"dir_esc\x1b_osc\x1b]0;pwn\x07";
    let canary_file = b"nl\n_bs\\_ff\xff.bin";
    let mut canary_path = Vec::new();
    canary_path.extend_from_slice(canary_dir);
    canary_path.push(b'/');
    canary_path.extend_from_slice(canary_file);

    let utf8_path = b"dir_plain/valid.rs";

    let mut store = MemTreeStore::default();
    let canary_blob = store.put_blob(b"raw-bytes");
    let utf8_blob = store.put_blob(b"fn main() {}");
    let sub_canary = store.put_tree(&[(canary_file.to_vec(), false, canary_blob)]);
    let sub_utf8 = store.put_tree(&[(b"valid.rs".to_vec(), false, utf8_blob)]);
    let head_tree = store.put_tree(&[
        (canary_dir.to_vec(), true, sub_canary),
        (b"dir_plain".to_vec(), true, sub_utf8),
    ]);

    // Tree diff preserves exact raw Unix bytes without lossy UTF-8 conversion.
    let diff = diff_trees_pruned(&store, None, &head_tree, 777).expect("tree diff");
    let diff_canary = diff
        .iter()
        .find(|row| row.code_path == canary_path)
        .expect("canary path preserved by tree diff");
    assert_eq!(
        diff_canary.blob_oid_at_end.as_deref(),
        Some(canary_blob.to_string().as_str())
    );

    let repo_id = "repo-canary";
    let ep_canary = make_episode(
        repo_id,
        None,
        "chg-canary",
        Outcome::Succeeded,
        777,
        diff,
        vec![],
    );

    let expected_b64 = BASE64_STANDARD.encode(&canary_path);
    assert_eq!(encode_code_path_b64(&canary_path), expected_b64);
    assert!(code_path_utf8_text(&canary_path).is_none());
    assert_eq!(
        code_path_utf8_text(utf8_path).as_deref(),
        Some("dir_plain/valid.rs")
    );

    // Human quoting via quote_pathname_bytes escapes ESC, OSC, newline, backslash, and 0xFF.
    let quoted = quote_code_path(&canary_path);
    assert!(!quoted.contains('\x1b'));
    assert!(!quoted.contains('\x07'));
    assert!(!quoted.contains('\n'));
    assert!(quoted.contains("\\033"));
    assert!(quoted.contains("\\n"));
    assert!(quoted.contains("\\\\"));
    assert!(quoted.contains("\\377"));

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{list_episodes, project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        // Project, query, then wipe & re-project (rebuild roundtrip).
        for round in 0..2 {
            project_episodes(&db, std::slice::from_ref(&ep_canary))
                .await
                .expect("project canary sqlite");
            let listed = list_episodes(&db, repo_id).await.expect("list sqlite");
            assert_eq!(listed.len(), 1);
            assert!(
                listed[0].paths.iter().any(|p| p.code_path == canary_path),
                "round {round}: raw bytes must roundtrip through SQLite BLOB"
            );

            let recall = recall_by_path(
                &db,
                repo_id,
                &canary_path,
                DEFAULT_RECALL_LIMIT,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .expect("sqlite canary recall");
            assert_eq!(recall.hits.len(), 1);
            let hit = &recall.hits[0];
            assert_eq!(hit.drift, DriftState::Current);
            assert_eq!(hit.matched_path.code_path_b64, expected_b64);
            assert_eq!(hit.matched_path.code_path_text, None);

            // Verify JSON serialization emits `code_path_b64` and explicit `code_path_text: null`.
            let json = serde_json::to_value(&recall).expect("serialize recall");
            let matched = &json["hits"][0]["matched_path"];
            assert_eq!(
                matched["code_path_b64"].as_str(),
                Some(expected_b64.as_str())
            );
            assert!(matched.as_object().unwrap().contains_key("code_path_text"));
            assert!(matched["code_path_text"].is_null());

            // Valid UTF-8 sibling emits string `code_path_text`.
            let utf8_recall = recall_by_path(
                &db,
                repo_id,
                utf8_path,
                DEFAULT_RECALL_LIMIT,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .expect("sqlite utf8 recall");
            let utf8_json = serde_json::to_value(&utf8_recall).expect("serialize utf8 recall");
            assert_eq!(
                utf8_json["hits"][0]["matched_path"]["code_path_text"].as_str(),
                Some("dir_plain/valid.rs")
            );

            let human = render_recall_hit_human(hit);
            assert!(!human.contains('\x1b'));
            assert!(!human.contains('\x07'));
            assert!(human.contains("\\377"));
        }
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{
            list_episodes_with_store, project_episodes_with_store, recall_by_path_with_store,
        };

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), std::slice::from_ref(&ep_canary))
            .await
            .expect("project canary redb");
        let listed = list_episodes_with_store(state_store.as_ref(), repo_id)
            .await
            .expect("list redb");
        assert!(
            listed[0].paths.iter().any(|p| p.code_path == canary_path),
            "raw bytes must roundtrip through Redb"
        );
        let recall = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            &canary_path,
            DEFAULT_RECALL_LIMIT,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("redb canary recall");
        assert_eq!(recall.hits.len(), 1);
        assert_eq!(recall.hits[0].drift, DriftState::Current);
        assert_eq!(recall.hits[0].matched_path.code_path_b64, expected_b64);
        assert_eq!(recall.hits[0].matched_path.code_path_text, None);
    }
}

#[tokio::test]
async fn drift_states_are_exact() {
    let repo_id = "repo-drift";
    let mut store = MemTreeStore::default();
    let v1_blob = store.put_blob(b"version 1");
    let v2_blob = store.put_blob(b"version 2");
    let gone_blob = store.put_blob(b"removed later");

    // Tree at commit time: `a.rs` = v1, `b.rs` = v1, `c.rs` = gone_blob.
    let tree_v1 = store.put_tree(&[
        (b"a.rs".to_vec(), false, v1_blob),
        (b"b.rs".to_vec(), false, v1_blob),
        (b"c.rs".to_vec(), false, gone_blob),
    ]);
    // Later HEAD tree (no projection rebuild): `a.rs` unchanged (v1), `b.rs` modified (v2), `c.rs` deleted.
    let tree_head = store.put_tree(&[
        (b"a.rs".to_vec(), false, v1_blob),
        (b"b.rs".to_vec(), false, v2_blob),
    ]);

    let diff = diff_trees_pruned(&store, None, &tree_v1, 100).expect("initial diff");
    let ep = make_episode(
        repo_id,
        None,
        "chg-1",
        Outcome::Succeeded,
        100,
        diff,
        vec![],
    );

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, std::slice::from_ref(&ep))
            .await
            .expect("project sqlite");

        // Against tree_v1: all three paths are `current`.
        for p in [b"a.rs".as_slice(), b"b.rs", b"c.rs"] {
            let r = recall_by_path(&db, repo_id, p, 10, false, &store, Some(&tree_v1), None)
                .await
                .expect("recall v1");
            assert_eq!(r.hits.len(), 1);
            assert_eq!(r.hits[0].drift, DriftState::Current);
        }

        // Against tree_head (read-time only, projection unchanged): exact 3 states!
        let ra = recall_by_path(
            &db,
            repo_id,
            b"a.rs",
            10,
            false,
            &store,
            Some(&tree_head),
            None,
        )
        .await
        .expect("recall a");
        let rb = recall_by_path(
            &db,
            repo_id,
            b"b.rs",
            10,
            false,
            &store,
            Some(&tree_head),
            None,
        )
        .await
        .expect("recall b");
        let rc = recall_by_path(
            &db,
            repo_id,
            b"c.rs",
            10,
            false,
            &store,
            Some(&tree_head),
            None,
        )
        .await
        .expect("recall c");
        assert_eq!(ra.hits[0].drift, DriftState::Current);
        assert_eq!(rb.hits[0].drift, DriftState::Changed);
        assert_eq!(rc.hits[0].drift, DriftState::PathGone);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), std::slice::from_ref(&ep))
            .await
            .expect("project redb");

        let ra = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            b"a.rs",
            10,
            false,
            &store,
            Some(&tree_head),
            None,
        )
        .await
        .expect("redb recall a");
        let rb = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            b"b.rs",
            10,
            false,
            &store,
            Some(&tree_head),
            None,
        )
        .await
        .expect("redb recall b");
        let rc = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            b"c.rs",
            10,
            false,
            &store,
            Some(&tree_head),
            None,
        )
        .await
        .expect("redb recall c");
        assert_eq!(ra.hits[0].drift, DriftState::Current);
        assert_eq!(rb.hits[0].drift, DriftState::Changed);
        assert_eq!(rc.hits[0].drift, DriftState::PathGone);
    }
}

#[tokio::test]
async fn drift_resolution_is_bounded_by_limit() {
    assert_eq!(DEFAULT_RECALL_LIMIT, 20, "default recall limit must be 20");
    let repo_id = "repo-bounded-drift";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"content");
    let head_tree = store.put_tree(&[(b"hot.rs".to_vec(), false, blob)]);
    let blob_hex = blob.to_string();

    let episodes: Vec<Episode> = (0..35)
        .map(|i| {
            make_episode(
                repo_id,
                None,
                &format!("chg-{i:02}"),
                Outcome::Succeeded,
                1000 + i,
                vec![PathRow {
                    code_path: b"hot.rs".to_vec(),
                    change_kind: "modified".to_string(),
                    blob_oid_at_end: Some(blob_hex.clone()),
                    ended_at: 1000 + i,
                }],
                vec![],
            )
        })
        .collect();

    #[cfg(feature = "storage-sqlite")]
    {
        use std::sync::atomic::Ordering;

        use libra::internal::ai::memory::{project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite");

        let default_counter = AtomicUsize::new(0);
        let default_res = recall_by_path(
            &db,
            repo_id,
            b"hot.rs",
            DEFAULT_RECALL_LIMIT,
            false,
            &store,
            Some(&head_tree),
            Some(&default_counter),
        )
        .await
        .expect("default recall");
        assert_eq!(default_res.hits.len(), 20);
        assert_eq!(default_counter.load(Ordering::SeqCst), 20);

        let small_counter = AtomicUsize::new(0);
        let small_res = recall_by_path(
            &db,
            repo_id,
            b"hot.rs",
            5,
            false,
            &store,
            Some(&head_tree),
            Some(&small_counter),
        )
        .await
        .expect("limit=5 recall");
        assert_eq!(small_res.hits.len(), 5);
        assert_eq!(small_counter.load(Ordering::SeqCst), 5);
    }

    #[cfg(feature = "storage-redb")]
    {
        use std::sync::atomic::Ordering;

        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), &episodes)
            .await
            .expect("project redb");

        let counter = AtomicUsize::new(0);
        let res = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            b"hot.rs",
            7,
            false,
            &store,
            Some(&head_tree),
            Some(&counter),
        )
        .await
        .expect("redb bounded recall");
        assert_eq!(res.hits.len(), 7);
        assert_eq!(counter.load(Ordering::SeqCst), 7);
    }
}

#[test]
fn pruned_tree_diff_object_read_budget() {
    // DM-04 Performance budget fixture:
    // Depth 6, 5000 total leaves:
    // - 3 changed leaves => tree_objects_read <= 2 * (1 + 6 * 3) = 38
    // - 0 changed leaves => tree_objects_read <= 2
    //
    // Layout: 10 top-level dirs (d0..d9), each with 5 level-2 dirs, each with
    // 5 level-3 dirs, each with 2 level-4 dirs, each with 2 level-5 dirs, each
    // containing 5 leaf files at depth 6: 10 * 5 * 5 * 2 * 2 * 5 = 5000 leaves!
    let mut store = MemTreeStore::default();
    let mut leaf_blobs = Vec::with_capacity(5000);
    for idx in 0..5000usize {
        leaf_blobs.push(store.put_blob(format!("leaf-v1-{idx}").as_bytes()));
    }

    fn build_tree_level(
        store: &mut MemTreeStore,
        blobs: &[ObjectHash],
        base_idx: usize,
        depth: usize,
    ) -> ObjectHash {
        match depth {
            1 => {
                // 10 children of 500 leaves each
                let entries: Vec<(Vec<u8>, bool, ObjectHash)> = (0..10)
                    .map(|i| {
                        let sub = build_tree_level(store, blobs, base_idx + i * 500, 2);
                        (format!("l1_{i}").into_bytes(), true, sub)
                    })
                    .collect();
                store.put_tree(&entries)
            }
            2 => {
                // 5 children of 100 leaves each
                let entries: Vec<(Vec<u8>, bool, ObjectHash)> = (0..5)
                    .map(|i| {
                        let sub = build_tree_level(store, blobs, base_idx + i * 100, 3);
                        (format!("l2_{i}").into_bytes(), true, sub)
                    })
                    .collect();
                store.put_tree(&entries)
            }
            3 => {
                // 5 children of 20 leaves each
                let entries: Vec<(Vec<u8>, bool, ObjectHash)> = (0..5)
                    .map(|i| {
                        let sub = build_tree_level(store, blobs, base_idx + i * 20, 4);
                        (format!("l3_{i}").into_bytes(), true, sub)
                    })
                    .collect();
                store.put_tree(&entries)
            }
            4 => {
                // 2 children of 10 leaves each
                let entries: Vec<(Vec<u8>, bool, ObjectHash)> = (0..2)
                    .map(|i| {
                        let sub = build_tree_level(store, blobs, base_idx + i * 10, 5);
                        (format!("l4_{i}").into_bytes(), true, sub)
                    })
                    .collect();
                store.put_tree(&entries)
            }
            5 => {
                // 2 children of 5 leaves each
                let entries: Vec<(Vec<u8>, bool, ObjectHash)> = (0..2)
                    .map(|i| {
                        let sub = build_tree_level(store, blobs, base_idx + i * 5, 6);
                        (format!("l5_{i}").into_bytes(), true, sub)
                    })
                    .collect();
                store.put_tree(&entries)
            }
            6 => {
                // 5 leaf files at depth 6
                let entries: Vec<(Vec<u8>, bool, ObjectHash)> = (0..5)
                    .map(|i| {
                        (
                            format!("file_{i}.rs").into_bytes(),
                            false,
                            blobs[base_idx + i],
                        )
                    })
                    .collect();
                store.put_tree(&entries)
            }
            _ => unreachable!(),
        }
    }

    let root_v1 = build_tree_level(&mut store, &leaf_blobs, 0, 1);

    // Modify exactly 3 leaves spread across 3 separate top-level subtrees.
    let mut blobs_v2 = leaf_blobs;
    blobs_v2[17] = store.put_blob(b"leaf-v2-17");
    blobs_v2[2345] = store.put_blob(b"leaf-v2-2345");
    blobs_v2[4999] = store.put_blob(b"leaf-v2-4999");
    let root_v2 = build_tree_level(&mut store, &blobs_v2, 0, 1);

    // 0 changed leaves: <= 2 reads.
    let zero_reader = CountingTreeReader::new(&store);
    let zero_diff =
        diff_trees_pruned(&zero_reader, Some(&root_v1), &root_v1, 100).expect("zero diff");
    assert!(zero_diff.is_empty());
    assert!(
        zero_reader.reads() <= 2,
        "0 changed leaves read {} tree objects (budget <= 2)",
        zero_reader.reads()
    );

    // 3 changed leaves across depth 6: <= 2 * (1 + 6 * 3) = 38 reads!
    let diff_reader = CountingTreeReader::new(&store);
    let diff = diff_trees_pruned(&diff_reader, Some(&root_v1), &root_v2, 200).expect("3-leaf diff");
    assert_eq!(diff.len(), 3, "exactly 3 modified leaves must be emitted");
    assert!(diff.iter().all(|row| row.change_kind == "modified"));
    assert!(
        diff_reader.reads() <= 38,
        "3 changed leaves at depth 6 read {} tree objects (budget <= 38)",
        diff_reader.reads()
    );
}

#[tokio::test]
async fn temporal_edges_are_never_citations() {
    let repo_id = "repo-temporal";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"fn check() {}");
    let head_tree = store.put_tree(&[(b"src/check.rs".to_vec(), false, blob)]);

    let ep = make_episode(
        repo_id,
        None,
        "chg-temporal",
        Outcome::Succeeded,
        500,
        vec![PathRow {
            code_path: b"src/check.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob.to_string()),
            ended_at: 500,
        }],
        vec![
            EvidenceEdge {
                kind: "commit".to_string(),
                ref_id: "commit-abc".to_string(),
                link_confidence: "identity".to_string(),
                resolution_status: "resolved".to_string(),
            },
            EvidenceEdge {
                kind: "operation".to_string(),
                ref_id: "op-123".to_string(),
                link_confidence: "operation".to_string(),
                resolution_status: "resolved".to_string(),
            },
            EvidenceEdge {
                kind: "checkpoint".to_string(),
                ref_id: "cp-temporal-1".to_string(),
                link_confidence: "temporal".to_string(),
                resolution_status: "resolved".to_string(),
            },
        ],
    );

    let assert_adr_dm_11 = |res: &libra::internal::ai::memory::RecallResult| {
        assert_eq!(res.hits.len(), 1);
        let hit = &res.hits[0];

        // JSON check: temporal edge NEVER in `citations`, ALWAYS tagged with `"confidence": "temporal"` in `evidence`.
        let json = serde_json::to_value(hit).expect("serialize recall hit");
        let citations = json["citations"].as_array().expect("citations array");
        assert_eq!(citations.len(), 2);
        assert!(
            citations
                .iter()
                .all(|c| c["confidence"].as_str() != Some("temporal")
                    && c["ref_id"].as_str() != Some("cp-temporal-1")),
            "ADR-DM-11: temporal edges must never appear in citations: {citations:?}"
        );
        let evidence = json["evidence"].as_array().expect("evidence array");
        let temporal = evidence
            .iter()
            .find(|e| e["ref_id"].as_str() == Some("cp-temporal-1"))
            .expect("temporal edge preserved in evidence");
        assert_eq!(temporal["confidence"].as_str(), Some("temporal"));
        assert_eq!(temporal["link_confidence"].as_str(), Some("temporal"));

        // Human output check: `citations:` line excludes temporal edge, separate line tags `[confidence: temporal]`.
        let human = render_recall_hit_human(hit);
        let citation_line = human
            .lines()
            .find(|l| l.contains("citations:"))
            .expect("citations line");
        assert!(
            !citation_line.contains("cp-temporal-1"),
            "human citations line must never contain temporal edge: {citation_line}"
        );
        assert!(
            human.contains("cp-temporal-1 [confidence: temporal]"),
            "human output must explicitly tag temporal edge confidence: {human}"
        );
    };

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, std::slice::from_ref(&ep))
            .await
            .expect("project sqlite");
        let res = recall_by_path(
            &db,
            repo_id,
            b"src/check.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite recall");
        assert_adr_dm_11(&res);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), std::slice::from_ref(&ep))
            .await
            .expect("project redb");
        let res = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            b"src/check.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("redb recall");
        assert_adr_dm_11(&res);
    }
}

#[tokio::test]
async fn recall_rejects_overlong_and_overdeep_paths_and_supports_nested_ancestors() {
    use libra::internal::ai::memory::{MAX_RECALL_PATH_BYTES, MAX_RECALL_PATH_DEPTH};

    let repo_id = "repo-path-caps";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"nested");
    let sub_c = store.put_tree(&[(b"sibling.rs".to_vec(), false, blob)]);
    let sub_b = store.put_tree(&[(b"c".to_vec(), true, sub_c)]);
    let sub_a = store.put_tree(&[(b"b".to_vec(), true, sub_b)]);
    let head_tree = store.put_tree(&[(b"a".to_vec(), true, sub_a)]);

    let ep = make_episode(
        repo_id,
        None,
        "nested-ancestor",
        Outcome::Failed,
        900,
        vec![PathRow {
            code_path: b"a/b/c/sibling.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob.to_string()),
            ended_at: 900,
        }],
        vec![],
    );

    let over_depth = vec!["d"; MAX_RECALL_PATH_DEPTH + 1].join("/");
    let over_bytes = vec![b'x'; MAX_RECALL_PATH_BYTES + 1];
    let valid_nested_query = b"a/b/c/d/e/target.rs";

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, std::slice::from_ref(&ep))
            .await
            .expect("project sqlite");

        assert!(
            recall_by_path(
                &db,
                repo_id,
                over_depth.as_bytes(),
                10,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .is_err(),
            "SQLite recall must reject path exceeding max depth"
        );
        assert!(
            recall_by_path(
                &db,
                repo_id,
                &over_bytes,
                10,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .is_err(),
            "SQLite recall must reject path exceeding max byte length"
        );

        let res = recall_by_path(
            &db,
            repo_id,
            valid_nested_query,
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SQLite nested ancestor recall");
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].source_key, "nested-ancestor");
        // a/b/c/d/e/target.rs -> a/b/c/d/e (2) -> a/b/c/d (3) -> a/b/c (4)
        assert_eq!(res.hits[0].match_rank, 4);
        assert_eq!(res.hits[0].match_kind, "ancestor-3");
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), std::slice::from_ref(&ep))
            .await
            .expect("project redb");

        assert!(
            recall_by_path_with_store(
                state_store.as_ref(),
                repo_id,
                over_depth.as_bytes(),
                10,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .is_err(),
            "Redb recall must reject path exceeding max depth"
        );
        assert!(
            recall_by_path_with_store(
                state_store.as_ref(),
                repo_id,
                &over_bytes,
                10,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .is_err(),
            "Redb recall must reject path exceeding max byte length"
        );

        let res = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            valid_nested_query,
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("Redb nested ancestor recall");
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].source_key, "nested-ancestor");
        assert_eq!(res.hits[0].match_rank, 4);
        assert_eq!(res.hits[0].match_kind, "ancestor-3");
    }
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_bounded_path_recall_returns_exact_top_limit_across_ranks() {
    use std::sync::atomic::Ordering;

    use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

    let repo_id = "repo-redb-bounded-recall";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"body");
    let sub = store.put_tree(&[(b"target.rs".to_vec(), false, blob)]);
    let pkg = store.put_tree(&[
        (b"sibling.rs".to_vec(), false, blob),
        (b"sub".to_vec(), true, sub),
    ]);
    let head_tree = store.put_tree(&[
        (b"hot.rs".to_vec(), false, blob),
        (b"pkg".to_vec(), true, pkg),
    ]);
    let blob_hex = blob.to_string();

    let mut episodes = Vec::new();
    // 100 episodes touching `hot.rs` with mixed outcomes and ties on ended_at.
    for i in 0..100i64 {
        let outcome = match i % 5 {
            0 => Outcome::Succeeded,
            1 => Outcome::Unknown,
            2 => Outcome::Aborted,
            3 => Outcome::Partial,
            _ => Outcome::Failed,
        };
        let ended_at = 1000 + (i / 5) * 10;
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("hot-{i:03}"),
            outcome,
            ended_at,
            vec![PathRow {
                code_path: b"hot.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at,
            }],
            vec![EvidenceEdge {
                kind: "commit".to_string(),
                ref_id: blob_hex.clone(),
                link_confidence: "identity".to_string(),
                resolution_status: "resolved".to_string(),
            }],
        ));
    }
    // 100 unrelated episodes that must never be hydrated for `hot.rs` / `pkg/...`.
    for i in 0..100i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("other-{i:03}"),
            Outcome::Failed,
            9000 + i,
            vec![PathRow {
                code_path: format!("unrelated/mod_{i:03}.rs").into_bytes(),
                change_kind: "added".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 9000 + i,
            }],
            vec![],
        ));
    }
    // 3 exact matches on `pkg/sub/target.rs` + 10 ancestor matches on `pkg/sibling.rs`.
    for i in 0..3i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("pkg-exact-{i}"),
            Outcome::Succeeded,
            500 + i,
            vec![
                PathRow {
                    code_path: b"pkg/sub/target.rs".to_vec(),
                    change_kind: "modified".to_string(),
                    blob_oid_at_end: Some(blob_hex.clone()),
                    ended_at: 500 + i,
                },
                PathRow {
                    code_path: b"pkg/sibling.rs".to_vec(),
                    change_kind: "modified".to_string(),
                    blob_oid_at_end: Some(blob_hex.clone()),
                    ended_at: 500 + i,
                },
            ],
            vec![],
        ));
    }
    for i in 0..10i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("pkg-anc-{i:02}"),
            Outcome::Failed,
            8000 + i,
            vec![
                PathRow {
                    code_path: b"pkg/z_second.rs".to_vec(),
                    change_kind: "modified".to_string(),
                    blob_oid_at_end: Some(blob_hex.clone()),
                    ended_at: 8000 + i,
                },
                PathRow {
                    code_path: b"pkg/a_first.rs".to_vec(),
                    change_kind: "modified".to_string(),
                    blob_oid_at_end: Some(blob_hex.clone()),
                    ended_at: 8000 + i,
                },
            ],
            vec![],
        ));
    }

    let (_tmp, state_store) = setup_redb_state_store().await;
    project_episodes_with_store(state_store.as_ref(), &episodes)
        .await
        .expect("project redb batch");

    // 1. Exact top-5 on `hot.rs`: top timestamp group `ended_at = 1190` (i=95..99),
    // ordered by outcome weight DESC: Failed (99), Partial (98), Aborted (97), Unknown (96), Succeeded (95).
    let drift_counter = AtomicUsize::new(0);
    let hot_res = recall_by_path_with_store(
        state_store.as_ref(),
        repo_id,
        b"hot.rs",
        5,
        false,
        &store,
        Some(&head_tree),
        Some(&drift_counter),
    )
    .await
    .expect("redb hot.rs recall");
    assert_eq!(drift_counter.load(Ordering::SeqCst), 5);
    let hot_keys: Vec<&str> = hot_res.hits.iter().map(|h| h.source_key.as_str()).collect();
    assert_eq!(
        hot_keys,
        vec!["hot-099", "hot-098", "hot-097", "hot-096", "hot-095"]
    );

    // 2. Cross-rank spill: `pkg/sub/target.rs` with limit=5 returns all 3 exact
    // hits (rank 0) followed by the top 2 ancestor hits under `pkg/` (rank 3),
    // each picking its lexicographically smallest matched path (`pkg/a_first.rs`).
    let pkg_res = recall_by_path_with_store(
        state_store.as_ref(),
        repo_id,
        b"pkg/sub/target.rs",
        5,
        false,
        &store,
        Some(&head_tree),
        None,
    )
    .await
    .expect("redb pkg recall");
    let pkg_keys: Vec<&str> = pkg_res.hits.iter().map(|h| h.source_key.as_str()).collect();
    assert_eq!(
        pkg_keys,
        vec![
            "pkg-exact-2",
            "pkg-exact-1",
            "pkg-exact-0",
            "pkg-anc-09",
            "pkg-anc-08"
        ]
    );
    assert_eq!(pkg_res.hits[0].match_rank, 0);
    assert_eq!(pkg_res.hits[3].match_rank, 3);
    assert_eq!(
        pkg_res.hits[3].matched_path.code_path_text.as_deref(),
        Some("pkg/a_first.rs")
    );

    // Verify 100% SQLite parity when `storage-sqlite` is enabled.
    #[cfg(feature = "storage-sqlite")]
    {
        use libra::internal::ai::memory::{project_episodes, recall_by_path};

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite batch");

        let sql_hot = recall_by_path(
            &db,
            repo_id,
            b"hot.rs",
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite hot recall");
        assert_eq!(
            sql_hot
                .hits
                .iter()
                .map(|h| h.source_key.as_str())
                .collect::<Vec<_>>(),
            hot_keys
        );

        let sql_pkg = recall_by_path(
            &db,
            repo_id,
            b"pkg/sub/target.rs",
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite pkg recall");
        assert_eq!(
            sql_pkg
                .hits
                .iter()
                .map(|h| h.source_key.as_str())
                .collect::<Vec<_>>(),
            pkg_keys
        );
        assert_eq!(
            sql_pkg.hits[3].matched_path.code_path_text.as_deref(),
            Some("pkg/a_first.rs")
        );
    }
}

#[tokio::test]
async fn recall_rejects_zero_and_unbounded_limits_without_panicking() {
    use libra::internal::ai::memory::MAX_RECALL_LIMIT;

    let repo_id = "repo-limit-bounds";
    let store = MemTreeStore::default();
    let bad_limits = [0usize, MAX_RECALL_LIMIT + 1, 999_999_999_999, usize::MAX];

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{recall_by_path, recall_by_path_with_store},
            storage::{GitStateStore, SqliteGitStateStore},
        };

        let db = setup_sqlite_memory_db().await;
        let sql_store = SqliteGitStateStore::from_connection(db.clone(), false);
        for bad in bad_limits {
            assert!(
                recall_by_path(&db, repo_id, b"src/lib.rs", bad, false, &store, None, None)
                    .await
                    .is_err(),
                "SQLite recall_by_path must reject limit={bad}"
            );
            assert!(
                recall_by_path_with_store(
                    &sql_store,
                    repo_id,
                    b"src/lib.rs",
                    bad,
                    false,
                    &store,
                    None,
                    None,
                )
                .await
                .is_err(),
                "SQLite recall_by_path_with_store must reject limit={bad}"
            );
            assert!(
                sql_store
                    .recall_memory_episodes_by_path(repo_id, b"src/lib.rs", bad)
                    .await
                    .is_err(),
                "SqliteGitStateStore::recall_memory_episodes_by_path must reject limit={bad}"
            );
        }
        // Upper bound MAX_RECALL_LIMIT on an empty DB succeeds cleanly.
        let ok = recall_by_path(
            &db,
            repo_id,
            b"src/lib.rs",
            MAX_RECALL_LIMIT,
            false,
            &store,
            None,
            None,
        )
        .await
        .expect("SQLite MAX_RECALL_LIMIT on empty DB must succeed");
        assert!(ok.hits.is_empty());
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::recall_by_path_with_store;

        let (_tmp, state_store) = setup_redb_state_store().await;
        for bad in bad_limits {
            assert!(
                recall_by_path_with_store(
                    state_store.as_ref(),
                    repo_id,
                    b"src/lib.rs",
                    bad,
                    false,
                    &store,
                    None,
                    None,
                )
                .await
                .is_err(),
                "Redb recall_by_path_with_store must reject limit={bad} without panicking"
            );
            assert!(
                state_store
                    .recall_memory_episodes_by_path(repo_id, b"src/lib.rs", bad)
                    .await
                    .is_err(),
                "RedbGitStateStore::recall_memory_episodes_by_path must reject limit={bad} without panicking"
            );
        }
        // Upper bound MAX_RECALL_LIMIT on an empty Redb store succeeds cleanly without over-allocating.
        let ok = recall_by_path_with_store(
            state_store.as_ref(),
            repo_id,
            b"src/lib.rs",
            MAX_RECALL_LIMIT,
            false,
            &store,
            None,
            None,
        )
        .await
        .expect("Redb MAX_RECALL_LIMIT on empty DB must succeed");
        assert!(ok.hits.is_empty());
    }
}

#[tokio::test]
async fn recall_enforces_candidate_scan_budget_on_sqlite_and_redb() {
    let repo_id = "repo-scan-budget";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"content");
    let head_tree = store.put_tree(&[(b"exact.rs".to_vec(), false, blob)]);
    let blob_hex = blob.to_string();

    let mut episodes = Vec::new();
    // 12 high-fanout episodes under `huge/`.
    for i in 0..12i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("huge-{i:02}"),
            Outcome::Succeeded,
            1000 + i,
            vec![PathRow {
                code_path: format!("huge/file_{i:02}.rs").into_bytes(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 1000 + i,
            }],
            vec![],
        ));
    }
    // 2 exact-match episodes for `exact.rs`.
    for i in 0..2i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("exact-{i}"),
            Outcome::Failed,
            2000 + i,
            vec![PathRow {
                code_path: b"exact.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 2000 + i,
            }],
            vec![],
        ));
    }
    // 10 exact-match episodes on `same_ts.rs` with identical ended_at so exact-rank
    // scanning cannot early-stop before scanning past a small budget.
    for i in 0..10i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("tie-{i:02}"),
            Outcome::Succeeded,
            500,
            vec![PathRow {
                code_path: b"same_ts.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 500,
            }],
            vec![],
        ));
    }

    let expected_top5 = vec!["huge-11", "huge-10", "huge-09", "huge-08", "huge-07"];

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                project_episodes, recall_by_path_with_scan_budget,
                recall_by_path_with_store_and_scan_budget,
            },
            storage::SqliteGitStateStore,
        };

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite");
        let sql_store = SqliteGitStateStore::from_connection(db.clone(), false);

        // Exceeding scan budget fails closed on direct SQLite recall.
        let err = recall_by_path_with_scan_budget(
            &db,
            repo_id,
            b"huge/missing.rs",
            5,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err("SQLite direct recall must fail closed when candidate scan exceeds budget");
        assert!(
            err.to_string().contains("budget"),
            "expected scan budget error, got: {err}"
        );

        // Exceeding scan budget fails closed on SqliteGitStateStore recall.
        let store_err = recall_by_path_with_store_and_scan_budget(
            &sql_store,
            repo_id,
            b"huge/missing.rs",
            5,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err(
            "SqliteGitStateStore recall must fail closed when candidate scan exceeds budget",
        );
        assert!(
            store_err.to_string().contains("budget"),
            "expected scan budget error, got: {store_err}"
        );

        // Within budget returns exact top-5 ranked hits.
        let ok = recall_by_path_with_scan_budget(
            &db,
            repo_id,
            b"huge/missing.rs",
            5,
            12,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SQLite recall within budget succeeds");
        assert_eq!(
            ok.hits
                .iter()
                .map(|h| h.source_key.as_str())
                .collect::<Vec<_>>(),
            expected_top5
        );

        let ok_store = recall_by_path_with_store_and_scan_budget(
            &sql_store,
            repo_id,
            b"huge/missing.rs",
            5,
            12,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SqliteGitStateStore recall within budget succeeds");
        assert_eq!(
            ok_store
                .hits
                .iter()
                .map(|h| h.source_key.as_str())
                .collect::<Vec<_>>(),
            expected_top5
        );

        // Narrow exact query stays well within small budget.
        let exact_ok = recall_by_path_with_scan_budget(
            &db,
            repo_id,
            b"exact.rs",
            5,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SQLite exact query within budget succeeds");
        assert_eq!(exact_ok.hits.len(), 2);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{
            project_episodes_with_store, recall_by_path_with_store_and_scan_budget,
        };

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), &episodes)
            .await
            .expect("project redb");

        // High-fanout directory exceeding scan budget fails closed.
        let err = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"huge/missing.rs",
            5,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err("Redb directory recall must fail closed when candidate scan exceeds budget");
        assert!(
            err.to_string().contains("budget"),
            "expected scan budget error, got: {err}"
        );

        // Exact-rank high-tie scan exceeding budget also fails closed.
        let exact_tie_err = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"same_ts.rs",
            5,
            6,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err("Redb exact-rank recall must fail closed when candidate scan exceeds budget");
        assert!(
            exact_tie_err.to_string().contains("budget"),
            "expected scan budget error, got: {exact_tie_err}"
        );

        // Within budget returns exact top-5 ranked hits matching SQLite.
        let ok = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"huge/missing.rs",
            5,
            12,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("Redb recall within budget succeeds");
        assert_eq!(
            ok.hits
                .iter()
                .map(|h| h.source_key.as_str())
                .collect::<Vec<_>>(),
            expected_top5
        );

        let exact_ok = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"exact.rs",
            5,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("Redb exact query within budget succeeds");
        assert_eq!(exact_ok.hits.len(), 2);
    }
}

#[tokio::test]
async fn recall_rejects_zero_and_over_max_scan_budgets_on_sqlite_and_redb() {
    use libra::internal::ai::memory::MAX_RECALL_SCAN_CANDIDATES;

    let repo_id = "repo-scan-budget-bounds";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"fn bounded() {}");
    let head_tree = store.put_tree(&[(b"bounded.rs".to_vec(), false, blob)]);
    let ep = make_episode(
        repo_id,
        None,
        "chg-bounded",
        Outcome::Succeeded,
        500,
        vec![PathRow {
            code_path: b"bounded.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob.to_string()),
            ended_at: 500,
        }],
        vec![],
    );

    let invalid_budgets = [0usize, MAX_RECALL_SCAN_CANDIDATES + 1, usize::MAX];
    let valid_budgets = [1usize, 5, MAX_RECALL_SCAN_CANDIDATES];

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                project_episodes, recall_by_path_with_scan_budget,
                recall_by_path_with_store_and_scan_budget,
            },
            storage::{GitStateStore, SqliteGitStateStore},
        };

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, std::slice::from_ref(&ep))
            .await
            .expect("project sqlite");
        let sql_store = SqliteGitStateStore::from_connection(db.clone(), false);

        for bad in invalid_budgets {
            let direct_err = recall_by_path_with_scan_budget(
                &db,
                repo_id,
                b"bounded.rs",
                5,
                bad,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("SQLite recall_by_path_with_scan_budget must reject {bad}"));
            assert!(
                direct_err.to_string().contains("budget"),
                "expected budget error for {bad}, got: {direct_err}"
            );

            let via_store_err = recall_by_path_with_store_and_scan_budget(
                &sql_store,
                repo_id,
                b"bounded.rs",
                5,
                bad,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .err()
            .unwrap_or_else(|| {
                panic!("SQLite recall_by_path_with_store_and_scan_budget must reject {bad}")
            });
            assert!(
                via_store_err.to_string().contains("budget"),
                "expected budget error for {bad}, got: {via_store_err}"
            );

            let storage_err = sql_store
                .recall_memory_episodes_by_path_with_budget(repo_id, b"bounded.rs", 5, bad)
                .await
                .err()
                .unwrap_or_else(|| {
                    panic!(
                        "SqliteGitStateStore::recall_memory_episodes_by_path_with_budget must reject {bad}"
                    )
                });
            assert!(
                storage_err.to_string().contains("budget"),
                "expected storage budget error for {bad}, got: {storage_err}"
            );
        }

        for good in valid_budgets {
            let res = recall_by_path_with_scan_budget(
                &db,
                repo_id,
                b"bounded.rs",
                5,
                good,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .unwrap_or_else(|err| panic!("SQLite recall with budget={good} must succeed: {err}"));
            assert_eq!(res.hits.len(), 1);

            let res_store = recall_by_path_with_store_and_scan_budget(
                &sql_store,
                repo_id,
                b"bounded.rs",
                5,
                good,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .unwrap_or_else(|err| {
                panic!("SQLite store recall with budget={good} must succeed: {err}")
            });
            assert_eq!(res_store.hits.len(), 1);

            let raw = sql_store
                .recall_memory_episodes_by_path_with_budget(repo_id, b"bounded.rs", 5, good)
                .await
                .unwrap_or_else(|err| {
                    panic!("SqliteGitStateStore recall with budget={good} must succeed: {err}")
                });
            assert_eq!(raw.len(), 1);
        }
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{
            project_episodes_with_store, recall_by_path_with_store_and_scan_budget,
        };

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), std::slice::from_ref(&ep))
            .await
            .expect("project redb");

        for bad in invalid_budgets {
            let via_store_err = recall_by_path_with_store_and_scan_budget(
                state_store.as_ref(),
                repo_id,
                b"bounded.rs",
                5,
                bad,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .err()
            .unwrap_or_else(|| {
                panic!("Redb recall_by_path_with_store_and_scan_budget must reject {bad}")
            });
            assert!(
                via_store_err.to_string().contains("budget"),
                "expected budget error for {bad}, got: {via_store_err}"
            );

            let storage_err = state_store
                .recall_memory_episodes_by_path_with_budget(repo_id, b"bounded.rs", 5, bad)
                .await
                .err()
                .unwrap_or_else(|| {
                    panic!(
                        "RedbGitStateStore::recall_memory_episodes_by_path_with_budget must reject {bad}"
                    )
                });
            assert!(
                storage_err.to_string().contains("budget"),
                "expected storage budget error for {bad}, got: {storage_err}"
            );
        }

        for good in valid_budgets {
            let res_store = recall_by_path_with_store_and_scan_budget(
                state_store.as_ref(),
                repo_id,
                b"bounded.rs",
                5,
                good,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .unwrap_or_else(|err| {
                panic!("Redb store recall with budget={good} must succeed: {err}")
            });
            assert_eq!(res_store.hits.len(), 1);

            let raw = state_store
                .recall_memory_episodes_by_path_with_budget(repo_id, b"bounded.rs", 5, good)
                .await
                .unwrap_or_else(|err| {
                    panic!("RedbGitStateStore recall with budget={good} must succeed: {err}")
                });
            assert_eq!(raw.len(), 1);
        }
    }
}

#[tokio::test]
async fn recall_preserves_custom_producer_across_repeated_recalls_without_leaking() {
    use std::borrow::Cow;

    let repo_id = "repo-custom-producer";
    let custom_producer = "custom-producer-v2/non-default";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"fn producer_test() {}");
    let head_tree = store.put_tree(&[
        (b"custom.rs".to_vec(), false, blob),
        (b"default.rs".to_vec(), false, blob),
    ]);

    let mut ep_custom = make_episode(
        repo_id,
        None,
        "chg-custom-producer",
        Outcome::Failed,
        600,
        vec![PathRow {
            code_path: b"custom.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob.to_string()),
            ended_at: 600,
        }],
        vec![],
    );
    ep_custom.producer = Cow::Owned(custom_producer.to_string());

    let ep_default = make_episode(
        repo_id,
        None,
        "chg-default-producer",
        Outcome::Succeeded,
        500,
        vec![PathRow {
            code_path: b"default.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob.to_string()),
            ended_at: 500,
        }],
        vec![],
    );
    let episodes = vec![ep_custom.clone(), ep_default.clone()];

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                project_episodes, read_episode, read_episode_with_store, recall_by_path,
                recall_by_path_with_store,
            },
            storage::{GitStateStore, SqliteGitStateStore},
        };

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite");
        let sql_store = SqliteGitStateStore::from_connection(db.clone(), false);

        for _ in 0..16 {
            let direct = recall_by_path(
                &db,
                repo_id,
                b"custom.rs",
                5,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .expect("sqlite direct recall");
            assert_eq!(direct.hits.len(), 1);
            assert_eq!(direct.hits[0].episode_id, ep_custom.episode_id);

            let via_store = recall_by_path_with_store(
                &sql_store,
                repo_id,
                b"custom.rs",
                5,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .expect("sqlite store recall");
            assert_eq!(via_store.hits.len(), 1);
            assert_eq!(via_store.hits[0].episode_id, ep_custom.episode_id);

            let raw = sql_store
                .recall_memory_episodes_by_path(repo_id, b"custom.rs", 5)
                .await
                .expect("sqlite storage recall");
            assert_eq!(raw.len(), 1);
            assert_eq!(raw[0].episode.producer, custom_producer);

            let read_direct = read_episode(&db, repo_id, &ep_custom.episode_id)
                .await
                .expect("read_episode")
                .expect("custom episode present");
            assert!(matches!(
                read_direct.producer,
                Cow::Owned(ref value) if value == custom_producer
            ));

            let read_via_store =
                read_episode_with_store(&sql_store, repo_id, &ep_custom.episode_id)
                    .await
                    .expect("read_episode_with_store")
                    .expect("custom episode present");
            assert!(matches!(
                read_via_store.producer,
                Cow::Owned(ref value) if value == custom_producer
            ));

            let read_default = read_episode(&db, repo_id, &ep_default.episode_id)
                .await
                .expect("read default episode")
                .expect("default episode present");
            assert!(matches!(read_default.producer, Cow::Borrowed("derived-v1")));
        }
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{
            project_episodes_with_store, read_episode_with_store, recall_by_path_with_store,
        };

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), &episodes)
            .await
            .expect("project redb");

        for _ in 0..16 {
            let via_store = recall_by_path_with_store(
                state_store.as_ref(),
                repo_id,
                b"custom.rs",
                5,
                false,
                &store,
                Some(&head_tree),
                None,
            )
            .await
            .expect("redb store recall");
            assert_eq!(via_store.hits.len(), 1);
            assert_eq!(via_store.hits[0].episode_id, ep_custom.episode_id);

            let raw = state_store
                .recall_memory_episodes_by_path(repo_id, b"custom.rs", 5)
                .await
                .expect("redb storage recall");
            assert_eq!(raw.len(), 1);
            assert_eq!(raw[0].episode.producer, custom_producer);

            let read_via_store =
                read_episode_with_store(state_store.as_ref(), repo_id, &ep_custom.episode_id)
                    .await
                    .expect("redb read_episode_with_store")
                    .expect("custom episode present");
            assert!(matches!(
                read_via_store.producer,
                Cow::Owned(ref value) if value == custom_producer
            ));

            let read_default =
                read_episode_with_store(state_store.as_ref(), repo_id, &ep_default.episode_id)
                    .await
                    .expect("redb read default episode")
                    .expect("default episode present");
            assert!(matches!(read_default.producer, Cow::Borrowed("derived-v1")));
        }
    }
}

/// Codex R4 #4: SQLite and Redb must share identical rank-by-rank early-stop
/// semantics so an exact hit (or Rank 1 directory hit) with `limit = 1` and a
/// small scan budget succeeds even when lower-ranked descendants/siblings
/// greatly outnumber the scan budget.
#[tokio::test]
async fn recall_exact_hit_early_stops_before_lower_rank_descendants_parity() {
    let repo_id = "repo-rank-early-stop-parity";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"fn early_stop() {}");
    let head_tree = store.put_tree(&[(b"marker.rs".to_vec(), false, blob)]);
    let blob_hex = blob.to_string();

    let mut episodes = Vec::new();
    // 1 exact hit for `src/foo.rs` (Rank 0).
    episodes.push(make_episode(
        repo_id,
        None,
        "exact-foo",
        Outcome::Succeeded,
        1000,
        vec![PathRow {
            code_path: b"src/foo.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob_hex.clone()),
            ended_at: 1000,
        }],
        vec![],
    ));
    // 10 Rank 1 descendants under `src/foo.rs/...` + 15 Rank 2 siblings under `src/...`
    // (25 lower-ranked rows >> budget=5).
    for i in 0..10i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("desc-{i:02}"),
            Outcome::Failed,
            2000 + i,
            vec![PathRow {
                code_path: format!("src/foo.rs/child_{i:02}.rs").into_bytes(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 2000 + i,
            }],
            vec![],
        ));
    }
    for i in 0..15i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("sib-{i:02}"),
            Outcome::Failed,
            3000 + i,
            vec![PathRow {
                code_path: format!("src/sibling_{i:02}.rs").into_bytes(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 3000 + i,
            }],
            vec![],
        ));
    }

    // Also test Rank 1 early-stop before Rank 2: 2 directory hits under `pkg/mod/`
    // plus 15 ancestor sibling hits under `pkg/`.
    episodes.push(make_episode(
        repo_id,
        None,
        "mod-older",
        Outcome::Succeeded,
        500,
        vec![PathRow {
            code_path: b"pkg/mod/a.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob_hex.clone()),
            ended_at: 500,
        }],
        vec![],
    ));
    episodes.push(make_episode(
        repo_id,
        None,
        "mod-newer",
        Outcome::Succeeded,
        600,
        vec![PathRow {
            code_path: b"pkg/mod/b.rs".to_vec(),
            change_kind: "modified".to_string(),
            blob_oid_at_end: Some(blob_hex.clone()),
            ended_at: 600,
        }],
        vec![],
    ));
    for i in 0..15i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("pkg-sib-{i:02}"),
            Outcome::Failed,
            4000 + i,
            vec![PathRow {
                code_path: format!("pkg/other_{i:02}.rs").into_bytes(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 4000 + i,
            }],
            vec![],
        ));
    }

    // 10 exact-rank same-timestamp ties to confirm exact-rank overflow parity on both backends.
    for i in 0..10i64 {
        episodes.push(make_episode(
            repo_id,
            None,
            &format!("exact-tie-{i:02}"),
            Outcome::Succeeded,
            777,
            vec![PathRow {
                code_path: b"tied/file.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 777,
            }],
            vec![],
        ));
    }

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{
                project_episodes, recall_by_path_with_scan_budget,
                recall_by_path_with_store_and_scan_budget,
            },
            storage::SqliteGitStateStore,
        };

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite");
        let sql_store = SqliteGitStateStore::from_connection(db.clone(), false);

        // Rank 0 exact hit with limit=1, budget=5 must succeed despite 25 descendants/siblings.
        let direct_exact = recall_by_path_with_scan_budget(
            &db,
            repo_id,
            b"src/foo.rs",
            1,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SQLite direct recall must early-stop on Rank 0 exact hit");
        assert_eq!(direct_exact.hits.len(), 1);
        assert_eq!(direct_exact.hits[0].source_key, "exact-foo");
        assert_eq!(direct_exact.hits[0].match_rank, 0);

        let store_exact = recall_by_path_with_store_and_scan_budget(
            &sql_store,
            repo_id,
            b"src/foo.rs",
            1,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SqliteGitStateStore recall must early-stop on Rank 0 exact hit");
        assert_eq!(store_exact.hits.len(), 1);
        assert_eq!(store_exact.hits[0].source_key, "exact-foo");
        assert_eq!(store_exact.hits[0].match_rank, 0);

        // Rank 1 directory hit with limit=1, budget=5 must early-stop before 15 Rank 2 siblings.
        let direct_dir = recall_by_path_with_scan_budget(
            &db,
            repo_id,
            b"pkg/mod",
            1,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SQLite direct recall must early-stop after Rank 1");
        assert_eq!(direct_dir.hits.len(), 1);
        assert_eq!(direct_dir.hits[0].source_key, "mod-newer");
        assert_eq!(direct_dir.hits[0].match_rank, 1);

        let store_dir = recall_by_path_with_store_and_scan_budget(
            &sql_store,
            repo_id,
            b"pkg/mod",
            1,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("SqliteGitStateStore recall must early-stop after Rank 1");
        assert_eq!(store_dir.hits.len(), 1);
        assert_eq!(store_dir.hits[0].source_key, "mod-newer");
        assert_eq!(store_dir.hits[0].match_rank, 1);

        // Exact-rank high-tie scan exceeding budget must still fail closed on SQLite.
        let direct_tie_err = recall_by_path_with_scan_budget(
            &db,
            repo_id,
            b"tied/file.rs",
            5,
            6,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err("SQLite direct exact tie exceeding budget must fail closed");
        assert!(direct_tie_err.to_string().contains("budget"));

        let store_tie_err = recall_by_path_with_store_and_scan_budget(
            &sql_store,
            repo_id,
            b"tied/file.rs",
            5,
            6,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err("SqliteGitStateStore exact tie exceeding budget must fail closed");
        assert!(store_tie_err.to_string().contains("budget"));
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{
            project_episodes_with_store, recall_by_path_with_store_and_scan_budget,
        };

        let (_tmp, state_store) = setup_redb_state_store().await;
        project_episodes_with_store(state_store.as_ref(), &episodes)
            .await
            .expect("project redb");

        let redb_exact = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"src/foo.rs",
            1,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("Redb recall must early-stop on Rank 0 exact hit");
        assert_eq!(redb_exact.hits.len(), 1);
        assert_eq!(redb_exact.hits[0].source_key, "exact-foo");
        assert_eq!(redb_exact.hits[0].match_rank, 0);

        let redb_dir = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"pkg/mod",
            1,
            5,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("Redb recall must early-stop after Rank 1");
        assert_eq!(redb_dir.hits.len(), 1);
        assert_eq!(redb_dir.hits[0].source_key, "mod-newer");
        assert_eq!(redb_dir.hits[0].match_rank, 1);

        let redb_tie_err = recall_by_path_with_store_and_scan_budget(
            state_store.as_ref(),
            repo_id,
            b"tied/file.rs",
            5,
            6,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect_err("Redb exact tie exceeding budget must fail closed");
        assert!(redb_tie_err.to_string().contains("budget"));
    }
}

/// Codex R4 #5: History rows stored on the exact farthest ancestor prefix
/// (`top_prefix`, e.g. `src`) and intermediate exact prefixes (`src/a`) as well
/// as punctuation-adjacent siblings (`src/a.rs` where `.` < `/`) must be
/// recalled at identical ranks across SQLite direct, `SqliteGitStateStore`, and
/// `RedbGitStateStore`.
#[tokio::test]
async fn recall_includes_exact_farthest_ancestor_top_prefix_parity() {
    let repo_id = "repo-top-prefix-exact-parity";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"fn ancestor() {}");
    let head_tree = store.put_tree(&[(b"src".to_vec(), false, blob)]);
    let blob_hex = blob.to_string();

    let episodes_only_top = vec![
        make_episode(
            repo_id,
            None,
            "exact-top-src",
            Outcome::Succeeded,
            500,
            vec![PathRow {
                code_path: b"src".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 500,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "unrelated-docs",
            Outcome::Failed,
            9999,
            vec![PathRow {
                code_path: b"docs/readme.md".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 9999,
            }],
            vec![],
        ),
    ];

    let episodes_full = vec![
        episodes_only_top[0].clone(),
        episodes_only_top[1].clone(),
        make_episode(
            repo_id,
            None,
            "exact-mid-src-a",
            Outcome::Succeeded,
            400,
            vec![PathRow {
                code_path: b"src/a".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 400,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "sibling-dot-src-a-rs",
            Outcome::Succeeded,
            450,
            vec![PathRow {
                code_path: b"src/a.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 450,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "sibling-other",
            Outcome::Succeeded,
            300,
            vec![PathRow {
                code_path: b"src/other/file.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex),
                ended_at: 300,
            }],
            vec![],
        ),
    ];

    let expected_only_top = [("exact-top-src", 4usize, "ancestor-3", "src")];
    let expected_full = [
        ("exact-mid-src-a", 3usize, "ancestor-2", "src/a"),
        ("exact-top-src", 4usize, "ancestor-3", "src"),
        ("sibling-dot-src-a-rs", 4usize, "ancestor-3", "src/a.rs"),
        ("sibling-other", 4usize, "ancestor-3", "src/other/file.rs"),
    ];

    let summarize = |res: &libra::internal::ai::memory::RecallResult| {
        res.hits
            .iter()
            .map(|h| {
                (
                    h.source_key.clone(),
                    h.match_rank,
                    h.match_kind.clone(),
                    h.matched_path.code_path.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected_only_top_owned: Vec<(String, usize, String, String)> = expected_only_top
        .iter()
        .map(|(k, r, mk, p)| ((*k).to_string(), *r, (*mk).to_string(), (*p).to_string()))
        .collect();
    let expected_full_owned: Vec<(String, usize, String, String)> = expected_full
        .iter()
        .map(|(k, r, mk, p)| ((*k).to_string(), *r, (*mk).to_string(), (*p).to_string()))
        .collect();

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{project_episodes, recall_by_path, recall_by_path_with_store},
            storage::SqliteGitStateStore,
        };

        // Case 1: Only exact `top_prefix` (`src`) exists.
        let db_only = setup_sqlite_memory_db().await;
        project_episodes(&db_only, &episodes_only_top)
            .await
            .expect("project sqlite only_top");
        let sql_store_only = SqliteGitStateStore::from_connection(db_only.clone(), false);

        let direct_only = recall_by_path(
            &db_only,
            repo_id,
            b"src/a/b/c.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite direct only_top");
        assert_eq!(summarize(&direct_only), expected_only_top_owned);

        let store_only = recall_by_path_with_store(
            &sql_store_only,
            repo_id,
            b"src/a/b/c.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite store only_top");
        assert_eq!(summarize(&store_only), expected_only_top_owned);

        // Case 2: Exact `top_prefix`, exact intermediate ancestor, and `.`-adjacent sibling.
        let db_full = setup_sqlite_memory_db().await;
        project_episodes(&db_full, &episodes_full)
            .await
            .expect("project sqlite full");
        let sql_store_full = SqliteGitStateStore::from_connection(db_full.clone(), false);

        let direct_full = recall_by_path(
            &db_full,
            repo_id,
            b"src/a/b/c.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite direct full");
        assert_eq!(summarize(&direct_full), expected_full_owned);

        let store_full = recall_by_path_with_store(
            &sql_store_full,
            repo_id,
            b"src/a/b/c.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite store full");
        assert_eq!(summarize(&store_full), expected_full_owned);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp1, state_only) = setup_redb_state_store().await;
        project_episodes_with_store(state_only.as_ref(), &episodes_only_top)
            .await
            .expect("project redb only_top");
        let redb_only = recall_by_path_with_store(
            state_only.as_ref(),
            repo_id,
            b"src/a/b/c.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("redb only_top");
        assert_eq!(summarize(&redb_only), expected_only_top_owned);

        let (_tmp2, state_full) = setup_redb_state_store().await;
        project_episodes_with_store(state_full.as_ref(), &episodes_full)
            .await
            .expect("project redb full");
        let redb_full = recall_by_path_with_store(
            state_full.as_ref(),
            repo_id,
            b"src/a/b/c.rs",
            10,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("redb full");
        assert_eq!(summarize(&redb_full), expected_full_owned);
    }
}

/// Codex R5 Finding #1 regression: when `memory_episode_path.ended_at` differs
/// from `memory_episode.ended_at`, Rank 0 exact-path recall must NOT early-stop
/// on the path timestamp and skip an episode with a newer `episode.ended_at`.
/// Verified across SQLite direct, `SqliteGitStateStore`, and `RedbGitStateStore`.
#[tokio::test]
async fn recall_exact_path_does_not_skip_newer_episode_when_path_ended_at_mismatches_parity() {
    let repo_id = "repo-path-ep-ended-at-mismatch";
    let mut store = MemTreeStore::default();
    let blob = store.put_blob(b"mismatch-check");
    let src_tree = store.put_tree(&[(b"a.rs".to_vec(), false, blob)]);
    let head_tree = store.put_tree(&[(b"src".to_vec(), true, src_tree)]);
    let blob_hex = blob.to_string();

    // Row 1 has a HIGH path index timestamp (200) matching its episode (200),
    // so an `exact_ts_consistent` heuristic would consider timestamps consistent
    // and break early before reading Row 2, whose path timestamp is LOW (50)
    // while its actual episode `ended_at` is NEWEST (500)!
    let episodes = vec![
        make_episode(
            repo_id,
            None,
            "older-consistent",
            Outcome::Succeeded,
            200,
            vec![PathRow {
                code_path: b"src/a.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex.clone()),
                ended_at: 200,
            }],
            vec![],
        ),
        make_episode(
            repo_id,
            None,
            "newest-with-low-path-ts",
            Outcome::Succeeded,
            500,
            vec![PathRow {
                code_path: b"src/a.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(blob_hex),
                ended_at: 50,
            }],
            vec![],
        ),
    ];

    #[cfg(feature = "storage-sqlite")]
    {
        use libra::{
            internal::ai::memory::{project_episodes, recall_by_path, recall_by_path_with_store},
            storage::SqliteGitStateStore,
        };

        let db = setup_sqlite_memory_db().await;
        project_episodes(&db, &episodes)
            .await
            .expect("project sqlite mismatch episodes");
        let sql_store = SqliteGitStateStore::from_connection(db.clone(), false);

        let direct = recall_by_path(
            &db,
            repo_id,
            b"src/a.rs",
            1,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite direct mismatch recall");
        assert_eq!(direct.hits.len(), 1);
        assert_eq!(direct.hits[0].source_key, "newest-with-low-path-ts");
        assert_eq!(direct.hits[0].ended_at, 500);

        let via_store = recall_by_path_with_store(
            &sql_store,
            repo_id,
            b"src/a.rs",
            1,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("sqlite store mismatch recall");
        assert_eq!(via_store.hits.len(), 1);
        assert_eq!(via_store.hits[0].source_key, "newest-with-low-path-ts");
        assert_eq!(via_store.hits[0].ended_at, 500);
    }

    #[cfg(feature = "storage-redb")]
    {
        use libra::internal::ai::memory::{project_episodes_with_store, recall_by_path_with_store};

        let (_tmp, redb_store) = setup_redb_state_store().await;
        project_episodes_with_store(redb_store.as_ref(), &episodes)
            .await
            .expect("project redb mismatch episodes");
        let via_redb = recall_by_path_with_store(
            redb_store.as_ref(),
            repo_id,
            b"src/a.rs",
            1,
            false,
            &store,
            Some(&head_tree),
            None,
        )
        .await
        .expect("redb mismatch recall");
        assert_eq!(via_redb.hits.len(), 1);
        assert_eq!(via_redb.hits[0].source_key, "newest-with-low-path-ts");
        assert_eq!(via_redb.hits[0].ended_at, 500);
    }
}
