//! HTTP concurrency admission, overload (503 + Retry-After), rate-limit
//! execution-time token consumption (429), and in-process write serialization
//! gates (plan-20261019 MC-17, AC-1..8).
//!
//! Runs against the real `libra` binary in isolated temporary repositories on
//! ephemeral loopback ports so all tests execute safely in parallel without
//! `#[serial]`.

#![cfg(unix)]

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

fn isolated_command(args: &[&str], cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("LIBRA_HOME", home.join(".libra"))
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    command
}

fn run_libra(cwd: &Path, args: &[&str]) -> Output {
    let out = isolated_command(args, cwd).output().expect("run libra");
    assert!(
        out.status.success(),
        "libra {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn init_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_libra(repo.path(), &["init", "-b", "main"]);
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n").expect("write .libraignore");
    repo
}

fn init_committed_repo() -> tempfile::TempDir {
    let repo = init_repo();
    fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

struct HttpServer {
    child: Child,
    addr: SocketAddr,
    token_path: PathBuf,
    _stderr_drain: Option<std::thread::JoinHandle<()>>,
}

impl HttpServer {
    fn spawn(
        repo: &Path,
        extra_args: &[&str],
        extra_envs: &[(&str, &str)],
        token_path: &Path,
    ) -> Self {
        let token_str = token_path.to_str().expect("utf8 token path");
        let mut args: Vec<&str> = vec![
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            token_str,
        ];
        args.extend_from_slice(extra_args);
        let mut cmd = isolated_command(&args, repo);
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn http mcp server");

        let stderr = child.stderr.take().expect("stderr pipe");
        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        let handle = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            let mut seen = String::new();
            let mut announced = false;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        if !announced {
                            let _ = tx.send(Err(seen));
                        }
                        break;
                    }
                    Ok(_) => {
                        if !announced {
                            if line.contains("listening on http://") {
                                announced = true;
                                let _ = tx.send(Ok(line.trim().to_string()));
                            } else {
                                seen.push_str(&line);
                            }
                        }
                    }
                    Err(err) => {
                        if !announced {
                            let _ = tx.send(Err(format!("{seen}\nread error: {err}")));
                        }
                        break;
                    }
                }
            }
        });

        let ready_line = match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(line)) => line,
            Ok(Err(stderr_text)) => {
                let status = child.wait().ok();
                panic!(
                    "http mcp server exited before listening (status={status:?}): {stderr_text}"
                );
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for http mcp server listening line");
            }
        };

        let prefix = "listening on http://";
        let start = ready_line.find(prefix).expect("listening prefix") + prefix.len();
        let after = &ready_line[start..];
        let addr_str = after.strip_suffix("/mcp").unwrap_or(after);
        let addr: SocketAddr = addr_str.parse().expect("parse addr");

        Self {
            child,
            addr,
            token_path: token_path.to_path_buf(),
            _stderr_drain: Some(handle),
        }
    }

    fn token(&self) -> String {
        fs::read_to_string(&self.token_path)
            .expect("read token")
            .trim()
            .to_string()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self._stderr_drain.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug)]
struct AsyncHttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl AsyncHttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!(
                "body not json ({err}): status={} body={}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

async fn async_post_legacy_rpc(
    addr: SocketAddr,
    token: &str,
    payload: &Value,
) -> AsyncHttpResponse {
    let body = payload.to_string();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("async connect to mcp server");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("async write request");
    stream.flush().await.expect("async flush");

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("async read response");
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| {
            panic!(
                "malformed HTTP response: {:?}",
                String::from_utf8_lossy(&raw)
            )
        });
    let header_str = std::str::from_utf8(&raw[..header_end]).expect("utf8 headers");
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("u16 status");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    AsyncHttpResponse {
        status,
        headers,
        body: raw[header_end + 4..].to_vec(),
    }
}

async fn run_saturation_load(
    rate_cap_override: Option<&str>,
    sleep_ms: u64,
    send_81st: bool,
) -> (
    Vec<AsyncHttpResponse>,
    Vec<AsyncHttpResponse>,
    Option<AsyncHttpResponse>,
) {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let envs: Vec<(&str, &str)> = match rate_cap_override {
        Some(cap) => vec![("LIBRA_MCP_TEST_RATE_CAPACITY", cap)],
        None => vec![],
    };
    let srv = HttpServer::spawn(repo.path(), &[], &envs, &tok);
    let addr = srv.addr;
    let token = srv.token();

    // 1. Occupy all 16 active read slots.
    let mut active_tasks = Vec::with_capacity(16);
    for idx in 0..16 {
        let tok_clone = token.clone();
        active_tasks.push(tokio::spawn(async move {
            async_post_legacy_rpc(
                addr,
                &tok_clone,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 100 + idx,
                    "method": "tools/call",
                    "params": {"name": "libra_test_sleep", "arguments": {"ms": sleep_ms}}
                }),
            )
            .await
        }));
    }
    // Wait until all 16 requests have been parsed and admitted into active execution.
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 2. Fill all 64 wait-queue slots.
    let mut queued_tasks = Vec::with_capacity(64);
    for idx in 0..64 {
        let tok_clone = token.clone();
        queued_tasks.push(tokio::spawn(async move {
            async_post_legacy_rpc(
                addr,
                &tok_clone,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 200 + idx,
                    "method": "tools/call",
                    "params": {"name": "libra_test_echo", "arguments": {"text": "queued"}}
                }),
            )
            .await
        }));
    }

    // 3. Optionally send the 81st request while all 80 (16 active + 64 queued) slots are held.
    let excess_resp = if send_81st {
        tokio::time::sleep(Duration::from_millis(450)).await;
        Some(
            async_post_legacy_rpc(
                addr,
                &token,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 999,
                    "method": "tools/call",
                    "params": {"name": "libra_test_echo", "arguments": {"text": "excess"}}
                }),
            )
            .await,
        )
    } else {
        None
    };

    let mut active_results = Vec::with_capacity(16);
    for t in active_tasks {
        active_results.push(t.await.expect("active task join"));
    }
    let mut queued_results = Vec::with_capacity(64);
    for t in queued_tasks {
        queued_results.push(t.await.expect("queued task join"));
    }
    drop(srv);
    (active_results, queued_results, excess_resp)
}

// MC-17 AC-1
#[tokio::test]
async fn queued_reads_complete() {
    let (_active, queued, _excess) = run_saturation_load(Some("1000"), 1800, false).await;
    assert_eq!(queued.len(), 64);
    for (idx, resp) in queued.iter().enumerate() {
        assert_eq!(
            resp.status,
            200,
            "queued request {idx} failed: status={} body={}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        );
    }
}

// MC-17 AC-2
#[tokio::test]
async fn excess_read_is_503() {
    let (_active, _queued, excess) = run_saturation_load(Some("1000"), 1800, true).await;
    let resp = excess.expect("81st response");
    assert_eq!(resp.status, 503);
}

// MC-17 AC-3
#[tokio::test]
async fn excess_read_has_retry_after() {
    let (_active, _queued, excess) = run_saturation_load(Some("1000"), 1800, true).await;
    let resp = excess.expect("81st response");
    assert_eq!(resp.status, 503);
    assert_eq!(resp.header("retry-after"), Some("1"));
}

async fn run_concurrent_commits_pair(repo: &Path) -> (Value, Value) {
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(
        repo,
        &["--allow-write", "--actor", "http-committer"],
        &[],
        &tok,
    );
    let addr = srv.addr;
    let token = srv.token();

    // Fetch authoritative snapshot fields (`head`, `head_ref`, `index_tree`).
    let status_resp = async_post_legacy_rpc(
        addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "libra_status", "arguments": {}}
        }),
    )
    .await;
    assert_eq!(status_resp.status, 200);
    let sc = status_resp.json()["result"]["structuredContent"].clone();
    let expected_head = sc["head"].clone();
    let expected_head_ref = sc["head_ref"].clone();
    let expected_tree = sc["index_tree"].clone();

    let tok1 = token.clone();
    let tok2 = token.clone();
    let p1 = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "libra_commit",
            "arguments": {
                "message": "concurrent commit 1",
                "expected_head": expected_head,
                "expected_head_ref": expected_head_ref,
                "expected_tree": expected_tree,
                "allow_empty": true,
                "operation_id": "http-commit-race-1"
            }
        }
    });
    let p2 = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "libra_commit",
            "arguments": {
                "message": "concurrent commit 2",
                "expected_head": sc["head"],
                "expected_head_ref": sc["head_ref"],
                "expected_tree": sc["index_tree"],
                "allow_empty": true,
                "operation_id": "http-commit-race-2"
            }
        }
    });

    let t1 = tokio::spawn(async move { async_post_legacy_rpc(addr, &tok1, &p1).await });
    let t2 = tokio::spawn(async move { async_post_legacy_rpc(addr, &tok2, &p2).await });

    let r1 = t1.await.expect("commit 1 join");
    let r2 = t2.await.expect("commit 2 join");
    assert_eq!(r1.status, 200);
    assert_eq!(r2.status, 200);
    drop(srv);
    (r1.json(), r2.json())
}

// MC-17 AC-4
#[tokio::test]
async fn concurrent_commits_one_succeeds() {
    let repo = init_committed_repo();
    let (r1, r2) = run_concurrent_commits_pair(repo.path()).await;
    let successes = [&r1, &r2]
        .iter()
        .filter(|r| r["result"]["isError"] == false)
        .count();
    assert_eq!(successes, 1, "r1={r1}\nr2={r2}");
}

// MC-17 AC-5
#[tokio::test]
async fn concurrent_commits_other_is_stale() {
    let repo = init_committed_repo();
    let (r1, r2) = run_concurrent_commits_pair(repo.path()).await;
    let stale_errors = [&r1, &r2]
        .iter()
        .filter(|r| {
            r["result"]["isError"] == true
                && r["result"]["structuredContent"]["stable_code"] == "LBR-AGENT-038"
        })
        .count();
    assert_eq!(stale_errors, 1, "r1={r1}\nr2={r2}");
}

// MC-17 AC-6
#[tokio::test]
async fn queued_rejections_are_429_or_503() {
    let (_active, queued, _excess) = run_saturation_load(None, 1200, false).await;
    let non_200: HashSet<u16> = queued
        .iter()
        .map(|r| r.status)
        .filter(|status| *status != 200)
        .collect();
    let allowed: HashSet<u16> = [429, 503].into_iter().collect();
    assert!(
        non_200.is_subset(&allowed),
        "unexpected non-200 statuses: {non_200:?}"
    );
}

// MC-17 AC-7
#[tokio::test]
async fn queued_requests_take_tokens_on_execution() {
    let (_active, queued, _excess) = run_saturation_load(None, 1200, false).await;
    let count_429 = queued.iter().filter(|r| r.status == 429).count();
    assert!(
        count_429 >= 1,
        "expected at least one 429 when queued requests consume rate tokens upon execution; statuses={:?}",
        queued.iter().map(|r| r.status).collect::<Vec<_>>()
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_concurrent_commits_serialize_and_fence() {
    let repo = tempfile::tempdir().expect("tempdir");
    let out = isolated_command(&["init", "-b", "main"], repo.path())
        .env("LIBRA_STORAGE_BACKEND", "redb")
        .output()
        .expect("init redb");
    assert!(
        out.status.success(),
        "redb init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    run_libra(repo.path(), &["config", "user.name", "Redb User"]);
    run_libra(repo.path(), &["config", "user.email", "redb@example.com"]);
    fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n").expect("write ignore");
    fs::write(repo.path().join("tracked.txt"), "redb-v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "redb initial"]);

    let (r1, r2) = run_concurrent_commits_pair(repo.path()).await;
    let successes = [&r1, &r2]
        .iter()
        .filter(|r| r["result"]["isError"] == false)
        .count();
    let stales = [&r1, &r2]
        .iter()
        .filter(|r| {
            r["result"]["isError"] == true
                && r["result"]["structuredContent"]["stable_code"] == "LBR-AGENT-038"
        })
        .count();
    assert_eq!(successes, 1, "r1={r1}\nr2={r2}");
    assert_eq!(stales, 1, "r1={r1}\nr2={r2}");
}
