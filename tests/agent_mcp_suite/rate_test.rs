//! Transport-agnostic MCP `tools/call` rate limiting (plan-20261019 MC-21).

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::Value;

fn isolated_command(args: &[&str], cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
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

fn init_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let output = isolated_command(&["init"], repo.path())
        .output()
        .expect("run init");
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    repo
}

fn spawn_mcp(cwd: &Path) -> Child {
    isolated_command(&["agent", "mcp", "--stdio"], cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra agent mcp")
}

fn initialize_lines() -> &'static str {
    concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n"
    )
}

fn echo_call(id: i64) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"libra_test_echo","arguments":{{"text":"ok"}}}}}}"#
    )
}

fn is_rate_limited(frame: &Value) -> bool {
    frame["result"]["isError"] == true
        && frame["result"]["structuredContent"]["stable_code"] == "LBR-AGENT-029"
}

fn is_success(frame: &Value) -> bool {
    frame.get("result").is_some() && frame["result"]["isError"] == false
}

fn run_burst(count: usize) -> Vec<Value> {
    let repo = init_repo();
    let mut child = spawn_mcp(repo.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let mut body = String::from(initialize_lines());
    for i in 0..count {
        body.push_str(&echo_call(100 + i as i64));
        body.push('\n');
    }
    stdin.write_all(body.as_bytes()).expect("write burst");
    stdin.flush().expect("flush");
    drop(stdin);
    let output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout utf-8");
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("json frame"))
        .filter(|frame| frame["id"].as_i64().is_some_and(|id| id >= 100))
        .collect()
}

struct SustainedOutcome {
    total_success: usize,
    rate_limited_per_second: [usize; 5],
}

fn run_sustained_load() -> SustainedOutcome {
    let repo = init_repo();
    let mut child = spawn_mcp(repo.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");

    let (tx, rx) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(Ok(line)) = lines.next() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });

    stdin
        .write_all(initialize_lines().as_bytes())
        .expect("write init");
    stdin.flush().expect("flush init");
    let init_resp = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("init response");
    assert_eq!(init_resp["id"], 1);

    let start = Instant::now();
    for sec in 0..5usize {
        for tick in 0..50usize {
            let target = start + Duration::from_millis((sec * 1000 + tick * 20) as u64);
            if let Some(wait) = target.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let id = ((sec + 1) * 100 + tick) as i64;
            writeln!(stdin, "{}", echo_call(id)).expect("write call");
            stdin.flush().expect("flush call");
        }
    }
    drop(stdin);

    reader.join().expect("reader thread");
    let output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut total_success = 0usize;
    let mut rate_limited_per_second = [0usize; 5];
    let mut total_calls = 0usize;
    while let Ok(frame) = rx.try_recv() {
        let Some(id) = frame["id"].as_i64() else {
            continue;
        };
        if id < 100 {
            continue;
        }
        total_calls += 1;
        let sec_idx = ((id / 100) - 1) as usize;
        if is_success(&frame) {
            total_success += 1;
        } else if is_rate_limited(&frame) && sec_idx < 5 {
            rate_limited_per_second[sec_idx] += 1;
        }
    }
    assert_eq!(
        total_calls, 250,
        "expected all 250 sustained tool call responses"
    );
    SustainedOutcome {
        total_success,
        rate_limited_per_second,
    }
}

/// Exhaust the bucket interactively and send `followup` immediately after an
/// observed `LBR-AGENT-029` response, returning `(followup_response, saw_limited)`.
fn run_after_exhaustion(followup: &str, followup_id: i64) -> (Value, bool) {
    let repo = init_repo();
    let mut child = spawn_mcp(repo.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");

    let (tx, rx) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(Ok(line)) = lines.next() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });

    stdin
        .write_all(initialize_lines().as_bytes())
        .expect("write init");
    stdin.flush().expect("flush init");
    let init_resp = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("init response");
    assert_eq!(init_resp["id"], 1);

    // Send 35 echo calls in one burst to exhaust the 20-token bucket.
    let mut burst = String::new();
    for i in 0..35i64 {
        burst.push_str(&echo_call(100 + i));
        burst.push('\n');
    }
    // Follow immediately with the exempt method before the bucket can refill.
    burst.push_str(followup);
    burst.push('\n');
    stdin.write_all(burst.as_bytes()).expect("write burst");
    stdin.flush().expect("flush");
    drop(stdin);

    reader.join().expect("reader thread");
    let output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut saw_limited = false;
    let mut followup_resp = None;
    while let Ok(frame) = rx.try_recv() {
        if frame["id"] == followup_id {
            followup_resp = Some(frame);
        } else if is_rate_limited(&frame) {
            saw_limited = true;
        }
    }
    (followup_resp.expect("followup response"), saw_limited)
}

#[test]
fn burst_beyond_bucket_is_limited() {
    let responses = run_burst(40);
    assert_eq!(responses.len(), 40);
    let limited = responses.iter().filter(|f| is_rate_limited(f)).count();
    assert!(
        limited >= 10,
        "expected >= 10 LBR-AGENT-029 responses in 40-call burst, got {limited}"
    );
}

#[test]
fn rate_limited_is_retryable() {
    let responses = run_burst(40);
    let limited: Vec<&Value> = responses.iter().filter(|f| is_rate_limited(f)).collect();
    assert!(
        limited.len() >= 10,
        "expected >= 10 LBR-AGENT-029 responses, got {}",
        limited.len()
    );
    for frame in limited {
        assert_eq!(
            frame["result"]["structuredContent"]["retryable"], true,
            "LBR-AGENT-029 must set retryable=true: {frame}"
        );
    }
}

#[test]
fn burst_success_bounded() {
    let responses = run_burst(40);
    assert_eq!(responses.len(), 40);
    let succeeded = responses.iter().filter(|f| is_success(f)).count();
    assert!(
        succeeded <= 30,
        "expected <= 30 successes in 40-call burst, got {succeeded}"
    );
}

#[test]
fn sustained_success_bounded() {
    let outcome = run_sustained_load();
    assert!(
        outcome.total_success <= 80,
        "expected <= 80 successes over 5s at 50 calls/s, got {}",
        outcome.total_success
    );
}

#[test]
fn sustained_limit_applies_every_second() {
    let outcome = run_sustained_load();
    let limited_seconds = outcome.rate_limited_per_second[1..5]
        .iter()
        .filter(|&&count| count > 0)
        .count();
    assert_eq!(
        limited_seconds, 4,
        "expected LBR-AGENT-029 in every second 2..=5, per-second counts: {:?}",
        outcome.rate_limited_per_second
    );
}

#[test]
fn rate_limit_recovers() {
    let repo = init_repo();
    let mut child = spawn_mcp(repo.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");

    let (tx, rx) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(Ok(line)) = lines.next() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });

    stdin
        .write_all(initialize_lines().as_bytes())
        .expect("write init");
    stdin.flush().expect("flush init");
    let init_resp = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("init response");
    assert_eq!(init_resp["id"], 1);

    // Exhaust the bucket with 35 calls.
    let mut burst = String::new();
    for i in 0..35i64 {
        burst.push_str(&echo_call(100 + i));
        burst.push('\n');
    }
    stdin.write_all(burst.as_bytes()).expect("write burst");
    stdin.flush().expect("flush");

    let mut saw_limited = false;
    for _ in 0..35 {
        let frame = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("burst response");
        if is_rate_limited(&frame) {
            saw_limited = true;
        }
    }
    assert!(saw_limited, "bucket must be exhausted before recovery test");

    // Wait 3 seconds for bucket refill.
    std::thread::sleep(Duration::from_secs(3));
    writeln!(stdin, "{}", echo_call(999)).expect("write recovery call");
    stdin.flush().expect("flush recovery");
    let recovered = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("recovery response");
    assert_eq!(recovered["id"], 999);
    assert!(
        is_success(&recovered),
        "expected tools/call to succeed after 3s idle: {recovered}"
    );

    drop(stdin);
    reader.join().expect("reader thread");
    let output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn tools_list_not_rate_limited() {
    let (resp, saw_limited) =
        run_after_exhaustion(r#"{"jsonrpc":"2.0","id":900,"method":"tools/list"}"#, 900);
    assert!(saw_limited, "bucket must be exhausted during test");
    assert!(
        resp.get("error").is_none(),
        "tools/list must not error when bucket is empty: {resp}"
    );
    assert!(
        resp["result"].is_object(),
        "tools/list must return a result object: {resp}"
    );
    assert!(
        resp["result"]["tools"].is_array(),
        "tools/list result must contain tools array: {resp}"
    );
}

#[test]
fn ping_not_rate_limited() {
    let (resp, saw_limited) =
        run_after_exhaustion(r#"{"jsonrpc":"2.0","id":901,"method":"ping"}"#, 901);
    assert!(saw_limited, "bucket must be exhausted during test");
    assert!(
        resp.get("error").is_none(),
        "ping must not error when bucket is empty: {resp}"
    );
    assert_eq!(resp["result"], serde_json::json!({}));
}
