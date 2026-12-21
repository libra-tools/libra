//! MCP `2026-07-28` modern protocol era, `server/discover`, per-request `_meta`,
//! dual-era stdio/HTTP parity, and Streamable HTTP routing header gates
//! (plan-20261019 MC-14, AC-1..49).
//!
//! Runs against the real `libra` binary in isolated temporary repositories so
//! all tests execute safely in parallel without `#[serial]`.

#[cfg(unix)]
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    process::Child,
    sync::mpsc,
    time::Duration,
};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

#[cfg(unix)]
use base64::Engine as _;
use serde_json::{Value, json};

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
        .env("LC_ALL", "C");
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
    fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n").expect("write ignore");
    fs::write(repo.path().join("hello.txt"), "hello\n").expect("write hello");
    run_libra(repo.path(), &["add", ".libraignore", "hello.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial"]);
    repo
}

fn run_stdio(cwd: &Path, messages: &[Value]) -> Vec<Value> {
    let mut body = String::new();
    for msg in messages {
        body.push_str(&msg.to_string());
        body.push('\n');
    }
    let mut child = isolated_command(&["agent", "mcp", "--stdio"], cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdio mcp");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(body.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait stdio");
    assert!(
        out.status.success(),
        "stdio mcp failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8 stdout")
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("json frame"))
        .collect()
}

fn modern_meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "modern-test", "version": "0.1"}
    })
}

fn discover_req(id: i64, version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "server/discover",
        "params": { "_meta": modern_meta(version) }
    })
}

fn modern_tools_list_req(id: i64, version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/list",
        "params": { "_meta": modern_meta(version) }
    })
}

fn modern_tool_call_req(id: i64, version: &str, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "_meta": modern_meta(version),
            "name": name,
            "arguments": arguments
        }
    })
}

fn legacy_initialize_req(id: i64, version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": {"name": "legacy-test", "version": "0.1"}
        }
    })
}

#[cfg(unix)]
struct HttpServer {
    child: Child,
    addr: SocketAddr,
    token_path: PathBuf,
    _stderr_drain: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl HttpServer {
    fn spawn(repo: &Path, token_path: &Path) -> Self {
        let token_str = token_path.to_str().expect("utf8 token path");
        let mut child = isolated_command(
            &[
                "agent",
                "mcp",
                "--transport",
                "http",
                "--token-out",
                token_str,
            ],
            repo,
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn http mcp");

        let stderr = child.stderr.take().expect("stderr");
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
                            let _ = tx.send(Err(format!("{seen}\n{err}")));
                        }
                        break;
                    }
                }
            }
        });

        let ready = match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => panic!("http server failed to start: {err}"),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for http server");
            }
        };
        let prefix = "listening on http://";
        let start = ready.find(prefix).expect("prefix") + prefix.len();
        let after = &ready[start..];
        let addr: SocketAddr = after
            .strip_suffix("/mcp")
            .unwrap_or(after)
            .parse()
            .expect("addr");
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

#[cfg(unix)]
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

#[cfg(unix)]
struct HttpResponse {
    status: u16,
    _headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[cfg(unix)]
impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!(
                "non-JSON HTTP response ({err}): status={} body={}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

#[cfg(unix)]
fn post_http(
    addr: SocketAddr,
    token: &str,
    extra_headers: &[(&str, &str)],
    payload: &Value,
) -> HttpResponse {
    let body = payload.to_string();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n"
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read");
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("crlf");
    let header_str = std::str::from_utf8(&raw[..header_end]).expect("utf8");
    let mut lines = header_str.split("\r\n");
    let status: u16 = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("code")
        .parse()
        .expect("u16");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    HttpResponse {
        status,
        _headers: headers,
        body: raw[header_end + 4..].to_vec(),
    }
}

// AC-1
#[test]
fn discover_versions() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    assert_eq!(
        frames[0]["result"]["supportedVersions"],
        json!(["2026-07-28", "2025-11-25", "2025-06-18"])
    );
}

// AC-2
#[test]
fn discover_capabilities() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    assert_eq!(
        frames[0]["result"]["capabilities"],
        json!({"tools": {"listChanged": false}})
    );
}

// AC-3
#[test]
fn modern_tools_list_without_initialize() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "2026-07-28")]);
    assert!(frames[0].get("result").is_some());
    assert!(frames[0].get("error").is_none());
}

// AC-4
#[test]
fn modern_result_type_complete() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "2026-07-28")]);
    assert_eq!(frames[0]["result"]["resultType"], "complete");
}

// AC-5
#[test]
fn discover_result_type_complete() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    assert_eq!(frames[0]["result"]["resultType"], "complete");
}

// AC-6
#[test]
fn discover_ttl_ms_zero() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    assert_eq!(frames[0]["result"]["ttlMs"], 0);
}

// AC-7
#[test]
fn discover_cache_scope_private() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    assert_eq!(frames[0]["result"]["cacheScope"], "private");
}

// AC-8
#[test]
fn discover_result_matches_pinned_schema() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    let result = &frames[0]["result"];
    let schema: Value =
        serde_json::from_str(include_str!("../fixtures/mcp/schema-2026-07-28.json"))
            .expect("parse pinned 2026-07-28 schema");
    let mut entry = schema.as_object().expect("schema root object").clone();
    entry.insert(
        "$ref".to_string(),
        Value::String("#/$defs/DiscoverResult".to_string()),
    );
    let wrapped = Value::Object(entry);
    let validator = jsonschema::validator_for(&wrapped).expect("compile DiscoverResult validator");
    if let Err(err) = validator.validate(result) {
        panic!("DiscoverResult failed pinned 2026-07-28 schema validation: {err}\nresult={result}");
    }
}

// AC-9
#[test]
fn tool_success_result_type_complete() {
    let repo = init_repo();
    let frames = run_stdio(
        repo.path(),
        &[modern_tool_call_req(
            1,
            "2026-07-28",
            "libra_status",
            json!({}),
        )],
    );
    assert_eq!(frames[0]["result"]["isError"], false);
    assert_eq!(frames[0]["result"]["resultType"], "complete");
}

// AC-10
#[test]
fn tool_error_result_type_complete() {
    let repo = init_repo();
    let frames = run_stdio(
        repo.path(),
        &[modern_tool_call_req(
            1,
            "2026-07-28",
            "libra_status",
            json!({"unexpected": true}),
        )],
    );
    assert_eq!(frames[0]["result"]["isError"], true);
    assert_eq!(frames[0]["result"]["resultType"], "complete");
}

// AC-11
#[test]
fn modern_tools_list_ttl() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "2026-07-28")]);
    assert!(frames[0]["result"]["ttlMs"].as_u64().is_some());
}

// AC-12
#[test]
fn modern_tools_list_cache_scope() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "2026-07-28")]);
    assert_eq!(frames[0]["result"]["cacheScope"], "private");
}

// AC-13
#[test]
fn modern_result_server_info() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "2026-07-28")]);
    let server_info = &frames[0]["result"]["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(server_info["name"], "libra");
    assert_eq!(server_info["version"], env!("CARGO_PKG_VERSION"));
}

// AC-14
#[test]
fn unsupported_modern_version_is_32022() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "1900-01-01")]);
    assert_eq!(frames[0]["error"]["code"], -32022);
}

// AC-15
#[test]
fn unsupported_version_lists_supported() {
    let repo = init_repo();
    let discover = run_stdio(repo.path(), &[discover_req(1, "2026-07-28")]);
    let supported = &discover[0]["result"]["supportedVersions"];
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(2, "1900-01-01")]);
    assert_eq!(&frames[0]["error"]["data"]["supported"], supported);
}

// AC-16
#[test]
fn unsupported_version_echoes_requested() {
    let repo = init_repo();
    let frames = run_stdio(repo.path(), &[modern_tools_list_req(1, "1900-01-01")]);
    assert_eq!(frames[0]["error"]["data"]["requested"], "1900-01-01");
}

// AC-17
#[test]
fn missing_client_capabilities_is_32602() {
    let repo = init_repo();
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28"
            }
        }
    });
    let frames = run_stdio(repo.path(), &[req]);
    assert_eq!(frames[0]["error"]["code"], -32602);
}

// AC-18
#[test]
fn missing_protocol_version_is_32602() {
    let repo = init_repo();
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let frames = run_stdio(repo.path(), &[req]);
    assert_eq!(frames[0]["error"]["code"], -32602);
}

// AC-19
#[cfg(unix)]
#[test]
fn http_missing_meta_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/list"),
        ],
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    );
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json()["error"]["code"], -32602);
}

// AC-20
#[test]
fn modern_and_legacy_results_match() {
    let repo = init_repo();
    let modern_frames = run_stdio(
        repo.path(),
        &[modern_tool_call_req(
            1,
            "2026-07-28",
            "libra_status",
            json!({}),
        )],
    );
    let legacy_frames = run_stdio(
        repo.path(),
        &[
            legacy_initialize_req(1, "2025-11-25"),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "libra_status", "arguments": {}}
            }),
        ],
    );
    assert_eq!(
        modern_frames[0]["result"]["structuredContent"],
        legacy_frames[1]["result"]["structuredContent"]
    );
}

// AC-21
#[test]
fn legacy_results_have_no_result_type() {
    let repo = init_repo();
    let frames = run_stdio(
        repo.path(),
        &[
            legacy_initialize_req(1, "2025-11-25"),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ],
    );
    assert!(frames[1]["result"].get("resultType").is_none());
}

// AC-22
#[test]
fn legacy_results_have_no_ttl() {
    let repo = init_repo();
    let frames = run_stdio(
        repo.path(),
        &[
            legacy_initialize_req(1, "2025-11-25"),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ],
    );
    assert!(frames[1]["result"].get("ttlMs").is_none());
}

// AC-23
#[test]
fn modern_ping_is_method_not_found() {
    let repo = init_repo();
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "ping",
        "params": { "_meta": modern_meta("2026-07-28") }
    });
    let frames = run_stdio(repo.path(), &[req]);
    assert_eq!(frames[0]["error"]["code"], -32601);
}

// AC-24
#[cfg(unix)]
#[test]
fn http_modern_ping_is_404() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "ping"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json()["error"]["code"], -32601);
}

// AC-25
#[test]
fn legacy_ping_still_works() {
    let repo = init_repo();
    let frames = run_stdio(
        repo.path(),
        &[
            legacy_initialize_req(1, "2025-11-25"),
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        ],
    );
    assert_eq!(frames[1]["result"], json!({}));
}

// AC-26
#[cfg(unix)]
#[test]
fn http_version_header_mismatch_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/list"),
        ],
        &modern_tools_list_req(1, "2025-11-25"),
    );
    assert_eq!(resp.status, 400);
}

// AC-27
#[cfg(unix)]
#[test]
fn http_version_header_mismatch_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/list"),
        ],
        &modern_tools_list_req(1, "2025-11-25"),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-28
#[cfg(unix)]
#[test]
fn http_method_header_mismatch_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "server/discover"),
        ],
        &modern_tools_list_req(1, "2026-07-28"),
    );
    assert_eq!(resp.status, 400);
}

// AC-29
#[cfg(unix)]
#[test]
fn http_method_header_mismatch_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "server/discover"),
        ],
        &modern_tools_list_req(1, "2026-07-28"),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-30
#[cfg(unix)]
#[test]
fn http_name_header_mismatch_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "libra_diff"),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.status, 400);
}

// AC-31
#[cfg(unix)]
#[test]
fn http_name_header_mismatch_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "libra_diff"),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-32
#[cfg(unix)]
#[test]
fn http_encoded_name_header_executes_tool() {
    let repo = init_repo();
    let cli_out = run_libra(repo.path(), &["--json", "status"]);
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).expect("cli status json");

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let encoded = format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode("libra_status")
    );
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", &encoded),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.status, 200);
    let body = resp.json();
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(
        body["result"]["structuredContent"]["status"],
        cli_json["data"]
    );
}

// AC-33
#[cfg(unix)]
#[test]
fn http_malformed_encoded_name_header_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "=?base64?!!!invalid-base64!!!?="),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.status, 400);
}

// AC-34
#[cfg(unix)]
#[test]
fn http_malformed_encoded_name_header_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "=?base64?!!!invalid-base64!!!?="),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-35
#[cfg(unix)]
#[test]
fn http_unsupported_modern_version_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2099-01-01"),
            ("Mcp-Method", "tools/list"),
        ],
        &modern_tools_list_req(1, "2099-01-01"),
    );
    assert_eq!(resp.status, 400);
}

// AC-36
#[cfg(unix)]
#[test]
fn http_unsupported_version_is_32022() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2099-01-01"),
            ("Mcp-Method", "tools/list"),
        ],
        &modern_tools_list_req(1, "2099-01-01"),
    );
    assert_eq!(resp.json()["error"]["code"], -32022);
}

// AC-37
#[cfg(unix)]
#[test]
fn http_unsupported_version_lists_supported() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let discover = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "server/discover"),
        ],
        &discover_req(1, "2026-07-28"),
    );
    let supported = &discover.json()["result"]["supportedVersions"];
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2099-01-01"),
            ("Mcp-Method", "tools/list"),
        ],
        &modern_tools_list_req(2, "2099-01-01"),
    );
    assert_eq!(&resp.json()["error"]["data"]["supported"], supported);
}

// AC-38
#[cfg(unix)]
#[test]
fn http_unsupported_version_echoes_requested() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2099-01-01"),
            ("Mcp-Method", "tools/list"),
        ],
        &modern_tools_list_req(1, "2099-01-01"),
    );
    assert_eq!(resp.json()["error"]["data"]["requested"], "2099-01-01");
}

// AC-39
#[cfg(unix)]
#[test]
fn http_modern_missing_version_header_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[("Mcp-Method", "tools/list")],
        &modern_tools_list_req(1, "2026-07-28"),
    );
    assert_eq!(resp.status, 400);
}

// AC-40
#[cfg(unix)]
#[test]
fn http_modern_missing_version_header_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[("Mcp-Method", "tools/list")],
        &modern_tools_list_req(1, "2026-07-28"),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-41
#[test]
fn discover_then_initialize_falls_back_to_legacy() {
    let repo = init_repo();
    let frames = run_stdio(
        repo.path(),
        &[
            discover_req(1, "2026-07-28"),
            legacy_initialize_req(2, "2025-11-25"),
        ],
    );
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1]["result"]["protocolVersion"], "2025-11-25");
}

// AC-42
#[cfg(unix)]
#[test]
fn http_missing_method_header_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[("MCP-Protocol-Version", "2026-07-28")],
        &modern_tools_list_req(1, "2026-07-28"),
    );
    assert_eq!(resp.status, 400);
}

// AC-43
#[cfg(unix)]
#[test]
fn http_missing_method_header_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[("MCP-Protocol-Version", "2026-07-28")],
        &modern_tools_list_req(1, "2026-07-28"),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-44
#[cfg(unix)]
#[test]
fn http_missing_name_header_is_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.status, 400);
}

// AC-45
#[cfg(unix)]
#[test]
fn http_missing_name_header_is_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
        ],
        &modern_tool_call_req(1, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

// AC-46
#[cfg(unix)]
#[test]
fn http_modern_initialize_is_404() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "initialize"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    assert_eq!(resp.status, 404);
}

// AC-47
#[cfg(unix)]
#[test]
fn http_modern_initialize_is_method_not_found() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "initialize"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    assert_eq!(resp.json()["error"]["code"], -32601);
}

// AC-48
#[cfg(unix)]
#[test]
fn http_modern_initialize_missing_header_400() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    assert_eq!(resp.status, 400);
}

// AC-49
#[cfg(unix)]
#[test]
fn http_modern_initialize_missing_header_32020() {
    let repo = init_repo();
    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let resp = post_http(
        srv.addr,
        &srv.token(),
        &[],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "_meta": modern_meta("2026-07-28") }
        }),
    );
    assert_eq!(resp.json()["error"]["code"], -32020);
}

#[cfg(all(unix, feature = "storage-redb"))]
#[test]
fn redb_modern_dual_era_parity() {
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
    fs::write(repo.path().join("a.txt"), "redb\n").expect("write a");
    run_libra(repo.path(), &["add", ".libraignore", "a.txt"]);
    run_libra(repo.path(), &["commit", "-m", "redb initial"]);

    let tok_dir = tempfile::tempdir().expect("tok dir");
    let tok = tok_dir.path().join("redb-modern-token");
    let srv = HttpServer::spawn(repo.path(), &tok);
    let token = srv.token();

    let discover = post_http(
        srv.addr,
        &token,
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "server/discover"),
        ],
        &discover_req(1, "2026-07-28"),
    );
    assert_eq!(discover.status, 200);
    assert_eq!(discover.json()["result"]["resultType"], "complete");

    let modern_status = post_http(
        srv.addr,
        &token,
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "libra_status"),
        ],
        &modern_tool_call_req(2, "2026-07-28", "libra_status", json!({})),
    );
    assert_eq!(modern_status.status, 200);
    let legacy_status = post_http(
        srv.addr,
        &token,
        &[("MCP-Protocol-Version", "2025-11-25")],
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "libra_status", "arguments": {}}
        }),
    );
    assert_eq!(legacy_status.status, 200);
    assert_eq!(
        modern_status.json()["result"]["structuredContent"],
        legacy_status.json()["result"]["structuredContent"]
    );
}
