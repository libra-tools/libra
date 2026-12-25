//! Integration coverage for `libra agent push`.
//!
//! The external-agent capture plan reserves `refs/libra/traces` for
//! transport. This test keeps the wrapper pinned to that private destination
//! instead of accidentally publishing `traces` as a normal branch.

#[cfg(all(unix, feature = "storage-sqlite"))]
use std::sync::Arc;
#[cfg(unix)]
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[cfg(all(unix, feature = "storage-sqlite"))]
use libra::internal::ai::{
    history::{
        CheckpointCommitParams, CheckpointScope, HistoryManager, TracesInflightMarker,
        clear_traces_inflight_marker_if_generation, write_traces_inflight_marker,
    },
    observed_agents::Redactor,
};
#[cfg(unix)]
use libra::{
    internal::branch::{Branch as InternalBranch, TRACES_BRANCH},
    utils::{client_storage::ClientStorage, test::ChangeDirGuard},
};
#[cfg(all(unix, feature = "storage-sqlite"))]
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement, Value};
#[cfg(unix)]
use serial_test::serial;

#[cfg(unix)]
fn libra_command(cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("USERPROFILE", &home);
    cmd
}

#[cfg(unix)]
fn create_fake_ssh_script(root: &Path) -> PathBuf {
    let script_path = root.join("fake_ssh.sh");
    let script = r#"#!/bin/sh
set -eu

remote_cmd=""
for arg in "$@"; do
  remote_cmd="$arg"
done

if [ -z "$remote_cmd" ]; then
  echo "missing remote command" >&2
  exit 2
fi

exec sh -c "$remote_cmd"
"#;
    fs::write(&script_path, script).expect("failed to write fake ssh script");

    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(&script_path)
        .expect("failed to stat fake ssh script")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("failed to chmod fake ssh script");

    script_path
}

/// Init a repo with identity + one commit; returns HEAD. Does NOT touch
/// the traces branch — callers decide what the traces chain looks like.
#[cfg(unix)]
fn init_repo_base(local_dir: &Path) -> String {
    fs::create_dir_all(local_dir).expect("failed to create local repo dir");

    let init_out = libra_command(local_dir)
        .args(["init"])
        .output()
        .expect("failed to init local libra repo");
    assert!(
        init_out.status.success(),
        "local init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    for (key, value) in [
        ("user.name", "Agent Push Test"),
        ("user.email", "agent-push@example.com"),
    ] {
        let config_out = libra_command(local_dir)
            .args(["config", key, value])
            .output()
            .expect("failed to configure identity");
        assert!(
            config_out.status.success(),
            "config {key} failed: {}",
            String::from_utf8_lossy(&config_out.stderr)
        );
    }

    fs::write(local_dir.join("tracked.txt"), "agent traces source\n")
        .expect("failed to write tracked file");
    let add_out = libra_command(local_dir)
        .args(["add", "tracked.txt"])
        .output()
        .expect("failed to add tracked file");
    assert!(
        add_out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );

    let commit_out = libra_command(local_dir)
        .args(["commit", "-m", "base"])
        .output()
        .expect("failed to commit");
    assert!(
        commit_out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );

    let head_out = libra_command(local_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("failed to read HEAD");
    assert!(
        head_out.status.success(),
        "rev-parse HEAD failed: {}",
        String::from_utf8_lossy(&head_out.stderr)
    );
    String::from_utf8(head_out.stdout)
        .expect("HEAD hash not utf8")
        .trim()
        .to_string()
}

#[cfg(unix)]
fn init_repo_with_agent_traces_tip(local_dir: &Path) -> String {
    let head = init_repo_base(local_dir);

    let _guard = ChangeDirGuard::new(local_dir);
    let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    runtime
        .block_on(InternalBranch::update_branch(TRACES_BRANCH, &head, None))
        .expect("failed to point traces branch at HEAD");

    head
}

#[cfg(all(unix, feature = "storage-sqlite"))]
async fn connect_repo_db(repo: &Path) -> DatabaseConnection {
    let db_path = repo.join(".libra").join("libra.db");
    let mut opts = ConnectOptions::new(format!("sqlite://{}", db_path.display()));
    opts.sqlx_logging(false)
        .connect_timeout(Duration::from_secs(5));
    Database::connect(opts)
        .await
        .expect("connect repository database")
}

#[cfg(all(unix, feature = "storage-sqlite"))]
async fn seed_stopped_session(conn: &DatabaseConnection, session_id: &str) {
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, stopped_at
         ) VALUES (?, 'claude_code', ?, 'stopped', '/tmp/libra-agent-push-test',
                   '{}', '{}', 10, 20, 30)",
        vec![
            Value::from(session_id),
            Value::from(format!("provider-{session_id}")),
        ],
    ))
    .await
    .expect("insert agent_session");
}

/// Append a real checkpoint commit on the traces branch and insert its
/// catalog row (same seeding shape as `agent_clean_test`).
#[cfg(all(unix, feature = "storage-sqlite"))]
async fn seed_checkpoint_commit(
    conn: &DatabaseConnection,
    repo: &Path,
    checkpoint_id: &str,
    session_id: &str,
    scope: CheckpointScope,
    created_at: i64,
) -> String {
    let transcript = format!("transcript for {checkpoint_id}");
    seed_checkpoint_body(
        conn,
        repo,
        checkpoint_id,
        session_id,
        scope,
        created_at,
        transcript.as_bytes(),
    )
    .await
    .commit_hash
    .to_string()
}

#[cfg(all(unix, feature = "storage-sqlite"))]
async fn seed_checkpoint_body(
    conn: &DatabaseConnection,
    repo: &Path,
    checkpoint_id: &str,
    session_id: &str,
    scope: CheckpointScope,
    created_at: i64,
    transcript: &[u8],
) -> libra::internal::ai::history::CheckpointCommit {
    let repo_path = repo.join(".libra");
    let storage = Arc::new(ClientStorage::try_init(repo_path.join("objects")).expect("storage"));
    let history = HistoryManager::new_with_ref(
        storage,
        repo_path.clone(),
        Arc::new(conn.clone()),
        TRACES_BRANCH,
    );
    let redactor = Redactor::new_default();
    let (redacted, _) = redactor.redact(transcript);
    let metadata = serde_json::json!({"schema_version":2,"checkpoint_id":checkpoint_id,"session_id":session_id,"agent_kind":"claude_code","scope":scope.as_str(),"created_at":created_at});
    let (meta_redacted, _) = redactor.redact(metadata.to_string().as_bytes());
    let (events_redacted, _) = redactor.redact(b"{}\n");
    let (report_redacted, _) = redactor.redact(b"{}");
    let marker = TracesInflightMarker::new(
        session_id,
        checkpoint_id,
        chrono::Utc::now().timestamp_millis(),
    );
    write_traces_inflight_marker(conn, &marker)
        .await
        .expect("register seeded checkpoint writer marker");
    let written = history
        .append_checkpoint_commit(CheckpointCommitParams {
            reasoning_artifacts: &[],
            checkpoint_id,
            session_id,
            marker_generation: marker.generation.as_deref().expect("new marker generation"),
            capture_scope: None,
            agent_kind: "claude_code",
            parent_commit: None,
            scope,
            tool_use_id: None,
            metadata_json: &meta_redacted,
            transcript_redacted: &redacted,
            lifecycle_events_jsonl: &events_redacted,
            redaction_report_json: &report_redacted,
            txn_extra: None,
            deadline: None,
        })
        .await
        .expect("append checkpoint commit");

    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, scope, parent_commit, tree_oid,
            metadata_blob_oid, traces_commit, created_at
         ) VALUES (?, ?, ?, NULL, ?, ?, ?, ?)",
        vec![
            Value::from(checkpoint_id),
            Value::from(session_id),
            Value::from(scope.as_str()),
            Value::from(written.tree_oid.to_string()),
            Value::from(written.metadata_blob_oid.to_string()),
            Value::from(written.commit_hash.to_string()),
            Value::from(created_at),
        ],
    ))
    .await
    .expect("insert agent_checkpoint");
    clear_traces_inflight_marker_if_generation(
        conn,
        session_id,
        checkpoint_id,
        &written.marker_generation,
    )
    .await
    .expect("retire seeded checkpoint writer marker");

    // Direct library writes outlive the foreground seed; under heavy SQLite
    // contention the background queue can exhaust its 2s retry budget and
    // retain durable repair markers after draining. Drain boundedly and
    // reconcile synchronously just like top-level CLI preflight before
    // asserting readiness.
    assert!(
        ClientStorage::wait_for_background_tasks_until(
            std::time::Instant::now() + Duration::from_secs(60)
        )
        .await,
        "seeded checkpoint object-index queue did not drain within 60 seconds"
    );
    let db_path = repo_path.join(libra::utils::util::DATABASE);
    let mut reconciled = false;
    for _ in 0..100 {
        let outcome = ClientStorage::repair_pending_object_index_updates(&db_path)
            .await
            .expect("reconcile seeded checkpoint object-index repair markers");
        if !outcome.remaining {
            reconciled = true;
            break;
        }
    }
    assert!(
        reconciled,
        "seeded checkpoint object-index repair markers did not reconcile within 100 replay pages"
    );

    wait_for_seeded_object_index(repo)
        .await
        .expect("seeded checkpoint object index must be ready before invoking the CLI");

    written
}

#[cfg(all(unix, feature = "storage-sqlite"))]
fn snapshot_command(binary: &Path, cwd: &Path, home: &Path) -> Command {
    fs::create_dir_all(home.join(".config")).unwrap();
    let mut cmd = Command::new(binary);
    cmd.current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra/system-config.db"),
        )
        .env("LIBRA_TEST_HOME", home)
        .env("LIBRA_TEST", "1")
        .env("LIBRA_NO_AUTO_MAINTENANCE", "1")
        .env("LIBRA_TEST_CAPTURE_SPOOL_NO_CONSUMER", "1");
    cmd
}

/// Exercise the installed Claude Code capture interface with an isolated
/// provider directory. A successful hook only acknowledges the spool entry,
/// so wait for the materialized checkpoint and independently export it.
#[cfg(all(unix, feature = "storage-sqlite"))]
fn snapshot_hook(source: &Path, multipart: bool) -> (String, Vec<u8>) {
    use std::{io::Write, process::Stdio};

    use libra::internal::ai::observed_agents::claude_project_slug;
    use serde_json::{Value, json};
    let repo = source.canonicalize().unwrap();
    let home = repo.parent().unwrap().join("provider-home");
    let provider = "lts-claude";
    let project = home
        .join(".claude/projects")
        .join(claude_project_slug(&repo));
    fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{provider}.jsonl"));
    let marker = "Libra hook 真实采集";
    let synthetic = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let line = json!({
        "type":"assistant","uuid":"lts-assistant","sessionId":provider,"cwd":repo,
        "message":{"role":"assistant","content":[{"type":"text","text":format!("{marker} {synthetic}")}]}
    });
    // Keep the browser oracle unchanged. For the deadline run use complete
    // Claude messages, never an oversized synthetic line or a source bypass.
    let mut records = Vec::new();
    if multipart {
        let padding = "x".repeat(4096);
        for index in 0..192 {
            let row = json!({
                "type":"assistant","uuid":format!("lts-{index}"),"sessionId":provider,"cwd":repo,
                "message":{"role":"assistant","content":[{"type":"text","text":format!("{index} {padding}")}]}
            });
            writeln!(records, "{row}").unwrap();
        }
    }
    writeln!(records, "{line}").unwrap();
    fs::write(&transcript, &records).unwrap();
    let invoke = || snapshot_command(Path::new(env!("CARGO_BIN_EXE_libra")), &repo, &home);
    let envelope = json!({"hook_event_name":"SessionEnd","session_id":provider,"cwd":repo,
        "transcript_path":transcript, "last_assistant_message":"finished"});
    let started = std::time::Instant::now();
    let mut hook = invoke()
        .args(["agent", "hooks", "claude-code", "session-end"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(envelope.to_string().as_bytes())
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    loop {
        let _ = invoke().arg("__capture-spool-drain").output().unwrap();
        let list = invoke()
            .args(["--json", "agent", "checkpoint", "list"])
            .output()
            .unwrap();
        assert!(list.status.success());
        let body: Value = serde_json::from_slice(&list.stdout).unwrap();
        if let Some(id) = body["data"]["checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == "claude__lts-claude")
            .and_then(|row| row["checkpoint_id"].as_str())
        {
            let capture_ms = started.elapsed().as_millis();
            let out = invoke()
                .args(["agent", "checkpoint", "export", id])
                .output()
                .unwrap();
            assert!(out.status.success());
            let text = std::str::from_utf8(&out.stdout).unwrap();
            assert!(text.contains(marker) && !text.contains(&synthetic));
            if multipart {
                assert_eq!(text.lines().count(), 193);
            }
            eprintln!(
                "LTS hook capture_ms={capture_ms} source_bytes={} export_bytes={}",
                records.len(),
                out.stdout.len()
            );
            return (id.to_owned(), out.stdout);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "hook did not publish a checkpoint"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// S2 is excluded from S1 cost accounting. Browser-only samples exercise
/// a split UTF-8 scalar at 64 KiB, repeated OIDs, a unique tail and empty data.
#[cfg(all(unix, feature = "storage-sqlite"))]
fn snapshot_secondary(round: usize) -> Vec<u8> {
    match round {
        100 => {
            let mut block = br#"{"text":""#.to_vec();
            block.resize(65_535, b'x');
            block.extend_from_slice("界".as_bytes());
            block.resize(262_140, b'y');
            block.extend_from_slice(b"\"}\r\n");
            let mut fixture = block.repeat(2);
            fixture.extend_from_slice(br#"{"tail":"LTS-FINAL-MARKER"}"#);
            fixture
        }
        101 => Vec::new(),
        _ => format!("{{\"s2\":{round}}}\n").into_bytes(),
    }
}

/// Default run checks the local writer. A live run requires an isolated
/// loopback Mega2 stack and an explicitly supplied test-only token file.
#[cfg(all(unix, feature = "storage-sqlite"))]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn snapshot_roundtrip() {
    use git_internal::{
        hash::{HashKind, set_hash_kind_for_test},
        internal::object::{ObjectTrait, commit::Commit, tree::Tree, types::ObjectType},
    };
    use libra::utils::object::git_object_hash;
    use libra_core::internal::object_format::parse_repo_oid;
    let format = std::env::var("LTS_HASH_KIND").unwrap_or_else(|_| "sha1".into());
    let _hash = set_hash_kind_for_test(match format.as_str() {
        "sha1" => HashKind::Sha1,
        "sha256" => HashKind::Sha256,
        _ => panic!("unsupported test format"),
    });
    // The frozen writer runs as a child against this test's temporary
    // repository only. The child must demonstrate its original single-blob
    // layout before the parent publishes the appended commit.
    if let Ok(expected_tip) = std::env::var("LTS_APPEND_TO_TEST_TIP") {
        let source = std::env::current_dir().unwrap();
        assert!(source.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        assert_eq!(source.file_name().unwrap(), "source");
        assert_eq!(
            fs::read_to_string(source.join(".lts-rollback")).unwrap(),
            expected_tip
        );
        let conn = connect_repo_db(&source).await;
        assert_eq!(
            local_traces_tip(&conn).await.as_deref(),
            Some(expected_tip.as_str())
        );
        let body = b"{\"rollback\":true}\n".repeat(20_000);
        let id = "ad000000-0000-4000-8000-000000000001";
        let appended = seed_checkpoint_body(
            &conn,
            &source,
            id,
            "lts-session",
            CheckpointScope::Committed,
            1_700_001_000,
            &body,
        )
        .await;
        let storage = ClientStorage::try_init(source.join(".libra/objects")).unwrap();
        let mut oid = appended.tree_oid;
        for name in ["checkpoint", &id[..2], &id[2..], "manifest.json"] {
            oid = Tree::from_bytes(&storage.get(&oid).unwrap(), oid)
                .unwrap()
                .tree_items
                .into_iter()
                .find(|entry| entry.name == name)
                .unwrap()
                .id;
        }
        let json: serde_json::Value = serde_json::from_slice(&storage.get(&oid).unwrap()).unwrap();
        assert_eq!(
            json["entries"]["transcript"]["oid"],
            git_object_hash("blob", &body).to_string()
        );
        conn.close().await.unwrap();
        return;
    }
    let remote = std::env::var("LTS_MEGA2_URL").ok();
    let token = std::env::var("LTS_MEGA2_TOKEN_FILE").ok();
    assert_eq!(remote.is_some(), token.is_some());
    let legacy = std::env::var_os("LTS_LEGACY_MULTIPART_DIR").map(PathBuf::from);
    let hook = std::env::var_os("LTS_HOOK_DIR").map(PathBuf::from);
    let multipart = std::env::var_os("LTS_HOOK_MULTIPART").is_some();
    assert!(
        !multipart || hook.is_some(),
        "set LTS_HOOK_DIR for multipart capture"
    );
    let rounds: usize = std::env::var("LTS_ROUNDS")
        .unwrap_or_else(|_| "4".into())
        .parse()
        .unwrap();
    let rounds = if hook.is_some() || legacy.is_some() {
        1
    } else {
        rounds
    };
    assert!((1..=100).contains(&rounds));
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let reader = root.path().join("reader");
    for dir in [&source, &reader] {
        super::init_repo_via_cli_with_format(dir, &format);
        if let Some(url) = &remote {
            url.strip_prefix("http://127.0.0.1:")
                .and_then(|rest| rest.strip_suffix("/project.git"))
                .and_then(|port| port.parse::<u16>().ok())
                .expect("use the isolated loopback fixture");
            assert!(
                libra_command(dir)
                    .args(["remote", "add", "origin", url])
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    let conn = connect_repo_db(&source).await;
    if hook.is_none() {
        seed_stopped_session(&conn, "lts-session").await;
        seed_stopped_session(&conn, "lts-session-two").await;
    }
    let mut bytes = Vec::new();
    let mut manifests = Vec::new();
    let mut scope = None;
    let mut tip = String::new();
    let push = |token: &str| {
        let mut retries = 0;
        loop {
            let out = libra_command(&source)
                .env_remove("LIBRA_MEGA2_TOKEN")
                .args([
                    "--json",
                    "agent",
                    "push",
                    "--mega2",
                    "--target",
                    "/project",
                    "--token-file",
                    token,
                ])
                .output()
                .unwrap();
            if !out.status.success()
                && retries < 3
                && String::from_utf8_lossy(&out.stderr)
                    .contains("query_timeout (HTTP 503); the remote kept its previous tip")
            {
                retries += 1;
                eprintln!("LTS retained-tip timeout, retry {retries}");
                std::thread::sleep(Duration::from_secs(2 * retries));
                continue;
            }
            assert!(
                out.status.success(),
                "push failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            break serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"]
                .clone();
        }
    };
    let mut elapsed = Vec::new();
    let browser = std::env::var_os("LTS_BROWSER_DIR").map(PathBuf::from);
    let output = std::env::var_os("LTS_ORACLE_DIR").map(PathBuf::from);
    assert!(
        [&browser, &output, &hook, &legacy]
            .iter()
            .filter(|dir| dir.is_some())
            .count()
            <= 1
    );
    let oracle_dir = output
        .as_ref()
        .or(browser.as_ref())
        .or(hook.as_ref())
        .or(legacy.as_ref());
    let mut oracle = Vec::new();
    let mut schedule = Vec::new();
    for round in 0..rounds {
        schedule.push((round, false));
        if matches!(round, 19 | 79) {
            schedule.push((round, true));
        }
    }
    if let Some(dir) = oracle_dir {
        assert!(dir.is_absolute() && dir.is_dir());
        assert!(!dir.join("oracle.json").exists());
    }
    if browser.is_some() {
        assert!(remote.is_some());
        schedule.extend([(100, true), (101, true)]);
    }
    for (round, second) in schedule {
        let started = std::time::Instant::now();
        if hook.is_some() {
            let (id, body) = snapshot_hook(&source, multipart);
            bytes = body;
            tip = local_traces_tip(&conn).await.unwrap();
            manifests.push((id, round, false));
        } else {
            if legacy.is_some() {
                // Run this branch in the original 9f6df82 writer. Its hard
                // threshold is exercised directly, outside hook capture.
                let mut line = br#"{"text":""#.to_vec();
                line.resize(1021, b'x');
                line.extend_from_slice(b"\"}\n");
                bytes = line.repeat(50 * 1024);
                bytes.extend_from_slice(b"{\"tail\":\"LTS-LEGACY-END\"}\r\n");
            } else if !second {
                for seq in round * 100..(round + 1) * 100 {
                    let start = bytes.len();
                    bytes.extend_from_slice(format!(r#"{{"seq":{seq},"text":""#).as_bytes());
                    bytes.resize(start + 1021, b'x');
                    bytes.extend_from_slice(b"\"}\n");
                }
            }
            let session = if second {
                "lts-session-two"
            } else {
                "lts-session"
            };
            let prefix = if second { "ac" } else { "ab" };
            let id = format!("{prefix}000000-0000-4000-8000-{round:012}");
            let side = snapshot_secondary(round);
            let payload = if second {
                side.as_slice()
            } else {
                bytes.as_slice()
            };
            let written = seed_checkpoint_body(
                &conn,
                &source,
                &id,
                session,
                CheckpointScope::Committed,
                1_700_000_000 + manifests.len() as i64,
                payload,
            )
            .await;
            tip = written.commit_hash.to_string();
            manifests.push((id, round, second));
        }
        if let Some(token) = &token {
            let result = push(token);
            assert_eq!(result["state"], "confirmed");
            assert_eq!(result["tip"], tip);
            let current = result["scope"].as_str().unwrap().to_owned();
            assert_eq!(scope.get_or_insert(current.clone()).as_str(), current);
        }
        if !second {
            elapsed.push(started.elapsed().as_millis());
        }
    }
    conn.close().await.unwrap();
    // The baseline fixture can also serve as a golden archive for the
    // candidate CLI, without ever reopening the provider transcript.
    if let Some(reader) = std::env::var_os("LTS_CANDIDATE_READER") {
        assert!(
            legacy.is_some() || std::env::var("LTS_EXPECT_LAYOUT").as_deref() == Ok("baseline")
        );
        for (id, round, second) in &manifests {
            let out = snapshot_command(
                Path::new(&reader),
                &source,
                &root.path().join("candidate-home"),
            )
            .args(["agent", "checkpoint", "export", id])
            .output()
            .unwrap();
            assert!(
                out.status.success(),
                "candidate reader rejected old snapshot: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            if *second {
                assert!(out.stdout == snapshot_secondary(*round));
            } else if legacy.is_some() {
                assert!(out.stdout == bytes);
            } else {
                assert!(out.stdout == bytes[..(*round + 1) * 102_400]);
            }
        }
    }
    let archive = if let (Some(token), Some(scope)) = (&token, &scope) {
        let retry = push(token);
        assert_eq!(retry["up_to_date"], true);
        assert_eq!(retry["objects_pushed"], 0);
        assert_eq!(retry["scope"], *scope);
        let out = libra_command(&reader)
            .env_remove("LIBRA_MEGA2_TOKEN")
            .args([
                "--json",
                "mega2",
                "traces",
                "fetch",
                "--remote",
                "origin",
                "--stream",
                scope,
                "--token-file",
                token,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "fetch failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result = serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
        let report = &result["data"]["body"];
        assert_eq!(report["tip"], tip);
        let name = report["ref"].as_str().unwrap();
        assert!(name.starts_with("refs/remotes/origin/traces/"));
        let db = connect_repo_db(&reader).await;
        let stored: String = db.query_one_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT `commit` FROM reference WHERE name = ? AND kind = 'Branch' AND remote IS NULL",
            [Value::from(name)],
        )).await.unwrap().unwrap().try_get_by("commit").unwrap();
        db.close().await.unwrap();
        assert_eq!(stored, tip);
        tip = stored;
        assert!(!reader.join(".libra/objects/info/alternates").exists());
        &reader
    } else {
        &source
    };
    let storage = ClientStorage::try_init(archive.join(".libra/objects")).unwrap();
    let head = parse_repo_oid(&tip).unwrap();
    let head_tree = Commit::from_bytes(&storage.get(&head).unwrap(), head)
        .unwrap()
        .tree_id;
    // Walk the fetched graph, including obsolete tree revisions. Report the
    // full reachable Git cost separately from unique S1 transcript bytes.
    let mut reachable = std::collections::HashSet::new();
    let mut pending = vec![head];
    let mut git_bytes = 0;
    while let Some(oid) = pending.pop() {
        if !reachable.insert(oid) {
            continue;
        }
        let (data, kind) = storage.get_typed(&oid).unwrap();
        git_bytes += data.len();
        match kind {
            ObjectType::Commit => {
                let commit = Commit::from_bytes(&data, oid).unwrap();
                pending.extend(commit.parent_commit_ids);
                pending.push(commit.tree_id);
            }
            ObjectType::Tree => pending.extend(
                Tree::from_bytes(&data, oid)
                    .unwrap()
                    .tree_items
                    .into_iter()
                    .map(|item| item.id),
            ),
            ObjectType::Blob => {}
            _ => panic!("unexpected object in archive"),
        }
    }
    let pack_bytes: u64 = fs::read_dir(archive.join(".libra/objects/pack"))
        .into_iter()
        .flatten()
        .map(|file| file.unwrap().path())
        .filter(|file| file.extension().is_some_and(|ext| ext == "pack"))
        .map(|file| fs::metadata(file).unwrap().len())
        .sum();
    let read = |oid: &git_internal::hash::ObjectHash| {
        assert!(reachable.contains(oid));
        let data = storage.get(oid).unwrap();
        assert_eq!(&git_object_hash("blob", &data), oid);
        data
    };
    let mut unique = std::collections::HashMap::new();
    let mut secondary = std::collections::HashMap::new();
    for (id, round, second) in manifests {
        let mut manifest = head_tree;
        for name in ["checkpoint", &id[..2], &id[2..], "manifest.json"] {
            manifest = Tree::from_bytes(&storage.get(&manifest).unwrap(), manifest)
                .unwrap()
                .tree_items
                .into_iter()
                .find(|entry| entry.name == name)
                .unwrap()
                .id;
        }
        let unique = if second { &mut secondary } else { &mut unique };
        let json: serde_json::Value = serde_json::from_slice(&read(&manifest)).unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&read(
            &parse_repo_oid(json["entries"]["metadata"]["oid"].as_str().unwrap()).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            metadata["session_id"],
            if hook.is_some() {
                "claude__lts-claude"
            } else if second {
                "lts-session-two"
            } else {
                "lts-session"
            }
        );
        assert_eq!(metadata["checkpoint_id"], id);
        let entry = &json["entries"]["transcript"];
        let pieces = entry["parts"]
            .as_array()
            .map_or_else(|| std::slice::from_ref(entry), Vec::as_slice);
        if multipart {
            assert_eq!(entry["chunked"], true);
            assert!(pieces.len() >= 4, "expected at least four transcript parts");
            eprintln!("LTS hook verified_parts={}", pieces.len());
        }
        if legacy.is_some() {
            assert_eq!(pieces.len(), 2, "use the frozen 50 MiB writer");
            assert_eq!(pieces[0]["byte_len"], 50 * 1024 * 1024);
        }
        let mut reconstructed = Vec::new();
        for part in pieces {
            let oid =
                libra_core::internal::object_format::parse_repo_oid(part["oid"].as_str().unwrap())
                    .unwrap();
            let payload = unique.entry(oid).or_insert_with(|| read(&oid));
            assert_eq!(part["byte_len"], payload.len());
            reconstructed.extend_from_slice(payload);
        }
        if oracle_dir.is_some() {
            use sha2::{Digest, Sha256};
            oracle.push(serde_json::json!({
                "session_key":metadata["session_id"], "checkpoint_key":id,
                "bytes":reconstructed.len(), "digest":format!("{:x}",Sha256::digest(&reconstructed))
            }));
        }
        if hook.is_some() || legacy.is_some() {
            assert!(
                reconstructed == bytes,
                "captured bytes differ from the independent CLI export"
            );
            continue;
        }
        if second {
            assert!(
                reconstructed == snapshot_secondary(round),
                "S2 differs at {round}"
            );
            continue;
        }
        assert!(
            reconstructed == bytes[..(round + 1) * 102_400],
            "round {} differs",
            round + 1
        );
    }
    let total = unique.values().map(Vec::len).sum::<usize>();
    elapsed.sort_unstable();
    let p95 = elapsed[(rounds * 95).div_ceil(100) - 1];
    if legacy.is_some() {
        assert_eq!((unique.len(), total), (2, bytes.len()));
    } else if std::env::var("LTS_EXPECT_LAYOUT").as_deref() == Ok("baseline") {
        assert_eq!(
            (unique.len(), total),
            (rounds, 102_400 * rounds * (rounds + 1) / 2)
        );
    } else if rounds == 100 {
        assert_eq!(secondary.len(), if browser.is_some() { 5 } else { 2 });
        assert_eq!((unique.len(), total), (138, 23_240_704));
    } else if rounds == 4 {
        assert_eq!((unique.len(), total), (5, 761_856));
    }
    eprintln!(
        "LTS archive={} format={format} rounds={rounds} tip={tip} distinct={} bytes={total} p95_ms={p95} git_objects={} git_bytes={git_bytes} fetch_pack_bytes={pack_bytes}",
        scope.as_deref().unwrap_or("local"),
        unique.len(),
        reachable.len()
    );
    if let Some(dir) = oracle_dir {
        let file = fs::File::create_new(dir.join("oracle.json")).unwrap();
        serde_json::to_writer_pretty(
            file,
            &serde_json::json!({"stream_id": scope,"tip":tip,"snapshots":oracle}),
        )
        .unwrap();
    }
    if let Some(previous) = std::env::var_os("LTS_ROLLBACK_WRITER") {
        let previous = PathBuf::from(previous).canonicalize().unwrap();
        fs::write(source.join(".lts-rollback"), &tip).unwrap();
        let status = snapshot_command(&previous, &source, &root.path().join("rollback-home"))
            .env("TMPDIR", root.path())
            .env("LTS_HASH_KIND", &format)
            .env("RUST_MIN_STACK", "33554432")
            .env("LTS_APPEND_TO_TEST_TIP", &tip)
            .args([
                "--exact",
                "command::agent_push_test::snapshot_roundtrip",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let db = connect_repo_db(&source).await;
        let appended = local_traces_tip(&db).await.unwrap();
        db.close().await.unwrap();
        assert_ne!(tip, appended);
        if let Some(token) = &token {
            let result = push(token);
            assert_eq!(result["old_tip"], tip);
            assert_eq!(result["tip"], appended);
            assert_eq!(result["state"], "confirmed");
            assert_eq!(result["scope"].as_str(), scope.as_deref());
        }
        eprintln!("LTS rollback old_tip={tip} appended_tip={appended}");
    }
}

#[cfg(all(unix, feature = "storage-sqlite"))]
async fn local_traces_tip(conn: &DatabaseConnection) -> Option<String> {
    conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT `commit` FROM reference \
         WHERE name = ? AND kind = 'Branch' AND remote IS NULL LIMIT 1",
        [Value::from(TRACES_BRANCH)],
    ))
    .await
    .expect("query traces ref")
    .and_then(|row| row.try_get_by("commit").ok().flatten())
}

#[cfg(all(unix, feature = "storage-sqlite"))]
fn remote_traces_ref(remote_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            "--verify",
            "refs/libra/traces",
        ])
        .output()
        .expect("failed to read remote traces ref");
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8(out.stdout)
            .expect("remote ref hash not utf8")
            .trim()
            .to_string(),
    )
}

#[cfg(unix)]
fn add_fake_ssh_remote(local_dir: &Path, remote_dir: &Path) {
    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let remote_out = libra_command(local_dir)
        .args(["remote", "add", "origin", &ssh_remote])
        .output()
        .expect("failed to add fake ssh remote");
    assert!(
        remote_out.status.success(),
        "remote add failed: {}",
        String::from_utf8_lossy(&remote_out.stderr)
    );
}

#[cfg(unix)]
#[test]
#[serial(cwd, env, hash_kind)]
fn agent_push_writes_private_agent_traces_ref() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    let local_head = init_repo_with_agent_traces_tip(&local_dir);
    add_fake_ssh_remote(&local_dir, &remote_dir);

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["agent", "push", "--remote", "origin"])
        .output()
        .expect("failed to run libra agent push");
    assert!(
        push_out.status.success(),
        "agent push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    let private_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            "refs/libra/traces",
        ])
        .output()
        .expect("failed to read remote private ref");
    assert!(
        private_ref_out.status.success(),
        "remote refs/libra/traces should exist, stderr: {}",
        String::from_utf8_lossy(&private_ref_out.stderr)
    );
    let private_ref = String::from_utf8(private_ref_out.stdout)
        .expect("remote ref hash not utf8")
        .trim()
        .to_string();
    assert_eq!(private_ref, local_head);

    let public_branch_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            "--verify",
            "refs/heads/traces",
        ])
        .output()
        .expect("failed to check public traces branch");
    assert!(
        !public_branch_out.status.success(),
        "agent push must not create refs/heads/traces"
    );
}

/// AG-20 push-after-prune contract (plan.md Task A5, option (a)):
///
/// 1. push a real checkpoint chain, prune it with `agent clean` (whole-chain
///    rewrite), and the follow-up plain push is rejected WITH a hint naming
///    `libra agent push --force-rewrite`;
/// 2. `--force-rewrite` succeeds via force-with-lease against the recorded
///    last-pushed tip;
/// 3. a divergent remote update behind our back still fails closed even
///    with `--force-rewrite` (the lease protects).
#[cfg(all(unix, feature = "storage-sqlite"))]
#[test]
#[serial(cwd, env, hash_kind)]
fn agent_push_after_prune_requires_force_rewrite_and_lease_protects() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_repo_base(&local_dir);
    add_fake_ssh_remote(&local_dir, &remote_dir);

    // Seed a real traces chain: one temporary + one committed checkpoint.
    let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    let old_tip = runtime.block_on(async {
        let conn = connect_repo_db(&local_dir).await;
        seed_stopped_session(&conn, "push-session").await;
        seed_checkpoint_commit(
            &conn,
            &local_dir,
            "aa000000-0000-4000-8000-000000000011",
            "push-session",
            CheckpointScope::Temporary,
            700,
        )
        .await;
        let committed = seed_checkpoint_commit(
            &conn,
            &local_dir,
            "bb000000-0000-4000-8000-000000000012",
            "push-session",
            CheckpointScope::Committed,
            701,
        )
        .await;
        conn.close().await.expect("close seed connection");
        committed
    });

    // Push #1 (fast-forward create) — records the lease basis.
    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["agent", "push", "--remote", "origin"])
        .output()
        .expect("failed to run first agent push");
    assert!(
        push_out.status.success(),
        "initial agent push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );
    assert_eq!(remote_traces_ref(&remote_dir).as_deref(), Some(&*old_tip));

    // Prune: `agent clean` rewrites the whole traces chain.
    let clean_out = libra_command(&local_dir)
        .args(["agent", "clean", "--all"])
        .output()
        .expect("failed to run agent clean");
    assert!(
        clean_out.status.success(),
        "agent clean failed: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let new_tip = runtime.block_on(async {
        let conn = connect_repo_db(&local_dir).await;
        let tip = local_traces_tip(&conn)
            .await
            .expect("traces branch should survive the prune");
        conn.close().await.expect("close tip connection");
        tip
    });
    assert_ne!(new_tip, old_tip, "the prune must have rewritten the chain");

    // Push #2 (plain): rejected, with the actionable --force-rewrite hint.
    let rejected_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["agent", "push", "--remote", "origin"])
        .output()
        .expect("failed to run post-prune agent push");
    assert!(
        !rejected_out.status.success(),
        "a post-prune plain push must be rejected (non-fast-forward)"
    );
    let stderr = String::from_utf8_lossy(&rejected_out.stderr);
    assert!(
        stderr.contains("libra agent push --force-rewrite"),
        "the rejection must point at --force-rewrite, stderr: {stderr}"
    );
    assert!(
        stderr.contains("Libra-managed"),
        "the rejection must explain why (prunes rewrite the managed ref), stderr: {stderr}"
    );
    assert_eq!(
        remote_traces_ref(&remote_dir).as_deref(),
        Some(&*old_tip),
        "a rejected push must not move the remote ref"
    );

    // Push #3 (--force-rewrite): force-with-lease against the recorded tip.
    let force_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["agent", "push", "--remote", "origin", "--force-rewrite"])
        .output()
        .expect("failed to run agent push --force-rewrite");
    assert!(
        force_out.status.success(),
        "agent push --force-rewrite failed: {}",
        String::from_utf8_lossy(&force_out.stderr)
    );
    assert_eq!(remote_traces_ref(&remote_dir).as_deref(), Some(&*new_tip));

    // Divergent update behind our back: another writer moves the remote.
    assert!(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "update-ref",
                "refs/libra/traces",
                &old_tip,
            ])
            .status()
            .expect("failed to move remote ref behind our back")
            .success()
    );

    // Push #4 (--force-rewrite): the lease protects — still fails closed.
    let lease_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["agent", "push", "--remote", "origin", "--force-rewrite"])
        .output()
        .expect("failed to run diverged agent push --force-rewrite");
    assert!(
        !lease_out.status.success(),
        "--force-rewrite must fail when the remote moved past the recorded lease tip"
    );
    let stderr = String::from_utf8_lossy(&lease_out.stderr);
    assert!(
        stderr.contains("non-fast-forward"),
        "the lease rejection surfaces as a non-fast-forward refusal, stderr: {stderr}"
    );
    assert_eq!(
        remote_traces_ref(&remote_dir).as_deref(),
        Some(&*old_tip),
        "a lease-rejected push must not move the remote ref"
    );
}

#[cfg(unix)]
async fn wait_for_seeded_object_index(repo: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    if !ClientStorage::wait_for_background_tasks_until(deadline).await {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "seeded checkpoint object-index queue did not drain within 60 seconds",
        ));
    }

    // A drained queue may have failed terminally. Never repair or ignore its
    // durable markers here: that would conceal a fixture indexing failure.
    let marker_dir = repo.join(".libra/object-index-repair");
    let mut entries = match fs::read_dir(&marker_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(std::io::Error::new(
                error.kind(),
                format!(
                    "cannot inspect seeded checkpoint index markers at '{}': {error}",
                    marker_dir.display()
                ),
            ));
        }
    };
    if let Some(entry) = entries.next() {
        let entry = entry.map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "cannot read seeded checkpoint index marker entry at '{}': {error}",
                    marker_dir.display()
                ),
            )
        })?;
        return Err(std::io::Error::other(format!(
            "seeded checkpoint index queue drained but still contains a durable marker: {}",
            entry.path().display()
        )));
    }
    Ok(())
}

#[cfg(all(unix, feature = "storage-sqlite"))]
#[test]
#[serial(hash_kind)]
fn agent_push_seed_drains_object_index_queue() {
    let repo = tempfile::tempdir().expect("create seed-readiness fixture");
    init_repo_base(repo.path());
    let runtime = tokio::runtime::Runtime::new().expect("create seed-readiness runtime");
    runtime.block_on(async {
        let conn = connect_repo_db(repo.path()).await;
        seed_stopped_session(&conn, "seed-readiness-session").await;
        seed_checkpoint_commit(
            &conn,
            repo.path(),
            "cc000000-0000-4000-8000-000000000013",
            "seed-readiness-session",
            CheckpointScope::Temporary,
            702,
        )
        .await;

        let drained = ClientStorage::wait_for_background_tasks_until(
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .await;
        conn.close().await.expect("close seed-readiness connection");
        assert!(drained, "seed-readiness regression cleanup did not drain");
        wait_for_seeded_object_index(repo.path())
            .await
            .expect("checkpoint seed should retire its durable index markers");
    });
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn agent_push_seed_readiness_rejects_terminal_marker() {
    let repo = tempfile::tempdir().expect("create terminal-marker fixture");
    let marker_dir = repo.path().join(".libra/object-index-repair");
    fs::create_dir_all(&marker_dir).expect("create marker directory");
    let marker = marker_dir.join("pending.json");
    fs::write(&marker, b"fixture-only").expect("create durable marker witness");
    let error = wait_for_seeded_object_index(repo.path())
        .await
        .expect_err("a terminal marker must not be treated as ready");
    assert!(
        error
            .to_string()
            .contains("still contains a durable marker")
    );
    assert!(
        marker.exists(),
        "readiness must not remove or replay markers"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn agent_push_seed_readiness_rejects_marker_path_io_error() {
    let repo = tempfile::tempdir().expect("create marker-path fixture");
    fs::create_dir(repo.path().join(".libra")).expect("create storage directory");
    fs::write(
        repo.path().join(".libra/object-index-repair"),
        b"not a directory",
    )
    .expect("create invalid marker-directory witness");
    let error = wait_for_seeded_object_index(repo.path())
        .await
        .expect_err("marker-directory I/O errors must not mean ready");
    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
    assert!(
        error
            .to_string()
            .contains("cannot inspect seeded checkpoint index markers")
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn agent_push_seed_readiness_accepts_missing_or_empty_marker_dir() {
    let repo = tempfile::tempdir().expect("create empty-marker fixture");
    wait_for_seeded_object_index(repo.path())
        .await
        .expect("a missing marker directory is ready");
    fs::create_dir_all(repo.path().join(".libra/object-index-repair"))
        .expect("create empty marker directory");
    wait_for_seeded_object_index(repo.path())
        .await
        .expect("an empty marker directory is ready");
}

/// LTR-12 wires `--mega2` and proves the force-rewrite guard never admits
/// a network attempt. The epoch is stored on the local attempt and reused.
#[cfg(unix)]
#[test]
fn mega2_scoped_push_contract() {
    let root = tempfile::tempdir().expect("repo");
    let repo = root.path();
    let output = libra_command(repo).args(["init"]).output().expect("init");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let blocked = libra_command(repo)
        .args(["agent", "push", "--mega2", "--force-rewrite"])
        .output()
        .expect("guard");
    assert!(
        !blocked.status.success(),
        "force-rewrite must fail before network"
    );
    let blocked_text = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        blocked_text.contains("before any network"),
        "guard text missing: {blocked_text}"
    );

    let first = libra_command(repo)
        .args(["agent", "push", "--mega2", "--new-stream"])
        .output()
        .expect("first epoch");
    assert!(!first.status.success());
    let first_text = String::from_utf8_lossy(&first.stderr);
    assert!(
        first_text.contains("before any network attempt"),
        "first attempt must stop before the network: {first_text}"
    );
    let epoch = libra_command(repo)
        .args(["config", "get", "libra.traces.mega2.epoch"])
        .output()
        .expect("read epoch");
    assert!(
        epoch.status.success(),
        "{}",
        String::from_utf8_lossy(&epoch.stderr)
    );
    let epoch_value = String::from_utf8_lossy(&epoch.stdout).trim().to_string();
    assert_eq!(epoch_value.len(), 36, "epoch must be a UUID: {epoch_value}");

    let retry = libra_command(repo)
        .args(["agent", "push", "--mega2"])
        .output()
        .expect("retry");
    assert!(!retry.status.success());
    let retry_text = String::from_utf8_lossy(&retry.stderr);
    assert!(
        retry_text.contains(&epoch_value),
        "retry must reuse {epoch_value}: {retry_text}"
    );
    assert!(retry_text.contains("before any network attempt"));

    // Every remaining local precondition also stops before a socket: the
    // closed loopback port would turn a network attempt into another error.
    let stop = |args: &[&str], expected: &str| {
        let output = libra_command(repo)
            .env_remove("LIBRA_MEGA2_TOKEN")
            .args(args)
            .output()
            .expect("local stop");
        assert!(!output.status.success());
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(expected), "{expected}: {text}");
        assert!(text.contains("before any network attempt"), "{text}");
        assert!(text.contains(&epoch_value), "{text}");
    };
    let set_remote = |url: &str| {
        assert!(
            libra_command(repo)
                .args(["config", "set", "remote.origin.url", url])
                .output()
                .expect("remote")
                .status
                .success()
        );
    };
    set_remote("http://127.0.0.1:9");
    stop(
        &["agent", "push", "--mega2"],
        "does not name a Mega2 project path",
    );
    stop(
        &["agent", "push", "--mega2", "--target", "/project"],
        "has no checkpoint commit",
    );
    set_remote("ftp://127.0.0.1/project");
    stop(
        &["agent", "push", "--mega2"],
        "is not an http(s):// or ssh://",
    );
    let base = init_repo_base(&root.path().join("with-tip"));
    let tipped = root.path().join("with-tip");
    assert!(
        libra_command(&tipped)
            .args(["update-ref", "refs/heads/traces", &base])
            .output()
            .expect("update-ref")
            .status
            .success()
    );
    assert!(
        libra_command(&tipped)
            .args([
                "config",
                "set",
                "remote.origin.url",
                "http://127.0.0.1:9/project.git"
            ])
            .output()
            .expect("remote")
            .status
            .success()
    );
    let tokenless = libra_command(&tipped)
        .env_remove("LIBRA_MEGA2_TOKEN")
        .args(["agent", "push", "--mega2"])
        .output()
        .expect("tokenless");
    assert!(!tokenless.status.success());
    let text = String::from_utf8_lossy(&tokenless.stderr);
    assert!(text.contains("has no token"), "{text}");
    assert!(text.contains("before any network attempt"), "{text}");
}

/// Loopback receive-pack stub for the Mega2 traces receipt matrix. Each
/// request is answered from a script indexed by request order.
#[cfg(unix)]
type SeenRequests = std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

#[cfg(unix)]
fn serve_traces_receive(script: Vec<(u16, &'static str, Vec<u8>)>) -> (u16, SeenRequests) {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
    };
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (status, content_type, payload) in script {
            let Ok((mut socket, _)) = listener.accept() else {
                break;
            };
            let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request = Vec::new();
            let mut buffer = [0_u8; 8192];
            let header_end = loop {
                let read = socket.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    break None;
                }
                request.extend_from_slice(&buffer[..read]);
                if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break Some(at + 4);
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..header_end]).to_string();
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                let read = socket.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            log.lock()
                .unwrap()
                .push((path, request[header_end..].to_vec()));
            let mut response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .into_bytes();
            response.extend_from_slice(&payload);
            let _ = socket.write_all(&response);
        }
    });
    (port, seen)
}

#[cfg(unix)]
fn pkt_line(line: &str) -> Vec<u8> {
    format!("{:04x}{line}", line.len() + 4).into_bytes()
}

#[cfg(unix)]
fn receive_advertisement(tip: Option<&str>, caps: &str) -> (u16, &'static str, Vec<u8>) {
    let mut body = pkt_line("# service=git-receive-pack\n");
    body.extend_from_slice(b"0000");
    let line = match tip {
        Some(tip) => format!("{tip} refs/libra/traces\0{caps}\n"),
        None => format!("{} capabilities^{{}}\0{caps}\n", "0".repeat(40)),
    };
    body.extend(pkt_line(&line));
    body.extend_from_slice(b"0000");
    (200, "application/x-git-receive-pack-advertisement", body)
}

/// LTR-12: a lost scope read keeps the push successful as
/// `scope_resolution_pending`; the retry confirms the same tip and epoch;
/// a confirmed scope is reused through by-scope; a remote without
/// `libra-traces-v1` is refused after discovery.
#[cfg(unix)]
#[test]
fn mega2_receipt_recovery_matrix() {
    for log_to_file in [false, true] {
        const SERVER: &str =
            "libra-traces-v1 libra-traces-server=11111111-1111-4111-8111-111111111111";
        const SCOPE: &str = "33333333-3333-4333-8333-333333333333";
        let temp = tempfile::tempdir().expect("root");
        let repo = temp.path().join("repo");
        let head = init_repo_base(&repo);
        let tip = libra_command(&repo)
            .args(["update-ref", "refs/heads/traces", &head])
            .output()
            .expect("update-ref");
        assert!(
            tip.status.success(),
            "{}",
            String::from_utf8_lossy(&tip.stderr)
        );
        let token = temp.path().join("token");
        fs::write(&token, "matrix-token\n").expect("token");
        let caps = format!("report-status no-thin agent=mega/0.1.0 object-format=sha1 {SERVER}");
        let scoped = format!("{caps} libra-traces-scope={SCOPE}");
        let mut report = pkt_line("unpack ok\n");
        report.extend(pkt_line("ok refs/libra/traces\n"));
        report.extend_from_slice(b"0000");
        let (port, seen) = serve_traces_receive(vec![
            receive_advertisement(None, &caps),
            (200, "application/x-git-receive-pack-result", report),
            (500, "text/plain", b"scope read lost".to_vec()),
            receive_advertisement(Some(&head), &scoped),
            receive_advertisement(Some(&head), &scoped),
        ]);
        let remote = format!("http://127.0.0.1:{port}/project/foo.git");
        assert!(
            libra_command(&repo)
                .args(["config", "set", "remote.origin.url", &remote])
                .output()
                .expect("remote")
                .status
                .success()
        );
        let log_path = temp.path().join("push.log");
        let push = |expect_scope_warning: bool| {
            let mut command = libra_command(&repo);
            command
                .env("LIBRA_LOG", "warn")
                .env("LIBRA_LOG_ROTATION", "never")
                .env_remove("RUST_LOG")
                .env_remove("LIBRA_LOG_FILE");
            if log_to_file {
                fs::write(&log_path, "").expect("clear previous push diagnostics");
                command.env("LIBRA_LOG_FILE", &log_path);
            }
            let output = command
                .args([
                    "--json",
                    "agent",
                    "push",
                    "--mega2",
                    "--token-file",
                    token.to_str().unwrap(),
                ])
                .output()
                .expect("push");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let json = serde_json::from_slice::<serde_json::Value>(&output.stdout)
                .expect("stdout must contain only the command's JSON response");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.is_empty(),
                "JSON stderr must have no tracing: {stderr}"
            );
            if log_to_file {
                let log = fs::read_to_string(&log_path).expect("push diagnostics");
                assert_eq!(
                    log.contains("traces scope discovery after push failed"),
                    expect_scope_warning,
                    "scope discovery diagnostics must remain observable in the log file: {log}"
                );
            }
            json["data"].clone()
        };

        let first = push(true);
        assert_eq!(first["state"], "scope_resolution_pending");
        assert_eq!(first["scope"], serde_json::Value::Null);
        assert_eq!(first["target"], "/project/foo");
        assert_eq!(first["up_to_date"], false);
        let epoch = first["epoch"].as_str().expect("epoch").to_string();

        let retry = push(false);
        assert_eq!(retry["state"], "confirmed");
        assert_eq!(retry["scope"], SCOPE);
        assert_eq!(
            retry["epoch"],
            epoch.as_str(),
            "a retry must not open an epoch"
        );
        assert_eq!(
            retry["up_to_date"], true,
            "the acknowledged tip is not re-sent"
        );
        assert!(
            retry["locator"]
                .as_str()
                .unwrap()
                .starts_with("/.traces/by-path/")
        );

        let reused = push(false);
        assert_eq!(
            reused["locator"],
            format!("/.traces/by-scope/{SCOPE}.git").as_str()
        );
        assert_eq!(reused["epoch"], epoch.as_str());

        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 5);
        assert!(requests[1].0.ends_with("/git-receive-pack"));
        let command = String::from_utf8_lossy(&requests[1].1);
        assert!(
            command.contains(&format!(
                "{} {head} refs/libra/traces\0report-status agent=libra/",
                "0".repeat(40)
            )),
            "{command}"
        );
        assert!(command.contains("PACK"), "the request must carry a pack");
        assert!(
            requests[4]
                .0
                .starts_with(&format!("/.traces/by-scope/{SCOPE}.git/"))
        );

        let (plain, _) = serve_traces_receive(vec![receive_advertisement(
            None,
            "report-status agent=git/2.43.0",
        )]);
        let refused_repo = temp.path().join("refused");
        let refused_head = init_repo_base(&refused_repo);
        assert!(
            libra_command(&refused_repo)
                .args(["update-ref", "refs/heads/traces", &refused_head])
                .output()
                .expect("update-ref")
                .status
                .success()
        );
        assert!(
            libra_command(&refused_repo)
                .args([
                    "config",
                    "set",
                    "remote.origin.url",
                    &format!("http://127.0.0.1:{plain}/project/foo.git"),
                ])
                .output()
                .expect("remote")
                .status
                .success()
        );
        let refused = libra_command(&refused_repo)
            .args([
                "agent",
                "push",
                "--mega2",
                "--token-file",
                token.to_str().unwrap(),
            ])
            .output()
            .expect("refused push");
        assert!(!refused.status.success());
        let text = String::from_utf8_lossy(&refused.stderr);
        assert!(text.contains("libra-traces-v1"), "{text}");
        assert!(!text.contains("stopped before"), "{text}");
    }
}
