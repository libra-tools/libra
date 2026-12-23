//! Cross-platform LFS materialization, path normalization, and client-reliability tests.
//!
//! These tests run against local loopback LFS servers and isolate HOME/XDG config
//! under the temporary workspace so they never touch the user's profile or vault.

#![recursion_limit = "256"]

use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use libra::{
    internal::protocol::lfs_client::LFSClient,
    lfs_structs::{Action, BatchRequest, Link, LockRequest, Operation, ResponseObject},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{process::Command, task::JoinHandle};

struct TestWorkspace {
    _root: TempDir,
    repo: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    temp: PathBuf,
}

impl TestWorkspace {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create test workspace");
        let repo = root.path().join("repo");
        let home = root.path().join("home");
        let config_home = home.join(".config");
        let temp = home.join("tmp");
        fs::create_dir_all(&repo).expect("create repo directory");
        fs::create_dir_all(&config_home).expect("create isolated config home");
        fs::create_dir_all(&temp).expect("create isolated temp directory");
        Self {
            _root: root,
            repo,
            home,
            config_home,
            temp,
        }
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("TEMP", &self.temp)
            .env("TMP", &self.temp)
            .env("TMPDIR", &self.temp)
            .env("NO_COLOR", "1")
            .env(libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV, "1")
            .env_remove("LIBRA_READ_POLICY")
            .stdin(Stdio::null());
        for key in [
            "LIBRA_D1_ACCOUNT_ID",
            "LIBRA_D1_API_TOKEN",
            "LIBRA_D1_DATABASE_ID",
            "LIBRA_STORAGE_ENDPOINT",
            "LIBRA_STORAGE_BUCKET",
            "LIBRA_STORAGE_ACCESS_KEY",
            "LIBRA_STORAGE_SECRET_KEY",
            "LIBRA_STORAGE_TYPE",
            "LIBRA_STORAGE_BACKEND",
        ] {
            command.env_remove(key);
        }
        command
    }
}

async fn run_libra(workspace: &TestWorkspace, cwd: &Path, args: &[&str]) -> Output {
    workspace
        .command(cwd)
        .args(args)
        .output()
        .await
        .expect("execute libra")
}

fn output_text(output: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

async fn run_ok(workspace: &TestWorkspace, cwd: &Path, args: &[&str]) -> Output {
    let output = run_libra(workspace, cwd, args).await;
    assert!(
        output.status.success(),
        "libra {} failed\n{}",
        args.join(" "),
        output_text(&output)
    );
    output
}

fn parse_json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout was not valid JSON: {error}\n{}",
            output_text(output)
        )
    })
}

async fn init_repo(workspace: &TestWorkspace, remote_url: Option<&str>) {
    run_ok(
        workspace,
        &workspace.repo,
        &["init", "--vault", "false", "--initial-branch", "main"],
    )
    .await;
    run_ok(
        workspace,
        &workspace.repo,
        &["config", "user.name", "LFS Tester"],
    )
    .await;
    run_ok(
        workspace,
        &workspace.repo,
        &["config", "user.email", "lfs@example.invalid"],
    )
    .await;
    if let Some(url) = remote_url {
        run_ok(
            workspace,
            &workspace.repo,
            &["remote", "add", "origin", url],
        )
        .await;
        run_ok(
            workspace,
            &workspace.repo,
            &["config", "branch.main.remote", "origin"],
        )
        .await;
    }
}

async fn add_and_commit(workspace: &TestWorkspace, paths: &[&str], message: &str) {
    let mut add_args = vec!["add"];
    add_args.extend_from_slice(paths);
    run_ok(workspace, &workspace.repo, &add_args).await;
    run_ok(
        workspace,
        &workspace.repo,
        &["commit", "--no-gpg-sign", "-m", message],
    )
    .await;
}

fn test_payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| ((index as u8).wrapping_mul(37)).wrapping_add(seed) ^ 0xA5)
        .collect()
}

fn lfs_oid(payload: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, payload).as_ref())
}

fn lfs_cache_path(repo: &Path, oid: &str) -> PathBuf {
    repo.join(".libra")
        .join("lfs")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid)
}

fn write_repo_file(repo: &Path, relative: &str, bytes: &[u8]) {
    let path = repo.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, bytes).expect("write repository file");
}

fn native_relative_path(parts: &[&str]) -> String {
    parts.join(std::path::MAIN_SEPARATOR_STR)
}

async fn assert_clean_status(workspace: &TestWorkspace) {
    let output = run_libra(workspace, &workspace.repo, &["status", "--short"]).await;
    assert!(
        output.status.success(),
        "status --short failed\n{}",
        output_text(&output)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "expected clean status after LFS materialization, got stdout={stdout:?}\n{}",
        output_text(&output)
    );
}

fn assert_materialized(repo: &Path, relative: &str, payload: &[u8], expected_oid: &str) {
    let materialized = fs::read(repo.join(relative))
        .unwrap_or_else(|error| panic!("read materialized LFS file {relative}: {error}"));
    assert_eq!(materialized.len(), payload.len());
    assert_ne!(
        materialized.len(),
        129,
        "worktree must not hold a raw pointer"
    );
    assert_eq!(materialized, payload);
    assert_eq!(lfs_oid(&materialized), expected_oid);
    assert!(libra::utils::lfs::parse_pointer_data(&materialized).is_none());
}

#[derive(Default)]
struct MockLfsState {
    base_url: String,
    objects: HashMap<String, Vec<u8>>,
    batch_status_override: Option<StatusCode>,
    lock_requests: Vec<String>,
    lock_queries: Vec<String>,
    unlock_ids: Vec<String>,
    uploaded_content_lengths: Vec<Option<u64>>,
}

type SharedLfsState = Arc<Mutex<MockLfsState>>;

struct MockLfsServer {
    addr: SocketAddr,
    state: SharedLfsState,
    task: JoinHandle<()>,
}

impl Drop for MockLfsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockLfsServer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock LFS listener");
        let addr = listener.local_addr().expect("mock LFS listener address");
        let state = Arc::new(Mutex::new(MockLfsState {
            base_url: format!("http://{addr}"),
            ..MockLfsState::default()
        }));
        let app = lfs_mock_router(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { addr, state, task }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn insert_object(&self, oid: &str, bytes: &[u8]) {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .objects
            .insert(oid.to_string(), bytes.to_vec());
    }

    fn remove_object(&self, oid: &str) {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .objects
            .remove(oid);
    }

    fn set_batch_status(&self, status: Option<StatusCode>) {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .batch_status_override = status;
    }

    fn lock_requests(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .lock_requests
            .clone()
    }

    fn lock_queries(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .lock_queries
            .clone()
    }

    fn unlock_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .unlock_ids
            .clone()
    }

    fn uploaded_content_lengths(&self) -> Vec<Option<u64>> {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .uploaded_content_lengths
            .clone()
    }

    fn stored_object(&self, oid: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .expect("mock LFS state lock")
            .objects
            .get(oid)
            .cloned()
    }
}

fn lfs_mock_router(state: SharedLfsState) -> Router {
    Router::new()
        .route("/objects/batch", post(mock_batch))
        .route("/blobs/{oid}", get(mock_download).put(mock_upload))
        .route("/locks", get(mock_locks).post(mock_lock))
        .route("/locks/{id}/unlock", post(mock_unlock))
        .with_state(state)
}

async fn mock_batch(
    State(state): State<SharedLfsState>,
    Json(request): Json<BatchRequest>,
) -> Response {
    let state = state.lock().expect("mock LFS state lock");
    if let Some(status) = state.batch_status_override {
        return (status, "mock batch status failure").into_response();
    }
    let mut objects = Vec::new();
    for requested in &request.objects {
        let existing_size = state.objects.get(&requested.oid).map(Vec::len);
        match &request.operation {
            Operation::Download => {
                if let Some(existing_size) = existing_size {
                    objects.push(json!({
                        "oid": requested.oid,
                        "size": existing_size as i64,
                        "actions": {
                            "download": {
                                "href": format!("{}/blobs/{}", state.base_url, requested.oid),
                                "header": {},
                                "expires_at": "2099-01-01T00:00:00Z"
                            }
                        }
                    }));
                } else {
                    objects.push(json!({
                        "oid": requested.oid,
                        "size": requested.size,
                        "error": {
                            "code": 404,
                            "message": "Object does not exist on the server"
                        }
                    }));
                }
            }
            Operation::Upload => {
                if let Some(existing_size) = existing_size {
                    objects.push(json!({
                        "oid": requested.oid,
                        "size": existing_size as i64
                    }));
                } else {
                    objects.push(json!({
                        "oid": requested.oid,
                        "size": requested.size,
                        "actions": {
                            "upload": {
                                "href": format!("{}/blobs/{}", state.base_url, requested.oid),
                                "header": {},
                                "expires_at": "2099-01-01T00:00:00Z"
                            }
                        }
                    }));
                }
            }
        }
    }
    Json(json!({
        "transfer": "basic",
        "hash_algo": "sha256",
        "objects": objects
    }))
    .into_response()
}

async fn mock_download(
    State(state): State<SharedLfsState>,
    AxumPath(oid): AxumPath<String>,
) -> Response {
    let bytes = state
        .lock()
        .expect("mock LFS state lock")
        .objects
        .get(&oid)
        .cloned();
    match bytes {
        Some(bytes) => (StatusCode::OK, Bytes::from(bytes)).into_response(),
        None => (StatusCode::NOT_FOUND, "object not found").into_response(),
    }
}

async fn mock_upload(
    State(state): State<SharedLfsState>,
    AxumPath(oid): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let mut state = state.lock().expect("mock LFS state lock");
    state.uploaded_content_lengths.push(content_length);
    state.objects.insert(oid, body.to_vec());
    StatusCode::OK
}

async fn mock_locks(
    State(state): State<SharedLfsState>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let path = query
        .get("path")
        .cloned()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "assets/big.bin".to_string());
    state
        .lock()
        .expect("mock LFS state lock")
        .lock_queries
        .push(path.clone());
    Json(json!({
        "locks": [{
            "id": "lock-by-path",
            "path": path,
            "locked_at": "2026-01-01T00:00:00Z",
            "owner": { "name": "tester" }
        }],
        "next_cursor": ""
    }))
}

async fn mock_lock(
    State(state): State<SharedLfsState>,
    Json(request): Json<LockRequest>,
) -> Json<Value> {
    state
        .lock()
        .expect("mock LFS state lock")
        .lock_requests
        .push(request.path.clone());
    Json(json!({
        "lock": {
            "id": "lock-created",
            "path": request.path,
            "locked_at": "2026-01-01T00:00:00Z",
            "owner": { "name": "tester" }
        }
    }))
}

async fn mock_unlock(
    State(state): State<SharedLfsState>,
    AxumPath(id): AxumPath<String>,
) -> Json<Value> {
    state
        .lock()
        .expect("mock LFS state lock")
        .unlock_ids
        .push(id.clone());
    Json(json!({
        "lock": {
            "id": id,
            "path": "assets/big.bin",
            "locked_at": "2026-01-01T00:00:00Z",
            "owner": { "name": "tester" }
        },
        "message": "unlocked"
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lfs_track_untrack_subdirectory_and_backslash_paths() {
    let workspace = TestWorkspace::new();
    init_repo(&workspace, None).await;
    let repo = &workspace.repo;
    let assets = repo.join("assets");
    fs::create_dir_all(&assets).expect("create assets directory");
    let payload = test_payload(1, 2048);
    let big_bin = assets.join("big.bin");
    fs::write(&big_bin, &payload).expect("write big.bin");
    let oid = lfs_oid(&payload);

    run_ok(&workspace, repo, &["lfs", "track", "*.bin"]).await;
    run_ok(&workspace, repo, &["lfs", "track", "*.binary"]).await;
    run_ok(&workspace, &assets, &["lfs", "track", "*.bin"]).await;
    run_ok(&workspace, repo, &["lfs", "track", r"nested\*.dat"]).await;

    let attributes = fs::read_to_string(repo.join(".libra_attributes")).expect("read attributes");
    assert!(attributes.contains("*.bin filter=lfs diff=lfs merge=lfs -text"));
    assert!(attributes.contains("*.binary filter=lfs diff=lfs merge=lfs -text"));
    assert!(attributes.contains("assets/*.bin filter=lfs diff=lfs merge=lfs -text"));
    assert!(attributes.contains("nested/*.dat filter=lfs diff=lfs merge=lfs -text"));
    assert!(
        !attributes.contains("assets\\*.bin"),
        "track must record forward-slash repo-relative patterns, got:\n{attributes}"
    );

    let add_path = native_relative_path(&["assets", "big.bin"]);
    run_ok(&workspace, repo, &["add", ".libra_attributes", &add_path]).await;
    let listed = run_ok(&workspace, repo, &["--json", "lfs", "ls-files", "--long"]).await;
    let json = parse_json_stdout(&listed);
    let files = json["data"]["files"]
        .as_array()
        .expect("ls-files files array");
    assert!(
        files.iter().any(|file| {
            file["path"] == "assets/big.bin" && file["full_oid"].as_str() == Some(oid.as_str())
        }),
        "assets/big.bin should be listed as an LFS file, got: {json}"
    );

    run_ok(&workspace, repo, &["lfs", "untrack", "*.bin"]).await;
    let attributes = fs::read_to_string(repo.join(".libra_attributes")).expect("read attributes");
    assert!(
        !attributes.contains("\n*.bin filter=lfs") && !attributes.starts_with("*.bin filter=lfs")
    );
    assert!(attributes.contains("*.binary filter=lfs"));
    assert!(attributes.contains("assets/*.bin filter=lfs"));

    run_ok(&workspace, &assets, &["lfs", "untrack", "*.bin"]).await;
    let attributes = fs::read_to_string(repo.join(".libra_attributes")).expect("read attributes");
    assert!(attributes.contains("*.binary filter=lfs"));
    assert!(attributes.contains("nested/*.dat filter=lfs"));
    assert!(!attributes.contains("assets/*.bin"));
    assert!(!attributes.contains("assets/*.binary"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lfs_lock_unlock_normalizes_paths_and_accepts_id_without_path() {
    let server = MockLfsServer::start().await;
    let workspace = TestWorkspace::new();
    init_repo(&workspace, Some(&server.url())).await;
    let repo = &workspace.repo;
    let assets = repo.join("assets");
    fs::create_dir_all(&assets).expect("create assets directory");
    fs::write(assets.join("big.bin"), b"lock payload").expect("write lock target");

    let locked = run_ok(
        &workspace,
        repo,
        &["--json", "lfs", "lock", r"assets\big.bin"],
    )
    .await;
    let locked_json = parse_json_stdout(&locked);
    assert_eq!(locked_json["data"]["action"], "lock");
    assert_eq!(locked_json["data"]["path"], "assets/big.bin");
    assert_eq!(server.lock_requests(), vec!["assets/big.bin".to_string()]);

    let locked_from_subdir =
        run_ok(&workspace, &assets, &["--json", "lfs", "lock", "big.bin"]).await;
    let subdir_json = parse_json_stdout(&locked_from_subdir);
    assert_eq!(subdir_json["data"]["path"], "assets/big.bin");
    assert_eq!(
        server.lock_requests(),
        vec!["assets/big.bin".to_string(), "assets/big.bin".to_string()]
    );

    let locks = run_ok(
        &workspace,
        repo,
        &["--json", "lfs", "locks", "--path", r"assets\big.bin"],
    )
    .await;
    let locks_json = parse_json_stdout(&locks);
    assert_eq!(locks_json["data"]["locks"][0]["path"], "assets/big.bin");
    assert_eq!(server.lock_queries(), vec!["assets/big.bin".to_string()]);

    let unlocked_by_id = run_ok(
        &workspace,
        repo,
        &["--json", "lfs", "unlock", "--id", "lock-123"],
    )
    .await;
    let unlocked_json = parse_json_stdout(&unlocked_by_id);
    assert_eq!(unlocked_json["data"]["action"], "unlock");
    assert_eq!(unlocked_json["data"]["id"], "lock-123");
    assert!(unlocked_json["data"].get("path").is_none());

    let unlocked_by_force_id = run_ok(
        &workspace,
        repo,
        &["--json", "lfs", "unlock", "--force", "--id", "lock-456"],
    )
    .await;
    let force_json = parse_json_stdout(&unlocked_by_force_id);
    assert_eq!(force_json["data"]["id"], "lock-456");

    let unlocked_by_path = run_ok(
        &workspace,
        repo,
        &["--json", "lfs", "unlock", r"assets\big.bin", "--force"],
    )
    .await;
    let path_json = parse_json_stdout(&unlocked_by_path);
    assert_eq!(path_json["data"]["path"], "assets/big.bin");
    assert_eq!(path_json["data"]["id"], "lock-by-path");
    assert_eq!(
        server.unlock_ids(),
        vec![
            "lock-123".to_string(),
            "lock-456".to_string(),
            "lock-by-path".to_string()
        ]
    );
    assert_eq!(
        server.lock_queries().last().map(String::as_str),
        Some("assets/big.bin")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_and_rebase_materialize_lfs_payloads_and_leave_worktree_clean() {
    let server = MockLfsServer::start().await;
    let workspace = TestWorkspace::new();
    init_repo(&workspace, Some(&server.url())).await;
    let repo = &workspace.repo;

    run_ok(&workspace, repo, &["lfs", "track", "*.bin"]).await;
    add_and_commit(
        &workspace,
        &[".libra_attributes"],
        "track binary assets with LFS",
    )
    .await;

    // Fast-forward merge: target commit introduces an LFS object that is absent locally.
    run_ok(&workspace, repo, &["switch", "-c", "feature-ff"]).await;
    let ff_payload = test_payload(11, 64 * 1024);
    let ff_oid = lfs_oid(&ff_payload);
    write_repo_file(repo, "ff.bin", &ff_payload);
    add_and_commit(&workspace, &["ff.bin"], "add ff LFS payload").await;
    assert!(lfs_cache_path(repo, &ff_oid).is_file());
    run_ok(&workspace, repo, &["switch", "main"]).await;
    fs::remove_file(lfs_cache_path(repo, &ff_oid)).expect("remove ff cache object");
    server.insert_object(&ff_oid, &ff_payload);
    run_ok(&workspace, repo, &["merge", "--ff-only", "feature-ff"]).await;
    assert_materialized(repo, "ff.bin", &ff_payload, &ff_oid);
    assert!(lfs_cache_path(repo, &ff_oid).is_file());
    assert_clean_status(&workspace).await;

    // Three-way merge: only the merged-in side contains the LFS path.
    run_ok(&workspace, repo, &["switch", "-c", "feature-three"]).await;
    let three_payload = test_payload(23, 48 * 1024);
    let three_oid = lfs_oid(&three_payload);
    write_repo_file(repo, "three.bin", &three_payload);
    add_and_commit(&workspace, &["three.bin"], "add three-way LFS payload").await;
    assert!(lfs_cache_path(repo, &three_oid).is_file());
    run_ok(&workspace, repo, &["switch", "main"]).await;
    write_repo_file(repo, "main-three.txt", b"main side change\n");
    add_and_commit(&workspace, &["main-three.txt"], "main side change").await;
    fs::remove_file(lfs_cache_path(repo, &three_oid)).expect("remove three-way cache object");
    server.insert_object(&three_oid, &three_payload);
    run_ok(
        &workspace,
        repo,
        &["merge", "-m", "three-way LFS merge", "feature-three"],
    )
    .await;
    assert_materialized(repo, "three.bin", &three_payload, &three_oid);
    assert!(lfs_cache_path(repo, &three_oid).is_file());
    assert_clean_status(&workspace).await;

    // Rebase replays a commit while HEAD is detached; LFS must fall back to remote.origin.url.
    run_ok(&workspace, repo, &["switch", "-c", "topic-rebase"]).await;
    let rebase_payload = test_payload(37, 72 * 1024);
    let rebase_oid = lfs_oid(&rebase_payload);
    write_repo_file(repo, "rebase.bin", &rebase_payload);
    add_and_commit(&workspace, &["rebase.bin"], "add rebase LFS payload").await;
    assert!(lfs_cache_path(repo, &rebase_oid).is_file());
    run_ok(&workspace, repo, &["switch", "main"]).await;
    write_repo_file(repo, "main-rebase.txt", b"main advanced before rebase\n");
    add_and_commit(
        &workspace,
        &["main-rebase.txt"],
        "advance main before rebase",
    )
    .await;
    run_ok(&workspace, repo, &["switch", "topic-rebase"]).await;
    fs::remove_file(lfs_cache_path(repo, &rebase_oid)).expect("remove rebase cache object");
    server.insert_object(&rebase_oid, &rebase_payload);
    run_ok(&workspace, repo, &["rebase", "main"]).await;
    assert_materialized(repo, "rebase.bin", &rebase_payload, &rebase_oid);
    assert!(lfs_cache_path(repo, &rebase_oid).is_file());
    assert_clean_status(&workspace).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_hard_materializes_lfs_payload_and_resmudges_raw_pointer() {
    let server = MockLfsServer::start().await;
    let workspace = TestWorkspace::new();
    init_repo(&workspace, Some(&server.url())).await;
    let repo = &workspace.repo;

    run_ok(&workspace, repo, &["lfs", "track", "*.bin"]).await;
    add_and_commit(
        &workspace,
        &[".libra_attributes"],
        "track binary assets with LFS",
    )
    .await;
    run_ok(&workspace, repo, &["switch", "-c", "reset-source"]).await;
    let payload = test_payload(43, 56 * 1024);
    let oid = lfs_oid(&payload);
    write_repo_file(repo, "reset.bin", &payload);
    add_and_commit(&workspace, &["reset.bin"], "add reset LFS payload").await;
    assert!(lfs_cache_path(repo, &oid).is_file());
    run_ok(&workspace, repo, &["switch", "main"]).await;
    fs::remove_file(lfs_cache_path(repo, &oid)).expect("remove reset cache object");
    server.insert_object(&oid, &payload);

    run_ok(&workspace, repo, &["reset", "--hard", "reset-source"]).await;
    assert_materialized(repo, "reset.bin", &payload, &oid);
    assert!(lfs_cache_path(repo, &oid).is_file());
    assert_clean_status(&workspace).await;

    fs::remove_file(lfs_cache_path(repo, &oid)).expect("remove cache before raw pointer reset");
    fs::write(
        repo.join("reset.bin"),
        libra::utils::lfs::format_pointer_string(&oid, payload.len() as u64),
    )
    .expect("write raw LFS pointer into worktree");
    run_ok(&workspace, repo, &["reset", "--hard", "HEAD"]).await;
    assert_materialized(repo, "reset.bin", &payload, &oid);
    assert!(lfs_cache_path(repo, &oid).is_file());
    assert_clean_status(&workspace).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_detached_head_persists_cache_and_404_warning_sets_exit_code() {
    let server = MockLfsServer::start().await;
    let workspace = TestWorkspace::new();
    init_repo(&workspace, Some(&server.url())).await;
    let repo = &workspace.repo;

    run_ok(&workspace, repo, &["lfs", "track", "*.bin"]).await;
    let payload = test_payload(53, 40 * 1024);
    let oid = lfs_oid(&payload);
    write_repo_file(repo, "detached.bin", &payload);
    add_and_commit(
        &workspace,
        &[".libra_attributes", "detached.bin"],
        "add detached LFS payload",
    )
    .await;
    assert!(lfs_cache_path(repo, &oid).is_file());

    run_ok(&workspace, repo, &["switch", "--detach", "HEAD"]).await;
    fs::remove_file(lfs_cache_path(repo, &oid)).expect("remove detached cache object");
    fs::remove_file(repo.join("detached.bin")).expect("remove detached worktree file");
    server.insert_object(&oid, &payload);
    run_ok(&workspace, repo, &["restore", "detached.bin"]).await;
    assert_materialized(repo, "detached.bin", &payload, &oid);
    let cached = fs::read(lfs_cache_path(repo, &oid)).expect("read persisted cache object");
    assert_eq!(cached, payload);
    assert_clean_status(&workspace).await;

    server.remove_object(&oid);
    fs::remove_file(lfs_cache_path(repo, &oid)).expect("remove cache before 404 restore");
    fs::remove_file(repo.join("detached.bin")).expect("remove worktree file before 404 restore");
    let output = run_libra(
        &workspace,
        repo,
        &["--exit-code-on-warning", "restore", "detached.bin"],
    )
    .await;
    assert_eq!(
        output.status.code(),
        Some(9),
        "404 LFS fallback must trip --exit-code-on-warning\n{}",
        output_text(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found on server") && stderr.contains("libra restore"),
        "warning must explain the fallback and accurate retry command, stderr={stderr}"
    );
    assert!(
        !stderr.contains("libra lfs pull"),
        "warning must not point at nonexistent `libra lfs pull`, stderr={stderr}"
    );
    let fallback = fs::read(repo.join("detached.bin")).expect("read pointer fallback");
    assert_eq!(
        fallback,
        libra::utils::lfs::format_pointer_string(&oid, payload.len() as u64).into_bytes()
    );
    assert!(
        !lfs_cache_path(repo, &oid).exists(),
        "404 pointer fallback must never enter .libra/lfs/objects"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lfs_client_upload_sets_content_length_and_classifies_batch_http_status() {
    let server = MockLfsServer::start().await;
    let client = LFSClient::from_remote_url(&server.url()).expect("construct LFS client");
    let tmp = tempfile::tempdir().expect("create client test tempdir");
    let file = tmp.path().join("payload.bin");
    let payload = test_payload(71, 50 * 1024);
    fs::write(&file, &payload).expect("write upload payload");
    let oid = lfs_oid(&payload);

    let upload = ResponseObject {
        oid: oid.clone(),
        size: payload.len() as i64,
        authenticated: None,
        actions: Some(HashMap::from([(
            Action::Upload,
            Link {
                href: format!("{}/blobs/{oid}", server.url()),
                header: HashMap::new(),
                expires_at: "2099-01-01T00:00:00Z".to_string(),
            },
        )])),
        error: None,
    };
    assert!(
        client
            .upload_object(upload, &file)
            .await
            .expect("streaming PUT should succeed")
    );
    assert_eq!(
        server.uploaded_content_lengths(),
        vec![Some(payload.len() as u64)]
    );
    assert_eq!(
        server.stored_object(&oid).as_deref(),
        Some(payload.as_slice())
    );

    server.set_batch_status(Some(StatusCode::UNAUTHORIZED));
    let destination = tmp.path().join("download.bin");
    let download_error = client
        .download_object(&oid, payload.len() as u64, &destination, None)
        .await
        .expect_err("401 batch response must fail");
    let message = download_error.to_string();
    assert!(
        message.contains("401") && message.contains("authentication required"),
        "401 must be classified before JSON decoding: {message}"
    );
    let push_error = client
        .push_object(&oid, &file)
        .await
        .expect_err("401 batch response must fail push");
    assert!(
        push_error.detail.contains("401")
            && push_error.detail.contains("authentication required")
            && !push_error.detail.contains("decode"),
        "unexpected push classification: {}",
        push_error.detail
    );

    server.set_batch_status(Some(StatusCode::FORBIDDEN));
    let forbidden_error = client
        .download_object(&oid, payload.len() as u64, &destination, None)
        .await
        .expect_err("403 batch response must fail");
    let message = forbidden_error.to_string();
    assert!(
        message.contains("403")
            && message.contains("permission denied")
            && message.contains("insufficient access"),
        "403 must be classified before JSON decoding: {message}"
    );
    let push_error = client
        .push_object(&oid, &file)
        .await
        .expect_err("403 batch response must fail push");
    assert!(
        push_error.detail.contains("403")
            && push_error.detail.contains("permission denied")
            && !push_error.detail.contains("decode"),
        "unexpected push classification: {}",
        push_error.detail
    );
}
