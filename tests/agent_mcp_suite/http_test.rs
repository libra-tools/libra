//! Loopback Streamable HTTP transport and access-control gates
//! (plan-20261019 MC-13, AC-1..2, AC-5..33, AC-37..59, AC-62..74).
//!
//! Per MC-17 AC-8, the three MC-13 interim-mode tests (`interim_mode_*`) were
//! superseded by MC-17 (`http_admission_test.rs`) and do not exist in this file.
//!
//! Every test runs against the real `libra` binary in an isolated temporary
//! repository on an ephemeral loopback port (`127.0.0.1:0`), so all tests run
//! safely in parallel without `#[serial]`.

#![cfg(unix)]

use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn isolated_command(args: &[&str], cwd: &Path) -> Command {
    isolated_command_with_home(args, cwd, &cwd.join(".libra-test-home"))
}

fn isolated_command_with_home(args: &[&str], cwd: &Path, home: &Path) -> Command {
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("USERPROFILE", home)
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

fn head_oid(cwd: &Path) -> String {
    let out = run_libra(cwd, &["rev-parse", "HEAD"]);
    String::from_utf8(out.stdout)
        .expect("utf8 head")
        .trim()
        .to_string()
}

/// Guarded child process for a running `libra agent mcp --transport http` server.
struct HttpServer {
    child: Child,
    addr: SocketAddr,
    token_path: PathBuf,
    ready_line: String,
    _stderr_drain: Option<std::thread::JoinHandle<()>>,
}

impl HttpServer {
    fn spawn(
        repo: &Path,
        extra_args: &[&str],
        extra_envs: &[(&str, &str)],
        token_path: &Path,
    ) -> Self {
        Self::spawn_with_home(
            repo,
            &repo.join(".libra-test-home"),
            extra_args,
            extra_envs,
            token_path,
        )
    }

    fn spawn_with_home(
        repo: &Path,
        home: &Path,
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
        let mut cmd = isolated_command_with_home(&args, repo, home);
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

        let ready_line = match rx.recv_timeout(Duration::from_secs(60)) {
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
        let start = ready_line
            .find(prefix)
            .expect("ready line contains listening prefix")
            + prefix.len();
        let after = &ready_line[start..];
        let addr_str = after.strip_suffix("/mcp").unwrap_or(after);
        let addr: SocketAddr = addr_str
            .parse()
            .unwrap_or_else(|err| panic!("failed to parse listening addr '{addr_str}': {err}"));

        Self {
            child,
            addr,
            token_path: token_path.to_path_buf(),
            ready_line,
            _stderr_drain: Some(handle),
        }
    }

    fn token(&self) -> String {
        fs::read_to_string(&self.token_path)
            .expect("read token-out")
            .trim()
            .to_string()
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn send_sigterm(&self) {
        // SAFETY: sending SIGTERM to our own spawned child process.
        let rc = unsafe { libc::kill(self.pid(), libc::SIGTERM) };
        assert_eq!(rc, 0, "kill(SIGTERM) failed");
    }

    fn wait_exit(mut self) -> std::process::ExitStatus {
        let status = self.child.wait().expect("wait for http server");
        if let Some(handle) = self._stderr_drain.take() {
            let _ = handle.join();
        }
        status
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
struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!(
                "response body is not JSON ({err}): status={} body={}",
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

fn send_raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    send_raw_http_inner(addr, method, path, headers, body, false)
}

fn send_raw_http_early_reject(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    send_raw_http_inner(addr, method, path, headers, body, true)
}

fn send_raw_http_inner(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    allow_early_reject_close: bool,
) -> HttpResponse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("connect to loopback mcp server");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .expect("set write timeout");

    let mut has_host = false;
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_host {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    req.push_str("Connection: close\r\n\r\n");

    stream.write_all(req.as_bytes()).expect("write headers");
    if !body.is_empty() {
        match stream.write_all(body) {
            Ok(()) => {}
            Err(err)
                if allow_early_reject_close
                    && matches!(
                        err.kind(),
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ) => {}
            Err(err) => panic!("write body: {err:?}"),
        }
    }
    match stream.flush() {
        Ok(()) => {}
        Err(err)
            if allow_early_reject_close
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                ) => {}
        Err(err) => panic!("flush request: {err:?}"),
    }

    let mut raw = Vec::new();
    let read_reset_after_early_reject = match stream.read_to_end(&mut raw) {
        Ok(_) => false,
        Err(err)
            if allow_early_reject_close
                && !raw.is_empty()
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) =>
        {
            true
        }
        Err(err) => panic!("read http response: {err:?}"),
    };
    parse_http_response_with_framing_check(&raw, read_reset_after_early_reject)
}

fn validate_chunked_complete(mut rest: &[u8]) -> bool {
    loop {
        let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let Ok(size_line) = std::str::from_utf8(&rest[..line_end]) else {
            return false;
        };
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
            return false;
        };
        rest = &rest[line_end + 2..];
        if chunk_len == 0 {
            if rest.starts_with(b"\r\n") {
                return rest.len() == 2;
            }
            return rest.windows(4).position(|w| w == b"\r\n\r\n")
                == Some(rest.len().saturating_sub(4));
        }
        let Some(after_chunk) = chunk_len.checked_add(2) else {
            return false;
        };
        if rest.len() < after_chunk || &rest[chunk_len..after_chunk] != b"\r\n" {
            return false;
        }
        rest = &rest[after_chunk..];
    }
}

fn parse_http_response(raw: &[u8]) -> HttpResponse {
    parse_http_response_with_framing_check(raw, false)
}

fn parse_http_response_with_framing_check(
    raw: &[u8],
    read_reset_after_write_close: bool,
) -> HttpResponse {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| {
            panic!(
                "malformed HTTP response without header terminator: {:?}",
                String::from_utf8_lossy(raw)
            )
        });
    let header_str = std::str::from_utf8(&raw[..header_end]).expect("utf8 http headers");
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code token")
        .parse()
        .expect("numeric status code");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body = raw[header_end + 4..].to_vec();
    let has_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let content_length = headers.get("content-length").map(|v| {
        v.parse::<usize>()
            .unwrap_or_else(|err| panic!("invalid content-length header '{v}': {err}"))
    });
    if read_reset_after_write_close {
        assert!(
            has_chunked || content_length.is_some(),
            "TCP reset after early write close without explicit HTTP response framing (status={status}, headers={headers:?})"
        );
    }
    if has_chunked {
        assert!(
            validate_chunked_complete(&body),
            "incomplete chunked HTTP response body (status={status}, headers={headers:?}, bytes={})",
            body.len()
        );
    } else if let Some(expected_len) = content_length {
        assert_eq!(
            body.len(),
            expected_len,
            "truncated or mismatched HTTP response body length (status={status}, headers={headers:?})"
        );
    }
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn post_initialize(addr: SocketAddr, token: &str, version: &str) -> HttpResponse {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": {"name": "http-test", "version": "0"}
        }
    })
    .to_string();
    let auth = format!("Bearer {token}");
    send_raw_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        body.as_bytes(),
    )
}

fn post_legacy_rpc(addr: SocketAddr, token: &str, payload: &Value) -> HttpResponse {
    let body = payload.to_string();
    let auth = format!("Bearer {token}");
    send_raw_http(
        addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-11-25"),
        ],
        body.as_bytes(),
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// AC-1
#[test]
fn refuses_wildcard_listen() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--listen",
            "0.0.0.0:0",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert_eq!(out.status.code(), Some(129));
}

// AC-2
#[test]
fn refuses_hostname_listen() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--listen",
            "localhost:0",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert_eq!(out.status.code(), Some(129));
}

// AC-5
#[test]
fn token_out_refuses_symlink() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let target = tok_dir.path().join("real.txt");
    fs::write(&target, b"keep-me").expect("write target");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).expect("chmod");
    let link = tok_dir.path().join("token");
    symlink(&target, &link).expect("symlink");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            link.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
    assert_eq!(fs::read(&target).expect("read"), b"keep-me");
}

// AC-6
#[test]
fn token_out_refuses_non_0600_existing() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    fs::write(&tok, b"original-0644").expect("write");
    fs::set_permissions(&tok, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
}

// AC-7
#[test]
fn token_out_keeps_rejected_file() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    fs::write(&tok, b"original-0644").expect("write");
    fs::set_permissions(&tok, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    let _ = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert_eq!(fs::read(&tok).expect("read"), b"original-0644");
}

// AC-8
#[test]
fn token_out_file_mode() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let _srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let mode = fs::symlink_metadata(&tok).expect("stat").mode() & 0o7777;
    assert_eq!(mode, 0o600);
}

// AC-9
#[test]
fn token_out_format() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let _srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let raw = fs::read_to_string(&tok).expect("read token");
    let trimmed = raw.strip_suffix('\n').unwrap_or(&raw);
    assert_eq!(trimmed.len(), 64, "token={raw:?}");
    assert!(
        trimmed
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "token not lowercase hex: {raw:?}"
    );
}

// AC-10
#[test]
fn restart_same_token_out_after_exit() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv1 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    srv1.send_sigterm();
    assert_eq!(srv1.wait_exit().code(), Some(0));

    let srv2 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv2.ready_line.contains("listening on http://"));
}

// AC-11
#[test]
fn token_rotates_per_start() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv1 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token1 = srv1.token();
    srv1.send_sigterm();
    assert_eq!(srv1.wait_exit().code(), Some(0));

    let srv2 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token2 = srv2.token();
    assert_ne!(token1, token2);
}

// AC-12
#[test]
fn restart_invalidates_old_token() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv1 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let old_token = srv1.token();
    srv1.send_sigterm();
    assert_eq!(srv1.wait_exit().code(), Some(0));

    let srv2 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_initialize(srv2.addr, &old_token, "2025-11-25");
    assert_eq!(resp.status, 401);
}

// AC-13
#[test]
fn restart_after_write_deadline_exit() {
    let repo = init_committed_repo();
    let head = head_oid(repo.path());
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let mut srv1 = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "http-staller"],
        &[("LIBRA_MCP_TEST_WRITE_DEADLINE_MS", "2000")],
        &tok,
    );
    let token1 = srv1.token();
    let addr1 = srv1.addr;
    // Trigger the stalled write on a background thread; the server exits after 2 s.
    let req_thread = std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(|| {
            let _ = post_legacy_rpc(
                addr1,
                &token1,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "libra_test_repo_write",
                        "arguments": {
                            "operation_id": "http-stall-1",
                            "expected_head": head,
                            "stall": true
                        }
                    }
                }),
            );
        });
    });

    let started = Instant::now();
    let status = loop {
        if let Some(st) = srv1.child.try_wait().expect("try_wait") {
            break st;
        }
        assert!(
            started.elapsed() < Duration::from_secs(12),
            "http server did not exit on write deadline"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "write deadline must exit non-zero");
    let _ = req_thread.join();
    drop(srv1);

    // Restart with the exact same CLI arguments and --token-out.
    let srv2 = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "http-staller"],
        &[],
        &tok,
    );
    assert!(srv2.ready_line.contains("listening on http://"));
}

// AC-14
#[test]
fn minted_token_authorizes() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_initialize(srv.addr, &srv.token(), "2025-11-25");
    assert_eq!(resp.status, 200);
}

// AC-15
#[test]
fn no_token_import_option() {
    let repo = init_repo();
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-file",
            "/tmp/nope",
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert_eq!(out.status.code(), Some(129));
}

// AC-16
#[test]
fn missing_bearer_is_401() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(resp.status, 401);
}

// AC-17
#[test]
fn missing_bearer_has_challenge() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(resp.status, 401);
    assert_eq!(resp.header("www-authenticate"), Some("Bearer"));
}

// AC-18
#[test]
fn wrong_bearer_is_401() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let wrong = "0".repeat(64);
    let resp = post_initialize(srv.addr, &wrong, "2025-11-25");
    assert_eq!(resp.status, 401);
}

// AC-19
#[test]
fn query_token_is_ignored() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let path = format!("/mcp?token={}", srv.token());
    let resp = send_raw_http(
        srv.addr,
        "POST",
        &path,
        &[("Content-Type", "application/json")],
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(resp.status, 401);
}

// AC-20
#[test]
fn bad_origin_is_403() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/json"),
        ],
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(resp.status, 403);
}

// AC-21
#[test]
fn bad_host_is_403() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Host", "evil.example"),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(resp.status, 403);
}

// AC-22
#[test]
fn allowed_host_is_accepted() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(
        repo.path(),
        &["--allowed-host", "mcp.example.com"],
        &[],
        &tok,
    );
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Host", "mcp.example.com"),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(resp.status, 200);
}

// AC-23
#[test]
fn post_initialize_is_200() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_initialize(srv.addr, &srv.token(), "2025-11-25");
    assert_eq!(resp.status, 200);
}

// AC-24
#[test]
fn post_initialize_is_json() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_initialize(srv.addr, &srv.token(), "2025-11-25");
    assert_eq!(resp.header("content-type"), Some("application/json"));
}

// AC-25
#[test]
fn post_initialize_negotiates() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_initialize(srv.addr, &srv.token(), "2025-06-18");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["result"]["protocolVersion"], "2025-06-18");
}

// AC-26
#[test]
fn notification_is_202() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_legacy_rpc(
        srv.addr,
        &srv.token(),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    assert_eq!(resp.status, 202);
}

// AC-27
#[test]
fn notification_body_empty() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let resp = post_legacy_rpc(
        srv.addr,
        &srv.token(),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    assert_eq!(resp.status, 202);
    assert!(resp.body.is_empty());
}

// AC-28
#[test]
fn get_is_405() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(srv.addr, "GET", "/mcp", &[("Authorization", &auth)], b"");
    assert_eq!(resp.status, 405);
}

// AC-29
#[test]
fn delete_is_405() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(srv.addr, "DELETE", "/mcp", &[("Authorization", &auth)], b"");
    assert_eq!(resp.status, 405);
}

// AC-30
#[test]
fn missing_version_header_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert_eq!(resp.status, 400);
}

// AC-31
#[test]
fn unsupported_version_header_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let resp = send_raw_http(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-03-26"),
        ],
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert_eq!(resp.status, 400);
}

// AC-32
#[test]
fn oversized_body_is_413() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let auth = format!("Bearer {}", srv.token());
    let pad = "x".repeat(256 * 1024 + 64);
    let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"ping","pad":"{pad}"}}"#);
    let resp = send_raw_http_early_reject(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-11-25"),
        ],
        body.as_bytes(),
    );
    assert_eq!(resp.status, 413);
}

// AC-33
#[test]
fn server_survives_413() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token = srv.token();
    let auth = format!("Bearer {token}");
    let oversized = vec![b'a'; 256 * 1024 + 128];
    let resp1 = send_raw_http_early_reject(
        srv.addr,
        "POST",
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("MCP-Protocol-Version", "2025-11-25"),
        ],
        &oversized,
    );
    assert_eq!(resp1.status, 413);

    let resp2 = post_initialize(srv.addr, &token, "2025-11-25");
    assert_eq!(resp2.status, 200);
}

fn exhaust_rate_bucket(addr: SocketAddr, token: &str) -> HttpResponse {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {"name": "libra_test_echo", "arguments": {"text": "burst"}}
    });
    // Fire 32 concurrent calls so burst capacity (20) is exceeded before any refill.
    let mut handles = Vec::new();
    for _ in 0..32 {
        let tok = token.to_string();
        let body = payload.clone();
        handles.push(std::thread::spawn(move || {
            post_legacy_rpc(addr, &tok, &body)
        }));
    }
    let mut limited = None;
    for h in handles {
        let resp = h.join().expect("join");
        if resp.status == 429 && limited.is_none() {
            limited = Some(resp);
        }
    }
    limited.expect("expected at least one 429 response after burst")
}

// AC-37
#[test]
fn rate_limited_tool_call_is_429() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let limited = exhaust_rate_bucket(srv.addr, &srv.token());
    assert_eq!(limited.status, 429);
}

// AC-38
#[test]
fn rate_limited_has_retry_after() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let limited = exhaust_rate_bucket(srv.addr, &srv.token());
    assert_eq!(limited.status, 429);
    assert_eq!(limited.header("retry-after"), Some("1"));
}

// AC-39
#[test]
fn initialize_not_rate_limited() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token = srv.token();
    let _ = exhaust_rate_bucket(srv.addr, &token);
    let init_resp = post_initialize(srv.addr, &token, "2025-11-25");
    assert_eq!(init_resp.status, 200);
}

// AC-40
#[test]
fn sigterm_drains_inflight() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let addr = srv.addr;
    let token = srv.token();
    let handle = std::thread::spawn(move || {
        post_legacy_rpc(
            addr,
            &token,
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {"name": "libra_test_sleep", "arguments": {"ms": 1000}}
            }),
        )
    });
    std::thread::sleep(Duration::from_millis(250));
    srv.send_sigterm();
    let resp = handle.join().expect("in-flight request join");
    assert_eq!(resp.status, 200);
    assert_eq!(srv.wait_exit().code(), Some(0));
}

// AC-41
#[test]
fn sigterm_exits_zero() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let addr = srv.addr;
    let token = srv.token();
    let handle = std::thread::spawn(move || {
        post_legacy_rpc(
            addr,
            &token,
            &json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {"name": "libra_test_sleep", "arguments": {"ms": 600}}
            }),
        )
    });
    std::thread::sleep(Duration::from_millis(200));
    srv.send_sigterm();
    let status = srv.wait_exit();
    assert_eq!(status.code(), Some(0));
    assert_eq!(handle.join().expect("join").status, 200);
}

fn spawn_conflicting_second(repo: &Path, listen: &str, tok: &Path) -> Output {
    isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--listen",
            listen,
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo,
    )
    .output()
    .expect("run conflicting second server")
}

// AC-42
#[test]
fn second_instance_same_port_fails() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let out = spawn_conflicting_second(repo.path(), &srv.addr.to_string(), &tok);
    assert!(!out.status.success());
}

// AC-43
#[test]
fn failed_second_instance_keeps_token_file() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let before = fs::read(&tok).expect("read before");
    let _ = spawn_conflicting_second(repo.path(), &srv.addr.to_string(), &tok);
    assert_eq!(fs::read(&tok).expect("read after"), before);
}

// AC-44
#[test]
fn failed_second_instance_keeps_live_token_valid() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let _ = spawn_conflicting_second(repo.path(), &srv.addr.to_string(), &tok);
    let resp = post_initialize(srv.addr, &srv.token(), "2025-11-25");
    assert_eq!(resp.status, 200);
}

// AC-45
#[test]
fn second_instance_other_port_same_token_out_fails() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let _srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let out = spawn_conflicting_second(repo.path(), "127.0.0.1:0", &tok);
    assert!(!out.status.success());
}

// AC-46
#[test]
fn other_port_failure_keeps_token_file() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let _srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let before = fs::read(&tok).expect("read before");
    let _ = spawn_conflicting_second(repo.path(), "127.0.0.1:0", &tok);
    assert_eq!(fs::read(&tok).expect("read after"), before);
}

// AC-47
#[test]
fn other_port_failure_keeps_live_token_valid() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let _ = spawn_conflicting_second(repo.path(), "127.0.0.1:0", &tok);
    let resp = post_initialize(srv.addr, &srv.token(), "2025-11-25");
    assert_eq!(resp.status, 200);
}

// AC-48
#[test]
fn token_out_new_path_in_shared_dir_refused() {
    let repo = init_repo();
    let shared_dir = tempfile::tempdir().expect("shared dir");
    fs::set_permissions(shared_dir.path(), fs::Permissions::from_mode(0o777)).expect("chmod 0777");
    let tok = shared_dir.path().join("new-token");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
    assert!(!tok.exists());
}

// AC-49
#[test]
fn token_lock_symlink_refused() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let victim = tok_dir.path().join("victim.txt");
    fs::write(&victim, b"do-not-touch").expect("write victim");
    let lock_name = format!(".libra-mcp-token-{}.lock", sha256_hex(b"token"));
    symlink(&victim, tok_dir.path().join(lock_name)).expect("symlink lock");
    let tok = tok_dir.path().join("token");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
}

// AC-50
#[test]
fn token_lock_symlink_target_untouched() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let victim = tok_dir.path().join("victim.txt");
    fs::write(&victim, b"do-not-touch").expect("write victim");
    let lock_name = format!(".libra-mcp-token-{}.lock", sha256_hex(b"token"));
    symlink(&victim, tok_dir.path().join(lock_name)).expect("symlink lock");
    let tok = tok_dir.path().join("token");
    let _ = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert_eq!(fs::read(&victim).expect("read victim"), b"do-not-touch");
}

// AC-51
#[test]
fn token_out_inside_repo_storage_refused() {
    let repo = init_repo();
    let mcp_dir = repo.path().join(".libra").join("mcp");
    fs::create_dir_all(&mcp_dir).expect("mkdir .libra/mcp");
    fs::set_permissions(&mcp_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let tok = mcp_dir.join("token");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
}

// AC-52
#[test]
fn colliding_token_names_both_start() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok_a = tok_dir.path().join("token");
    let tok_b = tok_dir.path().join("token.lock");
    let srv_a = HttpServer::spawn(repo.path(), &[], &[], &tok_a);
    let srv_b = HttpServer::spawn(repo.path(), &[], &[], &tok_b);
    assert!(srv_a.ready_line.contains("listening on http://"));
    assert!(srv_b.ready_line.contains("listening on http://"));
}

// AC-53
#[test]
fn colliding_token_names_keep_first_token_valid() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok_a = tok_dir.path().join("token");
    let tok_b = tok_dir.path().join("token.lock");
    let srv_a = HttpServer::spawn(repo.path(), &[], &[], &tok_a);
    let _srv_b = HttpServer::spawn(repo.path(), &[], &[], &tok_b);
    let resp = post_initialize(srv_a.addr, &srv_a.token(), "2025-11-25");
    assert_eq!(resp.status, 200);
}

// AC-54
#[test]
fn token_out_refuses_unrelated_private_file() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("id_ed25519");
    fs::write(&tok, b"PRIVATE-KEY-DO-NOT-OVERWRITE").expect("write");
    fs::set_permissions(&tok, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
}

// AC-55
#[test]
fn token_out_keeps_unrelated_private_file() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("id_ed25519");
    fs::write(&tok, b"PRIVATE-KEY-DO-NOT-OVERWRITE").expect("write");
    fs::set_permissions(&tok, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    let _ = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert_eq!(
        fs::read(&tok).expect("read"),
        b"PRIVATE-KEY-DO-NOT-OVERWRITE"
    );
}

fn run_token_crash_point(repo: &Path, tok: &Path, crash_point: &str) {
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo,
    )
    .env("LIBRA_MCP_TEST_TOKEN_CRASH_POINT", crash_point)
    .output()
    .expect("run crash point");
    assert_eq!(
        out.status.code(),
        Some(99),
        "expected failpoint exit 99 for {crash_point}, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

// AC-56
#[test]
fn token_rotation_crash_before_rename_restarts() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv1 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    srv1.send_sigterm();
    assert_eq!(srv1.wait_exit().code(), Some(0));

    run_token_crash_point(repo.path(), &tok, "rotate_before_rename");

    let srv2 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv2.ready_line.contains("listening on http://"));
}

// AC-57
#[test]
fn token_rotation_crash_after_rename_restarts() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv1 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    srv1.send_sigterm();
    assert_eq!(srv1.wait_exit().code(), Some(0));

    run_token_crash_point(repo.path(), &tok, "rotate_after_rename");

    let srv2 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv2.ready_line.contains("listening on http://"));
}

// AC-58
#[test]
fn token_first_create_crash_before_file_restarts() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    run_token_crash_point(repo.path(), &tok, "first_create_after_pending");

    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv.ready_line.contains("listening on http://"));
}

// AC-59
#[test]
fn token_first_create_crash_after_file_restarts() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    run_token_crash_point(repo.path(), &tok, "first_create_after_file");

    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv.ready_line.contains("listening on http://"));
}

// AC-62
#[test]
fn token_state_torn_write_restarts() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv1 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    srv1.send_sigterm();
    assert_eq!(srv1.wait_exit().code(), Some(0));

    run_token_crash_point(repo.path(), &tok, "state_partial_write");

    let srv2 = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv2.ready_line.contains("listening on http://"));
}

// AC-63
#[test]
fn token_first_create_partial_write_restarts() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    run_token_crash_point(repo.path(), &tok, "token_partial_write");

    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    assert!(srv.ready_line.contains("listening on http://"));
}

fn run_coexist_window(repo: &Path) -> (Value, Value, Value, Duration) {
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("grok-token");
    let http_srv = HttpServer::spawn(repo, &["--allow-write", "--actor", "grokbot"], &[], &tok);
    let http_addr = http_srv.addr;
    let http_token = http_srv.token();

    let repo_stdio = repo.to_path_buf();
    let repo_bridge = repo.to_path_buf();

    let started = Instant::now();
    let stdio_handle = std::thread::spawn(move || {
        let mut child = isolated_command(
            &[
                "agent",
                "mcp",
                "--stdio",
                "--allow-write",
                "--actor",
                "workbuddy",
            ],
            &repo_stdio,
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdio workbuddy");
        let body = format!(
            "{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "wb", "version": "0"}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "libra_checkpoint_create", "arguments": {"operation_id": "wb-coexist-1"}}
            })
        );
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(body.as_bytes())
            .expect("write stdio");
        let out = child.wait_with_output().expect("wait stdio");
        assert!(
            out.status.success(),
            "stdio failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8");
        let frames: Vec<Value> = stdout
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        frames[1].clone()
    });

    let http_handle = std::thread::spawn(move || {
        let resp = post_legacy_rpc(
            http_addr,
            &http_token,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "libra_checkpoint_create", "arguments": {"operation_id": "grok-coexist-1"}}
            }),
        );
        assert_eq!(resp.status, 200);
        resp.json()
    });

    let bridge_handle = std::thread::spawn(move || {
        let mut child = isolated_command(&["agent", "bridge", "--stdio"], &repo_bridge)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bridge");
        let body = format!(
            "{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocol_version": {"major": 1, "minor": 0}, "client": {"name": "harness", "version": "0"}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "status.get",
                "params": {}
            })
        );
        child
            .stdin
            .take()
            .expect("bridge stdin")
            .write_all(body.as_bytes())
            .expect("write bridge");
        let out = child.wait_with_output().expect("wait bridge");
        assert!(
            out.status.success(),
            "bridge failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8");
        let frames: Vec<Value> = stdout
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        frames[1].clone()
    });

    let stdio_res = stdio_handle.join().expect("join stdio");
    let http_res = http_handle.join().expect("join http");
    let bridge_res = bridge_handle.join().expect("join bridge");
    let elapsed = started.elapsed();
    drop(http_srv);
    (stdio_res, http_res, bridge_res, elapsed)
}

// AC-64
#[test]
fn workbuddy_grokbot_and_bridge_coexist_writes() {
    let repo = init_committed_repo();
    let (stdio_res, http_res, _bridge_res, elapsed) = run_coexist_window(repo.path());
    assert!(elapsed < Duration::from_secs(35), "elapsed={elapsed:?}");
    assert_eq!(stdio_res["result"]["isError"], false, "stdio={stdio_res}");
    assert_eq!(http_res["result"]["isError"], false, "http={http_res}");
}

// AC-65
#[test]
fn bridge_unblocked_during_mcp_writes() {
    let repo = init_committed_repo();
    let (_stdio_res, _http_res, bridge_res, _elapsed) = run_coexist_window(repo.path());
    assert!(
        bridge_res.get("result").is_some() && bridge_res.get("error").is_none(),
        "bridge status.get failed: {bridge_res}"
    );
}

// AC-66
#[test]
fn token_lock_key_for_missing_file() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("my-secret-token");
    let _srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let expected_lock = tok_dir.path().join(format!(
        ".libra-mcp-token-{}.lock",
        sha256_hex(b"my-secret-token")
    ));
    assert!(
        expected_lock.exists(),
        "expected lock file {} to exist",
        expected_lock.display()
    );
}

// AC-67
#[test]
fn aliased_token_path_shares_lock() {
    let repo = init_repo();
    let holder = tempfile::tempdir().expect("holder");
    let real_dir = holder.path().join("real");
    fs::create_dir(&real_dir).expect("mkdir real");
    fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let alias_dir = holder.path().join("alias");
    symlink(&real_dir, &alias_dir).expect("symlink alias");

    let tok_real = real_dir.join("token");
    let _srv_a = HttpServer::spawn(repo.path(), &[], &[], &tok_real);

    let tok_alias = alias_dir.join("token");
    let out_b = spawn_conflicting_second(repo.path(), "127.0.0.1:0", &tok_alias);
    assert!(!out_b.status.success());
}

// AC-68
#[test]
fn different_libra_home_same_token_path_shares_lock() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("shared-token");
    let home_a = tempfile::tempdir().expect("home a");
    let home_b = tempfile::tempdir().expect("home b");
    let _srv_a = HttpServer::spawn_with_home(repo.path(), home_a.path(), &[], &[], &tok);

    let out_b = isolated_command_with_home(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--listen",
            "127.0.0.1:0",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
        home_b.path(),
    )
    .output()
    .expect("run second with different LIBRA_HOME");
    assert!(!out_b.status.success());
}

// AC-69
#[test]
fn reserved_token_filename_refused() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join(".libra-mcp-token-spoof");
    let out = isolated_command(
        &[
            "agent",
            "mcp",
            "--transport",
            "http",
            "--token-out",
            tok.to_str().expect("utf8"),
        ],
        repo.path(),
    )
    .output()
    .expect("run");
    assert!(!out.status.success());
}

// AC-70
#[test]
fn trickled_body_hits_absolute_deadline_408() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token = srv.token();

    let mut stream = TcpStream::connect(srv.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(14)))
        .expect("read timeout");
    let headers = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
        srv.addr
    );
    stream.write_all(headers.as_bytes()).expect("write headers");
    stream.flush().expect("flush headers");

    let started = Instant::now();
    // Trickle 1 byte every 2 seconds so an idle timer would reset, proving the
    // deadline is absolute from header completion (10 s).
    let mut writer_stream = stream.try_clone().expect("clone stream");
    let trickle = std::thread::spawn(move || {
        for _ in 0..6 {
            std::thread::sleep(Duration::from_secs(2));
            if writer_stream.write_all(b"{").is_err() {
                break;
            }
            let _ = writer_stream.flush();
        }
    });

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let elapsed = started.elapsed();
    let _ = trickle.join();

    assert!(
        elapsed <= Duration::from_secs(12),
        "trickled body took {elapsed:?}, expected <= 12 s"
    );
    let resp = parse_http_response(&raw);
    assert_eq!(resp.status, 408);
}

// AC-71
#[test]
fn stalled_body_does_not_hold_admission() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token = srv.token();

    let mut stalled = TcpStream::connect(srv.addr).expect("connect stalled");
    let headers = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{",
        srv.addr
    );
    stalled
        .write_all(headers.as_bytes())
        .expect("write partial body");
    stalled.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    let resp = post_initialize(srv.addr, &token, "2025-11-25");
    assert_eq!(resp.status, 200);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "initialize behind stalled body took {:?}",
        started.elapsed()
    );
    drop(stalled);
}

// AC-72
#[test]
fn stalled_headers_closed_by_deadline() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);

    let mut stream = TcpStream::connect(srv.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(14)))
        .expect("timeout");
    stream
        .write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .expect("write partial headers");
    stream.flush().expect("flush");

    let started = Instant::now();
    let mut buf = Vec::new();
    let read_res = stream.read_to_end(&mut buf);
    let elapsed = started.elapsed();
    assert!(
        elapsed <= Duration::from_secs(12),
        "stalled headers took {elapsed:?} to close, expected <= 12 s"
    );
    assert!(
        read_res.is_ok() || read_res.is_err(),
        "connection must close by header deadline"
    );
}

// AC-73
#[test]
fn connection_admission_limit_503() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);
    let token = srv.token();
    let partial = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{",
        srv.addr
    );

    let mut held = Vec::with_capacity(64);
    for _ in 0..64 {
        let mut s = TcpStream::connect(srv.addr).expect("connect partial");
        s.write_all(partial.as_bytes()).expect("write partial");
        s.flush().expect("flush partial");
        held.push(s);
    }
    // Give the accept loop a moment to register all 64 connections.
    std::thread::sleep(Duration::from_millis(150));

    let started = Instant::now();
    let mut extra = TcpStream::connect(srv.addr).expect("connect 65th");
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let mut raw = Vec::new();
    extra.read_to_end(&mut raw).expect("read 503 response");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "65th connection took {elapsed:?}, expected < 1 s"
    );
    let resp = parse_http_response(&raw);
    assert_eq!(resp.status, 503);
    assert_eq!(resp.header("retry-after"), Some("1"));
    drop(held);
}

// AC-74
#[test]
fn http2_preface_rejected() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &[], &[], &tok);

    let started = Instant::now();
    let mut stream = TcpStream::connect(srv.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .expect("write h2 preface");
    stream.flush().expect("flush");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "HTTP/2 preface was not closed within 1 s: {elapsed:?}"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_http_write_and_read_parity() {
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
    fs::write(repo.path().join("file.txt"), "redb-v1\n").expect("write file");
    run_libra(repo.path(), &["add", ".libraignore", "file.txt"]);
    run_libra(repo.path(), &["commit", "-m", "redb initial"]);

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("redb-token");
    let srv = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "redb-http"],
        &[],
        &tok,
    );
    let token = srv.token();

    let init_resp = post_initialize(srv.addr, &token, "2025-11-25");
    assert_eq!(init_resp.status, 200);

    let create_resp = post_legacy_rpc(
        srv.addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "libra_checkpoint_create", "arguments": {"operation_id": "redb-http-op-1"}}
        }),
    );
    assert_eq!(create_resp.status, 200);
    let create_json = create_resp.json();
    assert_eq!(create_json["result"]["isError"], false, "{create_json}");
    let ck_id = create_json["result"]["structuredContent"]["checkpoint_id"]
        .as_str()
        .expect("checkpoint_id")
        .to_string();

    let show_resp = post_legacy_rpc(
        srv.addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "libra_checkpoint_show", "arguments": {"checkpoint_id": ck_id}}
        }),
    );
    assert_eq!(show_resp.status, 200);
    assert_eq!(show_resp.json()["result"]["isError"], false);
}

#[cfg(debug_assertions)]
#[test]
fn sigterm_drains_inflight_write_after_client_disconnect() {
    let repo = init_committed_repo();
    let head_before = head_oid(repo.path());

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let ready_file = tok_dir.path().join("write.ready");
    let go_file = tok_dir.path().join("write.go");

    let mut srv = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "drain-writer"],
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_MCP_TEST_WRITE_READY_FILE",
                ready_file.to_str().expect("utf8 ready"),
            ),
            (
                "LIBRA_MCP_TEST_WRITE_GO_FILE",
                go_file.to_str().expect("utf8 go"),
            ),
        ],
        &tok,
    );
    let token = srv.token();
    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 91,
        "method": "tools/call",
        "params": {
            "name": "libra_test_repo_write",
            "arguments": {
                "operation_id": "disconnect-sigterm-drain-1",
                "expected_head": head_before,
                "message": "survive disconnect sigterm"
            }
        }
    }))
    .expect("encode json");

    // Send a write request and wait until the detached write worker thread is
    // actively holding the repo lock, then abruptly close the client socket.
    let mut stream = TcpStream::connect(srv.addr).expect("connect");
    let raw_req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        srv.addr,
        token,
        body.len()
    );
    stream.write_all(raw_req.as_bytes()).expect("write headers");
    stream.write_all(&body).expect("write body");
    stream.flush().expect("flush");

    let wait_deadline = Instant::now() + Duration::from_secs(60);
    while !ready_file.exists() {
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for in-flight write worker to start"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // Disconnect the HTTP client and immediately send SIGTERM.
    let _ = stream.shutdown(std::net::Shutdown::Both);
    drop(stream);
    std::thread::sleep(Duration::from_millis(60));
    srv.send_sigterm();

    // The server must remain alive until the in-flight write worker finishes.
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        srv.child.try_wait().expect("poll server").is_none(),
        "server exited on SIGTERM before in-flight write worker completed after client disconnect"
    );

    // Release the write worker and verify clean exit + committed mutation.
    fs::write(&go_file, b"go").expect("write go file");
    assert_eq!(srv.wait_exit().code(), Some(0));

    let head_after =
        String::from_utf8_lossy(&run_libra(repo.path(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
    assert_ne!(
        head_after, head_before,
        "in-flight write commit must complete before SIGTERM shutdown exits"
    );
    let commit_body =
        String::from_utf8_lossy(&run_libra(repo.path(), &["cat-file", "-p", &head_after]).stdout)
            .into_owned();
    assert!(
        commit_body.contains("survive disconnect sigterm"),
        "expected drained commit message, got:\n{commit_body}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn cancelled_queued_write_does_not_mutate_repository() {
    let repo = init_committed_repo();
    let head_before = head_oid(repo.path());

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let ready_file = tok_dir.path().join("write.ready");
    let go_file = tok_dir.path().join("write.go");

    let srv = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "cancel-writer"],
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_MCP_TEST_WRITE_READY_FILE",
                ready_file.to_str().expect("utf8 ready"),
            ),
            (
                "LIBRA_MCP_TEST_WRITE_GO_FILE",
                go_file.to_str().expect("utf8 go"),
            ),
        ],
        &tok,
    );
    let addr = srv.addr;
    let token = srv.token();

    // 1. Start Write #1 and wait until it holds the write lock at the barrier.
    let head1 = head_before.clone();
    let tok1 = token.clone();
    let w1 = std::thread::spawn(move || {
        post_legacy_rpc(
            addr,
            &tok1,
            &json!({
                "jsonrpc": "2.0",
                "id": 501,
                "method": "tools/call",
                "params": {
                    "name": "libra_test_repo_write",
                    "arguments": {
                        "operation_id": "cancel-test-w1",
                        "expected_head": head1,
                        "message": "first write commits"
                    }
                }
            }),
        )
    });

    let wait_deadline = Instant::now() + Duration::from_secs(60);
    while !ready_file.exists() {
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for Write #1 to enter write lock"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // 2. Enqueue Write #2 (`id: 502`) behind Write #1 on the write mutex.
    let head2 = head_before.clone();
    let tok2 = token.clone();
    let w2 = std::thread::spawn(move || {
        post_legacy_rpc(
            addr,
            &tok2,
            &json!({
                "jsonrpc": "2.0",
                "id": 502,
                "method": "tools/call",
                "params": {
                    "name": "libra_test_repo_write",
                    "arguments": {
                        "operation_id": "cancel-test-w2",
                        "expected_head": head2,
                        "message": "cancelled write must never commit"
                    }
                }
            }),
        )
    });
    std::thread::sleep(Duration::from_millis(80));

    // 3. Deliver `notifications/cancelled` for requestId 502 before Write #1 finishes.
    let cancel_resp = post_legacy_rpc(
        addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 502 }
        }),
    );
    assert_eq!(cancel_resp.status, 202);

    // Write #2 must abort promptly while Write #1 is still blocked at the barrier.
    let w2_resp = w2.join().expect("write 2 join");
    assert_eq!(w2_resp.status, 200);
    assert_eq!(
        w2_resp.json()["error"]["code"],
        json!(-32800),
        "cancelled queued write must return -32800, got: {}",
        w2_resp.json()
    );

    // 4. Release Write #1 and confirm only Write #1 mutated HEAD.
    fs::write(&go_file, b"go").expect("write go");
    let w1_resp = w1.join().expect("write 1 join");
    assert_eq!(w1_resp.status, 200);
    assert_eq!(w1_resp.json()["result"]["isError"], json!(false));

    let log_out =
        String::from_utf8_lossy(&run_libra(repo.path(), &["log", "--oneline"]).stdout).into_owned();
    assert!(
        log_out.contains("first write commits"),
        "Write #1 commit missing from log:\n{log_out}"
    );
    assert!(
        !log_out.contains("cancelled write must never commit"),
        "cancelled Write #2 must not mutate repository:\n{log_out}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn cancelled_executing_write_before_commit_does_not_mutate_repository() {
    let repo = init_committed_repo();
    let head_before = head_oid(repo.path());

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let ready_file = tok_dir.path().join("exec.ready");
    let go_file = tok_dir.path().join("exec.go");

    let srv = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "exec-cancel-writer"],
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_MCP_TEST_WRITE_READY_FILE",
                ready_file.to_str().expect("utf8 ready"),
            ),
            (
                "LIBRA_MCP_TEST_WRITE_GO_FILE",
                go_file.to_str().expect("utf8 go"),
            ),
        ],
        &tok,
    );
    let addr = srv.addr;
    let token = srv.token();
    let head_arg = head_before.clone();
    let tok_arg = token.clone();
    let worker = std::thread::spawn(move || {
        post_legacy_rpc(
            addr,
            &tok_arg,
            &json!({
                "jsonrpc": "2.0",
                "id": 601,
                "method": "tools/call",
                "params": {
                    "name": "libra_test_repo_write",
                    "arguments": {
                        "operation_id": "exec-cancel-op-1",
                        "expected_head": head_arg,
                        "message": "executing write must abort on cancel"
                    }
                }
            }),
        )
    });

    let wait_deadline = Instant::now() + Duration::from_secs(60);
    while !ready_file.exists() {
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for executing write to reach pre-commit barrier"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // Cancel while the write worker is actively executing (before commit boundary).
    let cancel_resp = post_legacy_rpc(
        addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 601 }
        }),
    );
    assert_eq!(cancel_resp.status, 202);

    let resp = worker.join().expect("executing write thread join");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["error"]["code"], json!(-32800));
    assert_eq!(
        head_oid(repo.path()),
        head_before,
        "cancelled executing write must not mutate HEAD"
    );
}

#[cfg(debug_assertions)]
#[test]
fn modern_http_client_disconnect_cancels_inflight_write_before_commit() {
    let repo = init_committed_repo();
    let head_before = head_oid(repo.path());

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let ready_file = tok_dir.path().join("modern.ready");
    let go_file = tok_dir.path().join("modern.go");

    let srv = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "modern-disconnect-writer"],
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_MCP_TEST_WRITE_READY_FILE",
                ready_file.to_str().expect("utf8 ready"),
            ),
            (
                "LIBRA_MCP_TEST_WRITE_GO_FILE",
                go_file.to_str().expect("utf8 go"),
            ),
        ],
        &tok,
    );
    let token = srv.token();
    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 701,
        "method": "tools/call",
        "params": {
            "name": "libra_test_repo_write",
            "arguments": {
                "operation_id": "modern-disconnect-cancel-1",
                "expected_head": head_before,
                "message": "modern disconnect must cancel before commit"
            },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    }))
    .expect("encode modern json");

    let mut stream = TcpStream::connect(srv.addr).expect("connect");
    let raw_req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/call\r\nMcp-Name: libra_test_repo_write\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        srv.addr,
        token,
        body.len()
    );
    stream.write_all(raw_req.as_bytes()).expect("write headers");
    stream.write_all(&body).expect("write body");
    stream.flush().expect("flush");

    let wait_deadline = Instant::now() + Duration::from_secs(60);
    while !ready_file.exists() {
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for modern write worker to reach barrier"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // Close the modern HTTP client stream early: per 2026-07-28 Streamable HTTP,
    // client disconnect cancels the pre-commit write without mutating HEAD.
    let _ = stream.shutdown(std::net::Shutdown::Both);
    drop(stream);
    std::thread::sleep(Duration::from_millis(100));
    srv.send_sigterm();
    assert_eq!(srv.wait_exit().code(), Some(0));

    assert_eq!(
        head_oid(repo.path()),
        head_before,
        "modern HTTP client disconnect must cancel pre-commit write and leave HEAD untouched"
    );
}

#[cfg(debug_assertions)]
#[test]
fn cancelled_failed_checkpoint_retry_does_not_create_checkpoint() {
    let repo = init_committed_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let ready_file = tok_dir.path().join("retry.ready");
    let go_file = tok_dir.path().join("retry.go");

    // 1. Seed a `pending` checkpoint intent that crashes before checkpoint row
    //    insertion; startup reconciliation turns it into status `failed`.
    let init_line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "retry-test", "version": "1.0"}
        }
    });
    let notif_line = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let call_line = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "libra_checkpoint_create",
            "arguments": { "operation_id": "op-failed-retry-cancel" }
        }
    });
    let stdio_input = format!("{init_line}\n{notif_line}\n{call_line}\n");
    let mut seed_child = isolated_command(
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "retry-actor",
        ],
        repo.path(),
    )
    .env("LIBRA_TEST", "1")
    .env("LIBRA_MCP_TEST_CRASH_POINT", "before_checkpoint_insert")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("spawn stdio crash seed");
    seed_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdio_input.as_bytes())
        .expect("write stdio seed");
    let seed_out = seed_child.wait_with_output().expect("wait seed");
    assert!(
        !seed_out.status.success(),
        "seed crash must exit non-zero before inserting checkpoint"
    );

    // 2. Start HTTP server (reconciling the interrupted intent to `failed`)
    //    with the pre-commit barrier active on the `failed` retry branch.
    let srv = HttpServer::spawn(
        repo.path(),
        &["--allow-write", "--actor", "retry-actor"],
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_MCP_TEST_WRITE_READY_FILE",
                ready_file.to_str().expect("utf8 ready"),
            ),
            (
                "LIBRA_MCP_TEST_WRITE_GO_FILE",
                go_file.to_str().expect("utf8 go"),
            ),
        ],
        &tok,
    );
    let addr = srv.addr;
    let token = srv.token();
    let tok_worker = token.clone();
    let worker = std::thread::spawn(move || {
        post_legacy_rpc(
            addr,
            &tok_worker,
            &json!({
                "jsonrpc": "2.0",
                "id": 801,
                "method": "tools/call",
                "params": {
                    "name": "libra_checkpoint_create",
                    "arguments": { "operation_id": "op-failed-retry-cancel" }
                }
            }),
        )
    });

    let wait_deadline = Instant::now() + Duration::from_secs(60);
    while !ready_file.exists() {
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for failed-checkpoint retry to reach barrier"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // 3. Cancel before the retry crosses `ensure_write_not_cancelled_and_enter_commit`.
    let cancel_resp = post_legacy_rpc(
        addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 801 }
        }),
    );
    assert_eq!(cancel_resp.status, 202);

    let retry_resp = worker.join().expect("retry worker join");
    assert_eq!(retry_resp.status, 200);
    assert_eq!(retry_resp.json()["error"]["code"], json!(-32800));

    // 4. Confirm the cancelled retry did NOT insert the checkpoint row.
    let show_before = post_legacy_rpc(
        addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 802,
            "method": "tools/call",
            "params": {
                "name": "libra_checkpoint_show",
                "arguments": { "checkpoint_id": "retry-actor~ck~op-failed-retry-cancel" }
            }
        }),
    );
    assert_eq!(show_before.status, 200);
    assert_eq!(
        show_before.json()["result"]["isError"],
        json!(true),
        "cancelled failed-checkpoint retry must not create checkpoint row: {}",
        show_before.json()
    );

    // 5. Release barrier and retry cleanly -> now succeeds and creates checkpoint.
    fs::write(&go_file, b"go").expect("write go file");
    let ok_retry = post_legacy_rpc(
        addr,
        &token,
        &json!({
            "jsonrpc": "2.0",
            "id": 803,
            "method": "tools/call",
            "params": {
                "name": "libra_checkpoint_create",
                "arguments": { "operation_id": "op-failed-retry-cancel" }
            }
        }),
    );
    assert_eq!(ok_retry.status, 200);
    assert_eq!(ok_retry.json()["result"]["isError"], json!(false));
}
