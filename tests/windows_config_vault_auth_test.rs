//! Windows config/vault isolation, `--replace-all` vault encryption, IPv6
//! auth scopes, and push/clone credential redaction (ends #1131, #1133, #1146).
//!
//! **Layer:** L1 - deterministic, loopback-only, headless-safe.

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use tempfile::TempDir;

struct IsolatedEnv {
    root: TempDir,
    home: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
}

impl IsolatedEnv {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create test tempdir");
        let home = root.path().join("home");
        let global_db = root.path().join("isolated-global").join("config.db");
        let system_db = root.path().join("isolated-system").join("config.db");
        fs::create_dir_all(&home).expect("create isolated home");
        fs::create_dir_all(
            global_db
                .parent()
                .expect("global db override must have a parent"),
        )
        .expect("create isolated global config directory");
        fs::create_dir_all(
            system_db
                .parent()
                .expect("system db override must have a parent"),
        )
        .expect("create isolated system config directory");
        Self {
            root,
            home,
            global_db,
            system_db,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        // `CARGO_BIN_EXE_libra` points at the shared top-level
        // `target/debug/libra.exe`, which concurrent builds sharing one
        // CARGO_TARGET_DIR can leave holding a sibling worktree's artifact. An
        // explicit override lets this target run against a preserved copy of
        // this worktree's binary; CI leaves the variable unset.
        let libra_bin = std::env::var_os("LIBRA_TEST_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_libra")));
        let mut command = Command::new(libra_bin);
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("LIBRA_NO_AUTO_MAINTENANCE", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("LIBRA_TEST_HOME")
            .env_remove("RUST_LOG");
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args)
            .output()
            .unwrap_or_else(|error| panic!("failed to run libra {args:?}: {error}"))
    }

    fn run_ok(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "libra {args:?} failed with {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn run_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(cwd, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("failed to spawn libra {args:?}: {error}"));
        {
            let mut child_stdin = child.stdin.take().expect("child stdin is piped");
            child_stdin
                .write_all(stdin.as_bytes())
                .expect("write child stdin");
        }
        child
            .wait_with_output()
            .unwrap_or_else(|error| panic!("failed to wait for libra {args:?}: {error}"))
    }
}

fn combined_output(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_no_secrets(output: &Output, forbidden: &[&str], context: &str) {
    let combined = combined_output(output);
    for (index, marker) in forbidden.iter().copied().enumerate() {
        let leaked = combined.contains(marker);
        assert!(
            !leaked,
            "{context}: combined output unexpectedly contained forbidden marker #{index}"
        );
    }
}

fn pkt_line_bytes(payload: &[u8]) -> Vec<u8> {
    let length = payload.len() + 4;
    let mut out = format!("{length:04x}").into_bytes();
    out.extend_from_slice(payload);
    out
}

fn pkt_line(text: &str) -> Vec<u8> {
    pkt_line_bytes(text.as_bytes())
}

struct MockResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl MockResponse {
    fn ok(content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type,
            body,
        }
    }

    fn not_found() -> Self {
        Self {
            status: 404,
            content_type: "text/plain",
            body: b"not found".to_vec(),
        }
    }
}

struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &[u8]) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
        listener
            .set_nonblocking(true)
            .expect("set mock listener nonblocking");
        let port = listener
            .local_addr()
            .expect("mock listener local addr")
            .port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Some((head, body)) = read_http_request(&mut stream) else {
                            continue;
                        };
                        let request_line = head.lines().next().unwrap_or("");
                        let response = handler(request_line, &body);
                        let reason = match response.status {
                            200 => "OK",
                            404 => "Not Found",
                            _ => "Response",
                        };
                        let mut raw = format!(
                            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response.status,
                            response.content_type,
                            response.body.len()
                        )
                        .into_bytes();
                        raw.extend_from_slice(&response.body);
                        let _ = stream.write_all(&raw);
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut header_end = None;
    let mut content_length = 0usize;
    loop {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
        if header_end.is_none()
            && let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n")
        {
            let end = position + 4;
            header_end = Some(end);
            let headers = String::from_utf8_lossy(&raw[..position]);
            for line in headers.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && raw.len() >= end + content_length
        {
            break;
        }
    }
    let end = header_end?;
    let body_end = (end + content_length).min(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    Some((head, raw[end..body_end].to_vec()))
}

fn init_repo_with_commit(env: &IsolatedEnv, repo: &Path) -> String {
    fs::create_dir_all(repo).expect("create repo dir");
    env.run_ok(
        repo,
        &["init", "--initial-branch", "main", "--vault", "false"],
    );
    env.run_ok(repo, &["config", "user.name", "Test User"]);
    env.run_ok(repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("hello.txt"), "hello\n").expect("write tracked file");
    env.run_ok(repo, &["add", "hello.txt"]);
    env.run_ok(repo, &["commit", "-m", "initial", "--no-verify"]);
    String::from_utf8_lossy(&env.run_ok(repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string()
}

#[test]
fn config_vault_and_ipv6_auth_are_isolated_and_encrypted() {
    let env = IsolatedEnv::new();
    let repo = env.root.path().join("vault-repo");
    fs::create_dir_all(&repo).expect("create repo dir");

    // Default `libra init` includes vault setup. The repository unseal key
    // must land under the isolated HOME, never the current user's profile.
    env.run_ok(&repo, &["init", "--initial-branch", "main"]);
    let vault_keys = env.home.join(".libra").join("vault-keys");
    let key_count = fs::read_dir(&vault_keys)
        .expect("isolated HOME must contain the repository vault-keys directory")
        .count();
    assert_eq!(key_count, 1, "init must write exactly one repo unseal key");
    assert!(
        !env.home.join(".libra").join("vault-unseal-key").exists(),
        "global legacy key must not be written into the isolated profile home"
    );

    // `--replace-all` must preserve encryption so reveal returns plaintext
    // rather than raw ciphertext hex.
    env.run_ok(
        &repo,
        &[
            "config",
            "--replace-all",
            "vault.env.API_KEY",
            "my-secret-value",
        ],
    );
    let masked = env.run_ok(&repo, &["config", "get", "vault.env.API_KEY"]);
    let masked_text = String::from_utf8_lossy(&masked.stdout);
    assert_eq!(masked_text.trim(), "<REDACTED>");
    assert!(!masked_text.contains("my-secret-value"));
    let revealed = env.run_ok(&repo, &["config", "get", "--reveal", "vault.env.API_KEY"]);
    assert_eq!(
        String::from_utf8_lossy(&revealed.stdout).trim(),
        "my-secret-value",
        "--replace-all must store encrypted=true and reveal the plaintext"
    );

    // Explicit LIBRA_CONFIG_GLOBAL_DB colocates the global unseal key and
    // disables the legacy ~/.libra/vault-unseal-key fallback.
    env.run_ok(
        &repo,
        &[
            "config",
            "--global",
            "--replace-all",
            "vault.env.GLOBAL_API_KEY",
            "global-secret-value",
        ],
    );
    let colocated_key = env
        .global_db
        .parent()
        .expect("global db override has a parent")
        .join("vault-unseal-key");
    assert!(
        colocated_key.is_file(),
        "global vault-unseal-key must be colocated with LIBRA_CONFIG_GLOBAL_DB at {}",
        colocated_key.display()
    );
    assert!(
        !env.home.join(".libra").join("vault-unseal-key").exists(),
        "the explicit global DB override must not create a profile legacy key"
    );
    let global_revealed = env.run_ok(
        &repo,
        &[
            "config",
            "get",
            "--global",
            "--reveal",
            "vault.env.GLOBAL_API_KEY",
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&global_revealed.stdout).trim(),
        "global-secret-value"
    );

    // IPv6 loopback auth must be accepted and round-trip across login/status/logout.
    let login = env.run_with_stdin(
        &repo,
        &[
            "auth",
            "login",
            "--host",
            "http://[::1]:8080",
            "--with-token",
        ],
        "ipv6-secret-token\n",
    );
    assert!(
        login.status.success(),
        "IPv6 loopback auth login failed:\n{}",
        combined_output(&login)
    );
    let login_text = combined_output(&login);
    assert!(login_text.contains("[::1]:8080"), "{login_text}");
    assert!(!login_text.contains("ipv6-secret-token"));

    let status = env.run_ok(&repo, &["auth", "status", "--host", "http://[::1]:8080"]);
    let status_text = combined_output(&status);
    assert!(status_text.contains("valid"), "{status_text}");
    assert!(!status_text.contains("ipv6-secret-token"));

    let all_status = env.run_ok(&repo, &["auth", "status"]);
    assert!(combined_output(&all_status).contains("[::1]:8080"));

    env.run_ok(&repo, &["auth", "logout", "--host", "http://[::1]:8080"]);
    let removed = env.run(&repo, &["auth", "status", "--host", "http://[::1]:8080"]);
    assert_eq!(
        removed.status.code(),
        Some(1),
        "logout must remove the IPv6 scope so status exits 1"
    );
}

#[test]
fn push_outputs_and_errors_redact_remote_credentials() {
    let env = IsolatedEnv::new();
    let repo = env.root.path().join("push-repo");
    init_repo_with_commit(&env, &repo);

    let zero_oid = "0".repeat(40);
    let mut advertisement = pkt_line("# service=git-receive-pack\n");
    advertisement.extend_from_slice(b"0000");
    advertisement.extend_from_slice(&pkt_line(&format!(
        "{zero_oid} capabilities^{{}}\0report-status\n"
    )));
    advertisement.extend_from_slice(b"0000");
    let mut report = pkt_line("unpack ok\n");
    report.extend_from_slice(&pkt_line("ok refs/heads/main\n"));
    report.extend_from_slice(b"0000");

    let server = MockServer::start(move |request_line, _body| {
        if request_line.starts_with("GET ") && request_line.contains("info/refs") {
            MockResponse::ok(
                "application/x-git-receive-pack-advertisement",
                advertisement.clone(),
            )
        } else if request_line.starts_with("POST ") && request_line.contains("git-receive-pack") {
            MockResponse::ok("application/x-git-receive-pack-result", report.clone())
        } else {
            MockResponse::not_found()
        }
    });

    let secret_url = format!(
        "http://push-user:secret_tok@127.0.0.1:{}/repo.git",
        server.port
    );
    let redacted_url = format!("http://127.0.0.1:{}/repo.git", server.port);
    env.run_ok(&repo, &["remote", "add", "origin", &secret_url]);

    let text = env.run_ok(&repo, &["push", "origin", "main"]);
    assert_no_secrets(&text, &["secret_tok", "push-user"], "text push");
    let text_stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        text_stdout.contains(&format!("To {redacted_url}")),
        "text push must print a redacted To line:\n{text_stdout}"
    );

    let porcelain = env.run_ok(&repo, &["push", "--porcelain", "origin", "main"]);
    assert_no_secrets(&porcelain, &["secret_tok", "push-user"], "porcelain push");
    let porcelain_stdout = String::from_utf8_lossy(&porcelain.stdout);
    assert!(
        porcelain_stdout.contains(&format!("To {redacted_url}")),
        "porcelain push must print a redacted To line:\n{porcelain_stdout}"
    );

    let json = env.run_ok(&repo, &["--json", "push", "origin", "main"]);
    assert_no_secrets(&json, &["secret_tok", "push-user"], "json push");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("parse push --json output");
    assert_eq!(parsed["data"]["url"].as_str(), Some(redacted_url.as_str()));
    assert_eq!(parsed["data"]["remote"].as_str(), Some("origin"));

    // Unsupported remote URL (PushError::InvalidRemoteUrl).
    let bad_url =
        "ftp://leak-user:leak-secret@example.invalid/repo.git?access_token=leak-query-secret";
    env.run_ok(&repo, &["remote", "add", "badurl", bad_url]);
    let bad = env.run(&repo, &["push", "badurl", "main"]);
    assert!(!bad.status.success());
    assert_no_secrets(
        &bad,
        &["leak-user", "leak-secret", "leak-query-secret"],
        "invalid remote push error",
    );

    // Discovery failure against a closed loopback port (PushError::DiscoveryFailed).
    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("reserve closed port");
    let closed_port = closed_listener
        .local_addr()
        .expect("closed port local addr")
        .port();
    drop(closed_listener);
    let closed_url = format!(
        "http://net-user:net-secret@127.0.0.1:{closed_port}/repo.git?access_token=net-query-secret"
    );
    env.run_ok(&repo, &["remote", "add", "closed", &closed_url]);
    let network_error = env.run(&repo, &["push", "closed", "main"]);
    assert!(!network_error.status.success());
    assert_no_secrets(
        &network_error,
        &["net-user", "net-secret", "net-query-secret"],
        "discovery push error",
    );
    let json_error = env.run(&repo, &["--json", "push", "closed", "main"]);
    assert!(!json_error.status.success());
    assert_no_secrets(
        &json_error,
        &["net-user", "net-secret", "net-query-secret"],
        "json discovery push error",
    );
}

fn generate_pack(env: &IsolatedEnv, source: &Path) -> (String, Vec<u8>) {
    let head_oid = String::from_utf8_lossy(&env.run_ok(source, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let rev_list = env
        .run_ok(source, &["rev-list", "--objects", "HEAD"])
        .stdout;
    let mut child = env
        .command(source, &["pack-objects", "--stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pack-objects");
    {
        let mut stdin = child.stdin.take().expect("pack-objects stdin is piped");
        stdin
            .write_all(&rev_list)
            .expect("write rev-list to pack-objects");
    }
    let output = child
        .wait_with_output()
        .expect("wait for pack-objects output");
    assert!(
        output.status.success(),
        "pack-objects failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.starts_with(b"PACK"),
        "pack-objects stdout did not start with PACK magic"
    );
    (head_oid, output.stdout)
}

#[test]
fn clone_reflog_and_outputs_redact_remote_credentials() {
    let env = IsolatedEnv::new();
    let source = env.root.path().join("clone-source");
    let (head_oid, pack_bytes) = {
        init_repo_with_commit(&env, &source);
        generate_pack(&env, &source)
    };

    let mut advertisement = pkt_line("# service=git-upload-pack\n");
    advertisement.extend_from_slice(b"0000");
    advertisement.extend_from_slice(&pkt_line(&format!(
        "{head_oid} HEAD\0multi_ack_detailed side-band-64k ofs-delta symref=HEAD:refs/heads/main\n"
    )));
    advertisement.extend_from_slice(&pkt_line(&format!("{head_oid} refs/heads/main\n")));
    advertisement.extend_from_slice(b"0000");

    let mut upload_response = pkt_line("NAK\n");
    for chunk in pack_bytes.chunks(60_000) {
        let mut sideband = Vec::with_capacity(chunk.len() + 1);
        sideband.push(1);
        sideband.extend_from_slice(chunk);
        upload_response.extend_from_slice(&pkt_line_bytes(&sideband));
    }
    upload_response.extend_from_slice(b"0000");

    let server = MockServer::start(move |request_line, _body| {
        if request_line.starts_with("GET ") && request_line.contains("info/refs") {
            MockResponse::ok(
                "application/x-git-upload-pack-advertisement",
                advertisement.clone(),
            )
        } else if request_line.starts_with("POST ") && request_line.contains("git-upload-pack") {
            MockResponse::ok(
                "application/x-git-upload-pack-result",
                upload_response.clone(),
            )
        } else {
            MockResponse::not_found()
        }
    });

    let secret_url = format!(
        "http://clone-user:secret_tok@127.0.0.1:{}/repo.git?access_token=clone-query-secret",
        server.port
    );
    let redacted_url = format!(
        "http://127.0.0.1:{}/repo.git?access_token=<REDACTED>",
        server.port
    );
    let secrets = ["clone-user", "secret_tok", "clone-query-secret"];

    // Human clone output and durable reflog must both redact credentials.
    let dest = env.root.path().join("clone-dest");
    let clone = env.run_ok(
        env.root.path(),
        &["clone", &secret_url, dest.to_str().expect("utf-8 dest")],
    );
    assert_no_secrets(&clone, &secrets, "human clone output");
    assert!(
        combined_output(&clone).contains(&redacted_url),
        "human clone output must show the redacted URL:\n{}",
        combined_output(&clone)
    );
    assert_eq!(
        fs::read_to_string(dest.join("hello.txt")).expect("read cloned hello.txt"),
        "hello\n"
    );

    let reflog = env.run_ok(&dest, &["reflog"]);
    assert_no_secrets(&reflog, &secrets, "text reflog");
    let reflog_text = combined_output(&reflog);
    assert!(
        reflog_text.contains("from "),
        "expected clone reflog action:\n{reflog_text}"
    );
    assert!(
        reflog_text.contains(&redacted_url),
        "reflog must store the redacted clone URL:\n{reflog_text}"
    );
    let reflog_json = env.run_ok(&dest, &["--json", "reflog"]);
    assert_no_secrets(&reflog_json, &secrets, "json reflog");
    assert!(combined_output(&reflog_json).contains(&redacted_url));

    // JSON clone output (CloneOutput.remote_url) must redact too.
    let json_dest = env.root.path().join("clone-dest-json");
    let clone_json = env.run_ok(
        env.root.path(),
        &[
            "--json",
            "clone",
            &secret_url,
            json_dest.to_str().expect("utf-8 json dest"),
        ],
    );
    assert_no_secrets(&clone_json, &secrets, "json clone output");
    let parsed: serde_json::Value =
        serde_json::from_slice(&clone_json.stdout).expect("parse clone --json output");
    assert_eq!(
        parsed["data"]["remote_url"].as_str(),
        Some(redacted_url.as_str())
    );
    assert_eq!(
        fs::read_to_string(json_dest.join("hello.txt")).expect("read json clone hello.txt"),
        "hello\n"
    );
}
