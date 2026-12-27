use std::{collections::BTreeMap, fs, path::Path};

use libra::utils::index_tx::{PendingResolveUndo, ResolveUndoStage};

use super::*;

fn loose_object_path(repo: &Path, oid: &str) -> std::path::PathBuf {
    repo.join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..])
}

fn write_unreachable_blob(repo: &Path, contents: &str) -> String {
    let output = run_libra_command_with_stdin(
        &["hash-object", "-t", "blob", "-w", "--stdin"],
        repo,
        contents,
    );
    assert_cli_success(&output, "hash-object unreachable blob");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn assert_object_exists(repo: &Path, oid: &str, context: &str) {
    assert_cli_success(&run_libra_command(&["cat-file", "-e", oid], repo), context);
}

async fn insert_unknown_repo_object_index(repo: &Path, oid: &str) {
    let store = libra::storage::runtime::open_git_store_read_write(&repo.join(".libra"))
        .await
        .expect("open git store");
    store
        .upsert_object_index_batch(&[libra::storage::git_store::ObjectIndexRecord {
            repo_id: "unknown-repo".to_string(),
            o_id: oid.to_string(),
            o_type: "blob".to_string(),
            o_size: 1,
            created_at: 0,
            is_synced: false,
        }])
        .await
        .expect("insert unknown-repo object_index row");
}

async fn unknown_repo_object_index_exists(repo: &Path, oid: &str) -> bool {
    let store = libra::storage::runtime::open_git_store_read_only(&repo.join(".libra"))
        .await
        .expect("open git store");
    store
        .get_object_index("unknown-repo", oid)
        .await
        .expect("query unknown-repo object_index row")
        .is_some()
}

fn storage_snapshot(repo: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let storage = repo.join(".libra");
    walkdir::WalkDir::new(&storage)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .map(|entry| {
            let entry = entry.expect("walk .libra");
            let relative = entry
                .path()
                .strip_prefix(&storage)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = if entry.file_type().is_dir() {
                None
            } else {
                Some(fs::read(entry.path()).expect("read snapshot file"))
            };
            (relative, bytes)
        })
        .collect()
}

fn create_orphan_commit_tree(repo: &Path) -> (String, String, String) {
    let blob = write_unreachable_blob(repo, "orphan closure blob\n");
    let blob_raw = hex::decode(&blob).unwrap();
    let mut raw_tree = Vec::new();
    raw_tree.extend_from_slice(b"100644 orphan.txt\0");
    raw_tree.extend_from_slice(&blob_raw);
    let fixture = repo.join(".orphan-tree-fixture");
    fs::write(&fixture, raw_tree).expect("write raw tree fixture");
    let output = run_libra_command(
        &["hash-object", "-t", "tree", "-w", fixture.to_str().unwrap()],
        repo,
    );
    fs::remove_file(fixture).expect("remove raw tree fixture");
    assert_cli_success(&output, "hash-object orphan tree");
    let tree = String::from_utf8(output.stdout).unwrap().trim().to_string();
    let output = run_libra_command(&["commit-tree", &tree, "-m", "orphan prune root"], repo);
    assert_cli_success(&output, "commit-tree orphan root");
    let commit = String::from_utf8(output.stdout).unwrap().trim().to_string();
    (commit, tree, blob)
}

#[test]
fn prune_dry_run_is_byte_identical_and_real_prune_removes_same_object() {
    let repo = create_committed_repo_via_cli();
    let orphan = write_unreachable_blob(repo.path(), "standalone prune orphan\n");
    let head = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let before = storage_snapshot(repo.path());

    let dry = run_libra_command(&["prune", "-n"], repo.path());
    assert_cli_success(&dry, "prune -n");
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        format!("{orphan} blob\n")
    );
    assert_eq!(storage_snapshot(repo.path()), before);
    assert!(loose_object_path(repo.path(), &orphan).is_file());

    let real = run_libra_command(&["prune"], repo.path());
    assert_cli_success(&real, "prune");
    assert!(real.stdout.is_empty(), "default prune must be silent");
    assert!(!loose_object_path(repo.path(), &orphan).exists());
    assert_object_exists(repo.path(), &head, "reachable HEAD survives prune");

    let second = run_libra_command(&["prune", "--verbose"], repo.path());
    assert_cli_success(&second, "verbose prune without candidates");
    assert!(second.stdout.is_empty());
}

#[tokio::test]
async fn prune_removes_unknown_repo_object_index_for_absent_and_blank_repo_id() {
    for blank in [false, true] {
        let repo = create_committed_repo_via_cli();
        let orphan = write_unreachable_blob(repo.path(), "unknown-repo prune victim\n");
        insert_unknown_repo_object_index(repo.path(), &orphan).await;
        let config =
            libra::storage::runtime::open_repo_config_store_read_write(&repo.path().join(".libra"))
                .await
                .expect("open repo config store");
        if blank {
            libra::internal::config::ConfigKv::set_with_store(
                config.as_ref(),
                "libra.repoid",
                "",
                false,
            )
            .await
            .expect("write blank repo id");
        } else {
            libra::internal::config::ConfigKv::unset_all_with_store(
                config.as_ref(),
                "libra.repoid",
            )
            .await
            .expect("remove repo id");
        }
        drop(config);
        assert!(unknown_repo_object_index_exists(repo.path(), &orphan).await);

        let output = run_libra_command(&["prune", "--expire=now"], repo.path());
        assert_cli_success(&output, "prune unknown-repo object_index row");
        assert!(!loose_object_path(repo.path(), &orphan).exists());
        assert!(!unknown_repo_object_index_exists(repo.path(), &orphan).await);
    }
}

#[test]
fn prune_expire_cutoffs_and_output_modes() {
    let repo = create_committed_repo_via_cli();
    let orphan = write_unreachable_blob(repo.path(), "prune expire orphan\n");

    for expire in ["1.hour.ago", "never"] {
        let output =
            run_libra_command(&["prune", "-n", &format!("--expire={expire}")], repo.path());
        assert_cli_success(&output, "prune with preserving cutoff");
        assert!(output.stdout.is_empty(), "{expire} kept a fresh object");
        assert!(loose_object_path(repo.path(), &orphan).is_file());
    }

    let json = run_libra_command(
        &["--json", "prune", "-n", "--expire=now", "--no-progress"],
        repo.path(),
    );
    assert_cli_success(&json, "JSON prune dry-run");
    let envelope: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(envelope["command"], "prune");
    assert_eq!(envelope["data"]["dry_run"], true);
    assert_eq!(envelope["data"]["objects"][0]["object_id"], orphan.as_str());
    assert!(loose_object_path(repo.path(), &orphan).is_file());

    let quiet = run_libra_command(&["--quiet", "prune", "-n", "--expire=now"], repo.path());
    assert_cli_success(&quiet, "quiet prune dry-run");
    assert!(quiet.stdout.is_empty());

    let real = run_libra_command(&["prune", "--verbose", "--expire=now"], repo.path());
    assert_cli_success(&real, "verbose prune --expire=now");
    assert_eq!(
        String::from_utf8(real.stdout).unwrap(),
        format!("{orphan} blob\n")
    );
    assert!(!loose_object_path(repo.path(), &orphan).exists());
}

#[test]
fn prune_explicit_head_preserves_its_complete_closure() {
    let repo = create_committed_repo_via_cli();
    let (commit, tree, blob) = create_orphan_commit_tree(repo.path());
    let unrelated = write_unreachable_blob(repo.path(), "unrelated prune victim\n");

    let dry = run_libra_command(&["prune", "-n", &commit], repo.path());
    assert_cli_success(&dry, "prune dry-run with explicit head");
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        format!("{unrelated} blob\n")
    );

    let real = run_libra_command(&["prune", &commit], repo.path());
    assert_cli_success(&real, "prune with explicit head");
    for oid in [&commit, &tree, &blob] {
        assert_object_exists(repo.path(), oid, "explicit head closure survives");
    }
    assert!(!loose_object_path(repo.path(), &unrelated).exists());

    let invalid = run_libra_command(&["prune", "-n", "not-an-object"], repo.path());
    assert_eq!(invalid.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&invalid.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn prune_expire_now_preserves_resolve_undo_b0_through_b3_and_head() {
    let repo = create_committed_repo_via_cli();
    let stage0 = write_unreachable_blob(repo.path(), "resolve undo B0\n");
    let stage1 = write_unreachable_blob(repo.path(), "resolve undo B1\n");
    let stage2 = write_unreachable_blob(repo.path(), "resolve undo B2\n");
    let stage3 = write_unreachable_blob(repo.path(), "resolve undo B3\n");
    let tree = libra_stdout(&["write-tree"], repo.path())
        .trim()
        .to_string();
    let head = libra_stdout(
        &["commit-tree", &tree, "-m", "resolve undo orphan head"],
        repo.path(),
    )
    .trim()
    .to_string();
    let unrelated = write_unreachable_blob(repo.path(), "resolve undo unrelated\n");
    let index_path = repo.path().join(".libra/index");
    let index = git_internal::internal::index::Index::load(&index_path).expect("load index");
    let stage = |hash: &str| {
        Some(ResolveUndoStage {
            mode: 0o100644,
            hash: hash.to_string(),
        })
    };
    libra::utils::index_tx::publish_with_resolve_undo(
        &index,
        &index_path,
        &[PendingResolveUndo {
            path: "conflict.txt".to_string(),
            head: head.clone(),
            stage0_mode: 0o100644,
            stage0_hash: stage0.clone(),
            stage1: stage(&stage1),
            stage2: stage(&stage2),
            stage3: stage(&stage3),
        }],
    )
    .expect("publish resolve-undo fixture");

    let output = run_libra_command(&["prune", "--expire=now"], repo.path());
    assert_cli_success(&output, "prune with resolve-undo roots");
    for oid in [&stage0, &stage1, &stage2, &stage3, &head] {
        assert_object_exists(repo.path(), oid, "resolve-undo root survives prune");
    }
    assert!(!loose_object_path(repo.path(), &unrelated).exists());
}

#[test]
fn prune_corrupt_resolve_undo_fails_closed_without_deleting() {
    let repo = create_committed_repo_via_cli();
    let orphan = write_unreachable_blob(repo.path(), "corrupt journal victim\n");
    let index_path = repo.path().join(".libra/index");
    let index = git_internal::internal::index::Index::load(&index_path).expect("load index");
    libra::utils::index_tx::publish_with_resolve_undo(
        &index,
        &index_path,
        &[PendingResolveUndo {
            path: "conflict.txt".to_string(),
            head: libra_stdout(&["rev-parse", "HEAD"], repo.path())
                .trim()
                .to_string(),
            stage0_mode: 0o100644,
            stage0_hash: orphan.clone(),
            stage1: None,
            stage2: None,
            stage3: None,
        }],
    )
    .expect("publish journal before corruption");
    fs::write(
        libra::utils::index_tx::journal_path(&index_path),
        b"not valid resolve undo json",
    )
    .expect("corrupt journal");

    let output = run_libra_command(&["prune", "--expire=now"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("resolve-undo"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(loose_object_path(repo.path(), &orphan).is_file());
}

#[test]
fn prune_explicit_head_honors_shallow_boundary() {
    let repo = create_committed_repo_via_cli();
    let (parent, tree, blob) = create_orphan_commit_tree(repo.path());
    let output = run_libra_command(
        &[
            "commit-tree",
            &tree,
            "-p",
            &parent,
            "-m",
            "shallow explicit prune head",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "commit-tree shallow explicit head");
    let head = String::from_utf8(output.stdout).unwrap().trim().to_string();
    fs::remove_file(loose_object_path(repo.path(), &parent)).expect("remove shallow parent");
    fs::write(repo.path().join(".libra/shallow"), format!("{head}\n"))
        .expect("write shallow boundary");
    let unrelated = write_unreachable_blob(repo.path(), "shallow prune victim\n");

    let dry = run_libra_command(&["prune", "-n", "--expire=now", &head], repo.path());
    assert_cli_success(&dry, "prune dry-run at shallow explicit head");
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        format!("{unrelated} blob\n")
    );

    let real = run_libra_command(&["prune", "--expire=now", &head], repo.path());
    assert_cli_success(&real, "prune at shallow explicit head");
    for oid in [&head, &tree, &blob] {
        assert_object_exists(repo.path(), oid, "shallow explicit head closure survives");
    }
    assert!(!loose_object_path(repo.path(), &unrelated).exists());
}

#[test]
fn prune_after_remove_index_ignores_empty_resolve_undo_journal() {
    let repo = create_committed_repo_via_cli();
    let orphan = write_unreachable_blob(repo.path(), "indexless prune victim\n");
    let index_path = repo.path().join(".libra/index");
    let index = git_internal::internal::index::Index::load(&index_path).expect("load index");
    libra::utils::index_tx::publish_with_resolve_undo(
        &index,
        &index_path,
        &[PendingResolveUndo {
            path: "conflict.txt".to_string(),
            head: libra_stdout(&["rev-parse", "HEAD"], repo.path())
                .trim()
                .to_string(),
            stage0_mode: 0o100644,
            stage0_hash: orphan.clone(),
            stage1: None,
            stage2: None,
            stage3: None,
        }],
    )
    .expect("publish journal before index removal");
    libra::utils::index_tx::remove_index(&index_path).expect("remove index");

    let output = run_libra_command(&["prune", "--expire=now"], repo.path());
    assert_cli_success(&output, "prune after remove-index");
    assert!(!loose_object_path(repo.path(), &orphan).exists());
}

#[tokio::test]
async fn prune_defers_live_traces_inflight_writes_without_deleting() {
    let repo = create_committed_repo_via_cli();
    let orphan = write_unreachable_blob(repo.path(), "in-flight prune victim\n");
    let marker = libra::internal::ai::history::TracesInflightMarker::new(
        "prune-inflight-session",
        "prune-inflight-attempt",
        chrono::Utc::now().timestamp_millis(),
    );
    let metadata =
        libra::storage::runtime::open_repo_metadata_store_read_write(&repo.path().join(".libra"))
            .await
            .expect("open repository metadata store");
    libra::internal::ai::traces::write_traces_inflight_marker_with_metadata_store(
        metadata.as_ref(),
        &marker,
    )
    .await
    .expect("write live traces-inflight marker");
    drop(metadata);

    let dry = run_libra_command(&["prune", "-n", "--expire=now"], repo.path());
    assert_cli_success(&dry, "dry-run remains available during agent writes");
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        format!("{orphan} blob\n")
    );

    let real = run_libra_command(&["prune", "--expire=now"], repo.path());
    assert_cli_success(&real, "prune defers during agent writes");
    assert!(
        String::from_utf8_lossy(&real.stderr).contains("deferred loose-object prune"),
        "{}",
        String::from_utf8_lossy(&real.stderr)
    );
    assert!(loose_object_path(repo.path(), &orphan).is_file());
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prune_remote_s3_dry_run_zero_write_and_reads_explicit_head() {
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Router,
        extract::State,
        http::{HeaderValue, Method, StatusCode, Uri, header},
        response::{IntoResponse, Response},
    };
    use sea_orm::{ConnectionTrait, Statement};

    let sqlite_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let repo = tempdir().expect("tempdir remote prune dry-run");
    let p = repo.path();
    assert_cli_success(
        &super::read_tree_test::rt_run_with_env(&["init", "--vault=false"], p, &sqlite_env),
        "init sqlite remote prune fixture",
    );
    super::configure_identity_via_cli(p);
    fs::write(p.join("tracked.txt"), "remote prune head\n").unwrap();
    assert_cli_success(
        &super::read_tree_test::rt_run_with_env(&["add", "tracked.txt"], p, &sqlite_env),
        "add remote prune head",
    );
    assert_cli_success(
        &super::read_tree_test::rt_run_with_env(
            &["commit", "-m", "remote prune head", "--no-verify"],
            p,
            &sqlite_env,
        ),
        "commit remote prune head",
    );
    let (head, _, explicit_blob) = create_orphan_commit_tree(p);
    let explicit_key = format!("{}/{}", &explicit_blob[..2], &explicit_blob[2..]);
    let orphan = write_unreachable_blob(p, "remote prune orphan\n");

    let objects_dir = p.join(".libra/objects");
    let mut remote_objects = HashMap::new();
    for (relative, bytes) in super::read_tree_test::rt_snapshot_dir_bytes(&objects_dir) {
        remote_objects.insert(relative, bytes);
    }
    let orphan_bytes = fs::read(loose_object_path(p, &orphan)).expect("read orphan bytes");
    fs::remove_dir_all(&objects_dir).expect("remove local objects");
    let orphan_path = loose_object_path(p, &orphan);
    fs::create_dir_all(orphan_path.parent().unwrap()).expect("recreate orphan fanout");
    fs::write(&orphan_path, orphan_bytes).expect("restore local prune candidate");

    let db_path = p.join(".libra/libra.db");
    let conn = libra::internal::db::open_database_without_migrations(&db_path)
        .await
        .expect("open sqlite");
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM schema_versions WHERE version = (SELECT MAX(version) FROM schema_versions)"
            .to_string(),
    ))
    .await
    .expect("delete latest schema version");
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM config_kv WHERE key = 'libra.repoid'".to_string(),
    ))
    .await
    .expect("delete repo id");
    conn.execute_raw(Statement::from_string(
        backend,
        "PRAGMA wal_checkpoint(TRUNCATE)".to_string(),
    ))
    .await
    .expect("checkpoint sqlite");
    conn.close().await.expect("close sqlite");
    let before = storage_snapshot(p);

    let get_hits = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct MockS3State {
        bucket: String,
        objects: Arc<HashMap<String, Vec<u8>>>,
        get_hits: Arc<AtomicUsize>,
        explicit_key: String,
    }

    async fn handle_s3(method: Method, uri: Uri, State(state): State<MockS3State>) -> Response {
        let trimmed = uri.path().trim_start_matches('/');
        let key = trimmed
            .strip_prefix(&format!("{}/", state.bucket))
            .unwrap_or(trimmed);
        if let Some(bytes) = state.objects.get(key) {
            let mut response = if method == Method::HEAD {
                StatusCode::OK.into_response()
            } else {
                if key == state.explicit_key {
                    state.get_hits.fetch_add(1, Ordering::SeqCst);
                }
                (StatusCode::OK, bytes.clone()).into_response()
            };
            if let Ok(length) = HeaderValue::from_str(&bytes.len().to_string()) {
                response
                    .headers_mut()
                    .insert(header::CONTENT_LENGTH, length);
            }
            response
                .headers_mut()
                .insert(header::ETAG, HeaderValue::from_static("\"mock-etag\""));
            response
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    }

    let state = MockS3State {
        bucket: "test-prune-dry-run".to_string(),
        objects: Arc::new(remote_objects),
        get_hits: Arc::clone(&get_hits),
        explicit_key,
    };
    let app = Router::new().fallback(handle_s3).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock s3");
    let addr = listener.local_addr().expect("mock s3 addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let endpoint = format!("http://{addr}");
    let repo_path = p.to_path_buf();
    let output = tokio::task::spawn_blocking(move || {
        super::read_tree_test::rt_run_with_env(
            &["prune", "-n", "--expire=now", &head],
            &repo_path,
            &[
                ("LIBRA_STORAGE_BACKEND", "sqlite"),
                ("LIBRA_STORAGE_TYPE", "s3"),
                ("LIBRA_STORAGE_BUCKET", "test-prune-dry-run"),
                ("LIBRA_STORAGE_ENDPOINT", &endpoint),
                ("LIBRA_STORAGE_REGION", "us-east-1"),
                ("LIBRA_STORAGE_ACCESS_KEY", "test-key"),
                ("LIBRA_STORAGE_SECRET_KEY", "test-secret"),
                ("LIBRA_STORAGE_ALLOW_HTTP", "true"),
            ],
        )
    })
    .await
    .expect("join remote prune dry-run");
    server.abort();

    assert_cli_success(&output, "remote S3 prune dry-run");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{orphan} blob\n")
    );
    assert!(
        get_hits.load(Ordering::SeqCst) > 0,
        "explicit head closure must be read from remote storage"
    );
    assert!(orphan_path.is_file());
    assert_eq!(storage_snapshot(p), before);
}

#[test]
fn prune_does_not_follow_object_directory_links() {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    let orphan = write_unreachable_blob(repo.path(), "no-follow prune object\n");
    let loose = loose_object_path(repo.path(), &orphan);
    let fanout = loose.parent().unwrap();
    let outside = tempdir().expect("outside objects");
    let outside_object = outside.path().join(&orphan[2..]);
    let expected = fs::read(&loose).expect("read original object bytes");
    fs::copy(&loose, &outside_object).expect("copy object outside repository");
    fs::remove_file(&loose).expect("remove original loose object");
    fs::remove_dir(fanout).expect("remove empty fanout");

    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(fanout)
            .arg(outside.path())
            .status()
            .expect("create directory junction");
        assert!(status.success(), "mklink /J failed: {status}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), fanout).expect("symlink object fanout");

    let dry = run_libra_command(&["prune", "-n"], repo.path());
    assert_cli_success(&dry, "dry-run with linked fanout");
    assert!(dry.stdout.is_empty(), "linked outside object was listed");
    let real = run_libra_command(&["prune", "--expire=now"], repo.path());
    assert_cli_success(&real, "prune with linked fanout");
    assert_eq!(
        fs::read(&outside_object).expect("outside object survives"),
        expected
    );
}

async fn install_prune_journal(repo: &Path, pre: String, target: String) {
    use libra::storage::git_state_store::OperationJournalRecord;

    let store = libra::storage::runtime::open_git_state_store_read_write(&repo.join(".libra"))
        .await
        .unwrap();
    store
        .upsert_operation_journal(&OperationJournalRecord {
            journal_id: uuid::Uuid::new_v4().to_string(),
            op_id: uuid::Uuid::new_v4().to_string(),
            phase: "prepared".into(),
            pre_view_oid: Some(pre),
            target_view_oid: Some(target),
            owner: "prune-test".into(),
            updated_at: chrono::Utc::now().timestamp_millis(),
            recovery_payload: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn prune_journal_preserves_both_view_closures() {
    use libra::internal::operation::RepoViewV2;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let pre = write_unreachable_blob(p, "pre-view refs");
    let target = write_unreachable_blob(p, "target-view refs");
    let (commit, tree, blob) = create_orphan_commit_tree(p);
    let view = |facet: &str| {
        let manifest = RepoViewV2 {
            schema_version: 2,
            repo_id: "journal-test".into(),
            refs_facet_oid: libra::internal::object_format::parse_repo_oid(facet).unwrap(),
            workspaces: BTreeMap::new(),
            change_roots: vec![libra::internal::object_format::parse_repo_oid(&commit).unwrap()],
            extension_facets: BTreeMap::new(),
        };
        write_unreachable_blob(
            p,
            &String::from_utf8(manifest.to_canonical_bytes().unwrap()).unwrap(),
        )
    };
    install_prune_journal(p, view(&pre), view(&target)).await;
    let victim = write_unreachable_blob(p, "unrelated to either journal view");
    let dry = run_libra_command(&["prune", "-n", "--expire=now"], p);
    assert_cli_success(&dry, "plan with both journal views");
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        format!("{victim} blob\n")
    );
    assert_cli_success(
        &run_libra_command(&["prune", "--expire=now"], p),
        "prune with journal views",
    );
    for oid in [&pre, &target, &commit, &tree, &blob] {
        assert!(
            loose_object_path(p, oid).is_file(),
            "lost journal root {oid}"
        );
    }
    assert!(!loose_object_path(p, &victim).exists());
}

#[tokio::test]
async fn prune_invalid_journal_view_stops_deletion() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let bad = write_unreachable_blob(p, "invalid view manifest");
    install_prune_journal(p, bad.clone(), bad).await;
    let victim = write_unreachable_blob(p, "preserve if the view is invalid");
    for args in [
        &["prune", "-n", "--expire=now"][..],
        &["prune", "--expire=now"],
    ] {
        let out = run_libra_command(args, p);
        assert!(!out.status.success(), "accepted an invalid operation view");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("operation view manifest"),
            "{out:?}"
        );
        assert!(loose_object_path(p, &victim).is_file());
    }
}

#[test]
fn prune_shared_maintenance_lock_defers_deletion() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let victim = write_unreachable_blob(p, "concurrent publication");
    let guard =
        libra::internal::maintenance_lock::MaintenanceLock::shared(&p.join(".libra")).unwrap();
    let held = run_libra_command(&["prune", "--expire=now"], p);
    assert_cli_success(&held, "defer deletion while a publisher is active");
    assert!(
        String::from_utf8_lossy(&held.stderr).contains("deferred the deletion"),
        "{held:?}"
    );
    assert!(loose_object_path(p, &victim).is_file());
    drop(guard);
    assert_cli_success(
        &run_libra_command(&["prune", "--expire=now"], p),
        "prune after publication",
    );
    assert!(!loose_object_path(p, &victim).exists());
}

fn check_prune_head(repo: &Path, spec: &str) {
    let victim = write_unreachable_blob(repo, "unrelated prune candidate");
    let before = storage_snapshot(repo);
    let dry = run_libra_command(&["prune", "-n", "--expire=now", "--", spec], repo);
    assert_cli_success(&dry, spec);
    assert_eq!(storage_snapshot(repo), before);
    assert!(String::from_utf8_lossy(&dry.stdout).contains(&victim));
    let real = run_libra_command(&["prune", "-v", "--expire=now", "--", spec], repo);
    assert_cli_success(&real, spec);
    assert_eq!(real.stdout, dry.stdout);
    assert!(!loose_object_path(repo, &victim).exists());
}

#[test]
fn prune_tree_path_keeps_only_the_selected_blob() {
    let repo = create_committed_repo_via_cli();
    let (commit, tree, blob) = create_orphan_commit_tree(repo.path());
    check_prune_head(repo.path(), &format!("{commit}:orphan.txt"));
    assert!(loose_object_path(repo.path(), &blob).is_file());
    assert!(!loose_object_path(repo.path(), &tree).exists());
    assert!(!loose_object_path(repo.path(), &commit).exists());
}

#[test]
fn prune_index_stage_matches_real_prune() {
    let repo = create_committed_repo_via_cli();
    for spec in [":tracked.txt", ":0:tracked.txt"] {
        check_prune_head(repo.path(), spec);
    }
    for spec in [":2:tracked.txt", ":missing.txt"] {
        let out = run_libra_command(&["prune", "-n", "--", spec], repo.path());
        assert_eq!(out.status.code(), Some(129), "{out:?}");
    }
}

#[test]
fn prune_numeric_reflog_matches_real_prune() {
    let repo = create_committed_repo_via_cli();
    for spec in ["HEAD@{0}", "HEAD@{0}^{tree}:tracked.txt"] {
        check_prune_head(repo.path(), spec);
    }
    for spec in ["absent@{0}", "HEAD@{999999}", "HEAD@{+0}"] {
        let out = run_libra_command(&["prune", "-n", "--", spec], repo.path());
        assert_eq!(out.status.code(), Some(129), "{out:?}");
    }
}

#[cfg(all(feature = "storage-redb", not(feature = "storage-sqlite")))]
mod recovery {
    use libra::internal::{
        ai::{
            capture::pending::{PendingBinding, PendingHeader},
            capture_scope::CaptureScope,
        },
        config::ConfigKv,
    };

    use super::*;

    fn header(repo_id: &str, checkpoint: &str, parent: &str) -> String {
        let binding = PendingBinding {
            scope: CaptureScope {
                repo_id: repo_id.into(),
                worktree_id: String::new(),
                workspace_id: None,
                workspace_fence: None,
            },
            session_id: uuid::Uuid::new_v4().to_string(),
            checkpoint_id: checkpoint.into(),
            event_id: uuid::Uuid::new_v4().to_string(),
            action_key: "prune-action".into(),
            receipt_key: "prune-receipt".into(),
            marker_generation: "prune-marker".into(),
            source_commitment: format!("source/hmac-v2/{}", "a".repeat(64)),
            reserved_revision: 1,
            original_deadline_millis: None,
            deferrable: true,
            first_attempt_millis: 1,
            parent_commit: Some(parent.into()),
            parent_unborn: false,
        };
        let text = format!(
            "{{\"version\":1,\"binding\":{},\"mac\":\"pending-envelope/hmac-v1/{}\",\"envelope_bytes\":1,\"chunks\":1,\"manual_attempted\":false}}",
            serde_json::to_string(&binding).unwrap(),
            "b".repeat(64),
        );
        PendingHeader::decode(&text).unwrap();
        text
    }

    async fn insert_headers(repo: &Path, parent: &str, case: &str) {
        let root = repo.join(".libra");
        let config = libra::storage::runtime::open_repo_config_store_read_only(&root)
            .await
            .unwrap();
        let id = ConfigKv::get_with_store(config.as_ref(), "libra.repoid")
            .await
            .unwrap()
            .unwrap()
            .value;
        drop(config);
        let metadata = libra::storage::runtime::open_repo_metadata_store_read_write(&root)
            .await
            .unwrap();
        let n = if case == "excess" { 17 } else { 1 };
        for i in 0..n {
            let key = uuid::Uuid::new_v4().to_string();
            let target = if case == "foreign" {
                "foreign-repo"
            } else {
                &id
            };
            let mut value = header(target, &key, parent);
            match case {
                "oversized" => value = "x".repeat(8193),
                "corrupt" => value = "{".into(),
                "miskeyed" => value = header(target, &uuid::Uuid::new_v4().to_string(), parent),
                _ => {}
            }
            let scope = if case == "quarantine" || i % 2 != 0 {
                "agent_capture_quarantine"
            } else {
                "agent_capture_pending"
            };
            metadata
                .set_metadata(scope, target, &key, &value, "text")
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn prune_preserves_pending_and_quarantined_parents() {
        for case in ["pending", "quarantine"] {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            let (commit, tree, blob) = create_orphan_commit_tree(p);
            let victim = write_unreachable_blob(p, "unrelated to capture");
            insert_headers(p, &commit, case).await;
            let dry = run_libra_command(&["prune", "-n", "--expire=now"], p);
            assert_cli_success(&dry, case);
            assert_eq!(
                String::from_utf8(dry.stdout).unwrap(),
                format!("{victim} blob\n")
            );
            assert_cli_success(&run_libra_command(&["prune", "--expire=now"], p), case);
            for oid in [&commit, &tree, &blob] {
                assert!(loose_object_path(p, oid).is_file(), "{case} lost {oid}");
            }
            assert!(!loose_object_path(p, &victim).exists());
        }
    }

    async fn check_rejection(case: &str) {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let (commit, _, _) = create_orphan_commit_tree(p);
        let victim = write_unreachable_blob(p, "preserve on header errors");
        insert_headers(p, &commit, case).await;
        for args in [
            &["prune", "-n", "--expire=now"][..],
            &["prune", "--expire=now"],
        ] {
            let out = run_libra_command(args, p);
            assert!(!out.status.success(), "accepted {case} recovery metadata");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("capture recovery headers"),
                "{case}: {out:?}"
            );
            assert!(loose_object_path(p, &victim).is_file());
            assert!(loose_object_path(p, &commit).is_file());
        }
    }

    #[tokio::test]
    async fn prune_rejects_foreign_and_miskeyed_headers() {
        check_rejection("foreign").await;
        check_rejection("miskeyed").await;
    }

    #[tokio::test]
    async fn prune_rejects_corrupt_headers() {
        check_rejection("corrupt").await;
    }

    #[tokio::test]
    async fn prune_rejects_oversized_headers() {
        check_rejection("oversized").await;
    }

    #[tokio::test]
    async fn prune_rejects_excess_headers_across_scopes() {
        check_rejection("excess").await;
    }
}
