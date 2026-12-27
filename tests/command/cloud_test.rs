//! CLI-level tests for the `cloud` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use super::*;

/// Plant one capture session per kind. The fixture drops the local
/// `agent_session` CHECK first so a kind the repository schema does not know
/// yet (a future kind) can be planted too.
#[cfg(feature = "storage-sqlite")]
fn plant_capture_kinds(repo: &std::path::Path, kinds: &[&str]) {
    let db = repo.join(".libra").join("libra.db");
    let script = r#"
import sqlite3, sys
db, kinds = sys.argv[1], sys.argv[2:]
conn = sqlite3.connect(db)
conn.execute("PRAGMA foreign_keys=OFF")
conn.executescript(
    "CREATE TABLE agent_session_hm02 AS SELECT * FROM agent_session WHERE 0;"
    "DROP TABLE agent_session;"
    "ALTER TABLE agent_session_hm02 RENAME TO agent_session;"
)
for kind in kinds:
    conn.execute(
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, working_dir, metadata_json, redaction_report, started_at, last_event_at) VALUES (?, ?, 'hm02-provider', 'stopped', '/work', '{}', '{}', 1, 1)",
        (kind + "-session", kind),
    )
conn.commit()
"#;
    let output = crate::command::sqlite_python_command()
        .arg("-c")
        .arg(script)
        .arg(&db)
        .args(kinds)
        .output()
        .expect("run Python with sqlite3");
    assert!(
        output.status.success(),
        "fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "storage-sqlite")]
fn plant_unsupported_capture_kind(repo: &std::path::Path) {
    plant_capture_kinds(repo, &["hermes"]);
}

#[cfg(feature = "storage-sqlite")]
fn assert_unsupported_capture_kind_refused(output: &std::process::Output) {
    assert_capture_kind_refused(output, "hermes");
}

#[cfg(feature = "storage-sqlite")]
fn assert_capture_kind_refused(output: &std::process::Output, kind: &str) {
    assert_eq!(
        output.status.code(),
        Some(128),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LBR-CONFLICT-002"),
        "missing conflict code: {stderr}"
    );
    assert!(
        stderr.contains("outside the cloud capture allowlist"),
        "missing allowlist refusal: {stderr}"
    );
    assert!(
        stderr.contains(kind),
        "refusal should name the rejected kind: {stderr}"
    );
    assert!(
        stderr.contains(
            "while this repository holds local-only capture sessions of a kind the cloud mirror does not support, `libra cloud sync` keeps refusing until a later Libra release adds complete cloud support for that kind; `--force` does not bypass it"
        ),
        "hint must say the refusal lasts while local-only capture exists: {stderr}"
    );
    assert!(
        stderr.contains("back up the whole repository, including its `.libra` directory, with an external backup tool of your choice"),
        "hint must name the interim external full-repository backup: {stderr}"
    );
    assert!(
        !stderr.contains("missing cloud configuration"),
        "kind refusal ran after credential preflight: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("\"ok\":true")
            && !stdout.contains("Starting cloud sync")
            && !stdout.contains("Sync complete"),
        "refusal rendered success or progress: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains("cloud_sync.") && !stderr.contains("cloud_sync."),
        "refusal emitted a cloud_sync progress event: stdout={stdout} stderr={stderr}"
    );
}

/// A local `hermes` capture row stops sync before D1/R2, including `--force`.
#[cfg(feature = "storage-sqlite")]
#[test]
fn unsupported_capture_kind_refuses_before_remote_write() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    plant_unsupported_capture_kind(repo.path());

    let output = run_libra_command(&["cloud", "sync"], repo.path());
    assert_unsupported_capture_kind_refused(&output);

    let forced = run_libra_command(&["cloud", "sync", "--force"], repo.path());
    assert_unsupported_capture_kind_refused(&forced);
}

/// JSON and progress mode use the same pre-write refusal and do not emit success.
#[cfg(feature = "storage-sqlite")]
#[test]
fn unsupported_capture_kind_json_and_progress_do_not_succeed() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    plant_unsupported_capture_kind(repo.path());

    let json = run_libra_command(&["--json", "cloud", "sync"], repo.path());
    assert_unsupported_capture_kind_refused(&json);

    let progress = run_libra_command(&["cloud", "sync", "--progress=json"], repo.path());
    assert_unsupported_capture_kind_refused(&progress);
}

/// PI-05: the fence allowlist is exactly the `agent_kind` set of the D1 DDL
/// `cloud sync` creates, for both capture tables, and every kind in it
/// passes the fence (the run stops later, at the credential preflight).
#[cfg(feature = "storage-sqlite")]
#[test]
fn unsupported_capture_kind_allowlist_matches_d1_ddl() {
    use libra::utils::d1_client::{
        D1_CAPTURE_AGENT_KINDS, agent_capture_session_v2_table_ddl, agent_session_table_ddl,
        parse_agent_kind_check,
    };

    // The eight kinds today's D1 tables accept, pinned independently of the
    // constant that both the fence and the DDL read.
    const REQUIRED: [&str; 8] = [
        "claude_code",
        "cursor",
        "codex",
        "gemini",
        "opencode",
        "copilot",
        "factory_ai",
        "grok",
    ];
    assert_eq!(D1_CAPTURE_AGENT_KINDS, REQUIRED);
    let expected: Vec<String> = REQUIRED.iter().map(|kind| kind.to_string()).collect();
    for ddl in [
        agent_session_table_ddl(),
        agent_capture_session_v2_table_ddl(),
    ] {
        assert_eq!(
            parse_agent_kind_check(&ddl),
            Some(expected.clone()),
            "{ddl}"
        );
    }

    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    plant_capture_kinds(repo.path(), &REQUIRED);
    let output = run_libra_command(&["cloud", "sync"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("outside the cloud capture allowlist"),
        "a D1 DDL kind was refused by the fence: {stderr}"
    );
    assert!(
        stderr.contains("missing cloud configuration for sync"),
        "allowed kinds should reach the credential preflight: {stderr}"
    );
}

/// PI-05: an unknown future kind is refused like `hermes`, in every mode.
/// PI-01 registers `pi` as a local-only identity; it stays refused too.
#[cfg(feature = "storage-sqlite")]
#[test]
fn unsupported_capture_kind_future_kind_is_refused() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    plant_capture_kinds(repo.path(), &["claude_code", "pi", "vogon"]);

    for args in [
        &["cloud", "sync"][..],
        &["cloud", "sync", "--force"][..],
        &["--json", "cloud", "sync"][..],
        &["cloud", "sync", "--progress=json"][..],
    ] {
        let output = run_libra_command(args, repo.path());
        assert_capture_kind_refused(&output, "pi");
        assert_capture_kind_refused(&output, "vogon");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("claude_code"),
            "only the kinds outside the allowlist are named: {stderr}"
        );
    }
}

/// Count TCP connections to a loopback listener that closes each one at once.
struct ConnectionCounter {
    url: String,
    #[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
    count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ConnectionCounter {
    fn start() -> Self {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind counter");
        listener.set_nonblocking(true).expect("nonblocking counter");
        let url = format!("http://{}", listener.local_addr().expect("counter addr"));
        let count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let count = count.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            count.fetch_add(1, Ordering::SeqCst);
                            drop(stream);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            url,
            count,
            stop,
            worker: Some(worker),
        }
    }

    #[cfg(feature = "storage-sqlite")]
    fn connections(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for ConnectionCounter {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// PI-05: with full (fake) cloud credentials and every HTTP(S) request routed
/// to a local counter, the refusal makes no remote request at all; the
/// control run with an allowed kind shows the counter does see the first
/// D1 request, so the zero is meaningful.
#[cfg(feature = "storage-sqlite")]
#[test]
fn unsupported_capture_kind_makes_no_remote_request() {
    let counter = ConnectionCounter::start();
    let env = [
        ("LIBRA_D1_ACCOUNT_ID", "pi05-account"),
        ("LIBRA_D1_API_TOKEN", "pi05-token"),
        ("LIBRA_D1_DATABASE_ID", "pi05-database"),
        ("LIBRA_STORAGE_ENDPOINT", counter.url.as_str()),
        ("LIBRA_STORAGE_ALLOW_HTTP", "true"),
        ("LIBRA_STORAGE_BUCKET", "pi05-bucket"),
        ("LIBRA_STORAGE_ACCESS_KEY", "pi05-access"),
        ("LIBRA_STORAGE_SECRET_KEY", "pi05-secret"),
        ("HTTPS_PROXY", counter.url.as_str()),
        ("HTTP_PROXY", counter.url.as_str()),
        ("ALL_PROXY", counter.url.as_str()),
    ];

    let refused = tempdir().unwrap();
    init_repo_via_cli(refused.path());
    plant_unsupported_capture_kind(refused.path());
    for args in [&["cloud", "sync"][..], &["cloud", "sync", "--force"][..]] {
        let output = run_libra_command_with_env(args, refused.path(), &env);
        assert_unsupported_capture_kind_refused(&output);
    }
    assert_eq!(
        counter.connections(),
        0,
        "the refusal must precede every remote request"
    );

    let allowed = tempdir().unwrap();
    init_repo_via_cli(allowed.path());
    plant_capture_kinds(allowed.path(), &["claude_code"]);
    let control = run_libra_command_with_env(&["cloud", "sync"], allowed.path(), &env);
    assert!(
        !control.status.success(),
        "the control run cannot succeed against the counter"
    );
    assert!(
        counter.connections() > 0,
        "control run made no request through the counter: stderr={}",
        String::from_utf8_lossy(&control.stderr)
    );
}

/// Running `cloud sync` outside a repository should return exit code 128.
#[test]
fn test_cloud_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();

    let output = run_libra_command(&["cloud", "sync"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

/// `cloud status` is local-only and supports structured output without requiring
/// Cloudflare credentials.
#[test]
fn test_cloud_status_json_output_empty_repo() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--json", "cloud", "status"], repo.path());
    assert_cli_success(&output, "cloud status --json failed");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "cloud.status");
    assert!(
        json["data"]["repo_id"]
            .as_str()
            .is_some_and(|repo_id| !repo_id.is_empty()),
        "repo_id should be populated: {json}"
    );
    assert_eq!(json["data"]["total_objects"], 0);
    assert_eq!(json["data"]["synced"], 0);
    assert_eq!(json["data"]["pending"], 0);
    assert_eq!(json["data"]["synced_percent"], 0);
    assert_eq!(json["data"]["by_type"].as_array().unwrap().len(), 0);
    assert!(json["data"].get("unsynced_objects").is_none());
}

#[tokio::test]
async fn packed_clone_fetch_and_divergent_commit_have_complete_cloud_coverage() {
    use std::collections::BTreeSet;

    use libra::storage::runtime::{
        open_git_store_read_only, open_git_store_read_write, open_repo_config_store_read_only,
    };

    let (origin, _) = create_linear_git_repo(1);
    let work = tempdir().unwrap();
    let repo = work.path().join("clone");
    let url = url::Url::from_directory_path(origin.path()).unwrap();
    assert_cli_success(
        &run_libra_command(&["clone", "--no-local", url.as_str(), "clone"], work.path()),
        "packed clone",
    );
    let storage_dir = repo.join(".libra");
    let repo_id = open_repo_config_store_read_only(&storage_dir)
        .await
        .unwrap()
        .get("libra.repoid")
        .await
        .unwrap()
        .expect("libra.repoid")
        .value;
    let indexed = || {
        let storage_dir = storage_dir.clone();
        let repo_id = repo_id.clone();
        async move {
            let store = open_git_store_read_only(&storage_dir).await.unwrap();
            store
                .list_object_index_by_repo(&repo_id, None)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.o_id)
                .collect::<BTreeSet<_>>()
        }
    };
    let origin_objects = || {
        let output = git_output(origin.path(), &["rev-list", "--objects", "--all"]);
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| line.split_whitespace().next().unwrap().to_owned())
            .collect::<BTreeSet<_>>()
    };
    let cloned = origin_objects();
    assert_eq!(cloned.len(), 3);
    let clone_rows = indexed().await;
    fs::write(origin.path().join("second"), b"remote\n").unwrap();
    git_success(origin.path(), &["add", "second"]);
    git_success(origin.path(), &["commit", "-m", "second"]);
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo),
        "fetch second commit",
    );
    let fetched = origin_objects();
    assert_eq!(fetched.len(), 6);
    let fetch_rows = indexed().await;
    for oid in &fetched {
        assert_cli_success(
            &run_libra_command(&["cat-file", "-t", oid], &repo),
            "read packed object",
        );
    }
    let markers = repo.join(".libra/object-index-repair");
    assert!(!markers.exists() || fs::read_dir(markers).unwrap().next().is_none());
    fs::write(repo.join("local"), b"local\n").unwrap();
    for args in [
        &["config", "user.name", "Tester"][..],
        &["config", "user.email", "tester@example.org"],
        &["add", "local"],
        &["commit", "--no-gpg-sign", "-m", "divergent"],
    ] {
        assert_cli_success(
            &run_libra_command(args, &repo),
            "create divergent local commit",
        );
    }
    let local_rows = indexed().await;
    let head = run_libra_command(&["rev-parse", "HEAD"], &repo);
    let head = String::from_utf8(head.stdout).unwrap().trim().to_owned();
    let commit = run_libra_command(&["cat-file", "-p", &head], &repo);
    let commit = String::from_utf8(commit.stdout).unwrap();
    let tree = commit
        .lines()
        .next()
        .unwrap()
        .strip_prefix("tree ")
        .unwrap();
    let listing = run_libra_command(&["ls-tree", tree], &repo);
    let listing = String::from_utf8(listing.stdout).unwrap();
    let local_blob = listing
        .lines()
        .find(|line| line.ends_with("\tlocal"))
        .unwrap()
        .split_whitespace()
        .nth(2)
        .unwrap();
    let inherited = git_rev_parse(origin.path(), "HEAD:f.txt");
    assert!(listing.contains(&inherited));
    for oid in [&head, tree, local_blob] {
        assert!(local_rows.contains(oid), "missing locally written {oid}");
    }
    // Recreate a legacy gap underneath the already indexed local tree and on origin/main.
    {
        let store = open_git_store_read_write(&storage_dir).await.unwrap();
        let fetched_vec: Vec<String> = fetched.iter().cloned().collect();
        store
            .delete_object_index_rows(&repo_id, &fetched_vec)
            .await
            .unwrap();
    }
    let expected_pending = indexed().await.len() + 6;
    let status = run_libra_command(&["--json", "cloud", "status"], &repo);
    assert_cli_success(&status, "cloud status");
    let pending = parse_json_stdout(&status)["data"]["pending"]
        .as_u64()
        .unwrap();
    assert_eq!(
        (
            cloned.intersection(&clone_rows).count(),
            fetched.intersection(&fetch_rows).count(),
            local_rows.contains(&inherited),
            pending as usize == expected_pending
        ),
        (3, 6, true, true),
        "cloud coverage after clone, fetch and divergent commit ({} locally indexed, {pending} pending)",
        local_rows.len()
    );
}

#[tokio::test]
async fn cloud_coverage_uses_repository_hash_and_requires_missing_blobs() {
    use libra::storage::runtime::{open_git_store_read_write, open_repo_config_store_read_only};

    for format in ["sha1", "sha256", "blake3"] {
        let repo = create_committed_repo_with_format(format);
        let repo = repo.path();
        let status = || {
            let out = run_libra_command(&["--json", "cloud", "status"], repo);
            assert_cli_success(&out, "cloud status");
            parse_json_stdout(&out)["data"].clone()
        };
        let before = status();
        let tree = run_libra_command(&["ls-tree", "HEAD"], repo);
        assert_cli_success(&tree, "list committed tree");
        let tree = String::from_utf8(tree.stdout).unwrap();
        let blob = tree.split_whitespace().nth(2).unwrap();
        let storage_dir = repo.join(".libra");
        let repo_id = open_repo_config_store_read_only(&storage_dir)
            .await
            .unwrap()
            .get("libra.repoid")
            .await
            .unwrap()
            .expect("libra.repoid")
            .value;
        {
            let store = open_git_store_read_write(&storage_dir).await.unwrap();
            assert_eq!(
                store
                    .delete_object_index_rows(&repo_id, &[blob.to_string()])
                    .await
                    .unwrap(),
                1
            );
        }
        assert_eq!(
            status(),
            before,
            "{format} missing row still counts as pending"
        );
        fs::remove_file(
            repo.join(".libra/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .unwrap();
        let out = run_libra_command(&["cloud", "status"], repo);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(blob));
    }
}

#[test]
fn cloud_coverage_requires_the_parent_beyond_a_shallow_boundary() {
    let (origin, _) = create_linear_git_repo(2);
    let parent = git_rev_parse(origin.path(), "HEAD^");
    let work = tempdir().unwrap();
    let url = url::Url::from_directory_path(origin.path()).unwrap();
    let out = run_libra_command(
        &["clone", "--depth=1", url.as_str(), "shallow"],
        work.path(),
    );
    assert_cli_success(&out, "create shallow clone");
    let out = run_libra_command(&["cloud", "status"], &work.path().join("shallow"));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains(&parent));
}

#[test]
fn cloud_coverage_requires_hydration_of_promised_blobs() {
    let origin = create_committed_repo_via_cli();
    let work = tempdir().unwrap();
    let url = url::Url::from_directory_path(origin.path()).unwrap();
    let out = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            url.as_str(),
            "partial",
        ],
        work.path(),
    );
    assert_cli_success(&out, "create partial clone");
    let repo = work.path().join("partial");
    let out = run_libra_command(&["cloud", "status"], &repo);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("hydrate missing objects"));
}

/// `--machine` emits the same status envelope as one NDJSON record.
#[test]
fn test_cloud_status_machine_output_empty_repo() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--machine", "cloud", "status"], repo.path());
    assert_cli_success(&output, "cloud status --machine failed");
    assert!(output.stderr.is_empty());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 1, "unexpected stdout: {stdout}");
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim_end()).expect("machine stdout should be JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "cloud.status");
    assert_eq!(json["data"]["total_objects"], 0);
}

/// `cloud sync --quiet` should not emit legacy stdout progress even when
/// preflight env validation fails.
#[test]
fn test_cloud_sync_quiet_preflight_failure_has_no_stdout_progress() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--quiet", "cloud", "sync"], repo.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "quiet sync should not print legacy progress to stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        !human.contains("Starting cloud sync..."),
        "quiet sync must not leak legacy start message: {human}"
    );
    assert_eq!(
        report.details.get("operation"),
        Some(&serde_json::json!("sync"))
    );
    assert_eq!(
        report.details.get("component"),
        Some(&serde_json::json!("cloud"))
    );
}

/// `cloud sync --json` failure path should avoid emitting legacy human progress.
#[test]
fn test_cloud_sync_json_preflight_failure_has_no_human_progress() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--json=compact", "cloud", "sync"], repo.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "failed json sync should not emit success envelope: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        !human.contains("Starting cloud sync..."),
        "json sync must not leak legacy start message: {human}"
    );
    assert_eq!(
        report.details.get("operation"),
        Some(&serde_json::json!("sync"))
    );
    assert_eq!(
        report.details.get("component"),
        Some(&serde_json::json!("cloud"))
    );
}

/// `cloud sync --json --progress=json` emits NDJSON progress events on stderr
/// once cloud configuration validation passes, without leaking legacy human
/// progress lines.
#[test]
fn test_cloud_sync_json_progress_emits_start_event() {
    let counter = ConnectionCounter::start();
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let env = [
        ("LIBRA_D1_ACCOUNT_ID", "i1063-account"),
        ("LIBRA_D1_API_TOKEN", "i1063-token"),
        ("LIBRA_D1_DATABASE_ID", "i1063-database"),
        ("LIBRA_STORAGE_ENDPOINT", counter.url.as_str()),
        ("LIBRA_STORAGE_ALLOW_HTTP", "true"),
        ("LIBRA_STORAGE_BUCKET", "i1063-bucket"),
        ("LIBRA_STORAGE_ACCESS_KEY", "i1063-access"),
        ("LIBRA_STORAGE_SECRET_KEY", "i1063-secret"),
        ("HTTPS_PROXY", counter.url.as_str()),
        ("HTTP_PROXY", counter.url.as_str()),
        ("ALL_PROXY", counter.url.as_str()),
    ];

    let output = run_libra_command_with_env(
        &["--json=compact", "--progress=json", "cloud", "sync"],
        repo.path(),
        &env,
    );
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "failed json sync should not emit success envelope: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\"event\":\"cloud_sync.start\""),
        "expected cloud sync progress start event in stderr when configured: {stderr}"
    );
    assert!(
        !stderr.contains("Starting cloud sync..."),
        "json progress mode must not leak legacy start message: {stderr}"
    );
}

/// `cloud sync --progress=json` in human mode switches from legacy stdout
/// progress lines to structured stderr events once configured; default human
/// mode still prints `Starting cloud sync...` to stdout once configured.
#[test]
fn test_cloud_sync_human_progress_json_emits_event_without_stdout_progress() {
    let counter = ConnectionCounter::start();
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let env = [
        ("LIBRA_D1_ACCOUNT_ID", "i1063-account"),
        ("LIBRA_D1_API_TOKEN", "i1063-token"),
        ("LIBRA_D1_DATABASE_ID", "i1063-database"),
        ("LIBRA_STORAGE_ENDPOINT", counter.url.as_str()),
        ("LIBRA_STORAGE_ALLOW_HTTP", "true"),
        ("LIBRA_STORAGE_BUCKET", "i1063-bucket"),
        ("LIBRA_STORAGE_ACCESS_KEY", "i1063-access"),
        ("LIBRA_STORAGE_SECRET_KEY", "i1063-secret"),
        ("HTTPS_PROXY", counter.url.as_str()),
        ("HTTP_PROXY", counter.url.as_str()),
        ("ALL_PROXY", counter.url.as_str()),
    ];

    let output =
        run_libra_command_with_env(&["--progress=json", "cloud", "sync"], repo.path(), &env);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "progress=json should suppress legacy stdout progress: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\"event\":\"cloud_sync.start\""),
        "expected cloud sync progress start event in stderr when configured: {stderr}"
    );
    assert!(
        !stderr.contains("Starting cloud sync..."),
        "progress=json must not leak legacy start message: {stderr}"
    );

    // Configured human mode still prints `Starting cloud sync...` to stdout (I1063-04 AC-6).
    let human_output = run_libra_command_with_env(&["cloud", "sync"], repo.path(), &env);
    assert_ne!(human_output.status.code(), Some(0));
    let human_stdout = String::from_utf8_lossy(&human_output.stdout);
    assert!(
        human_stdout.contains("Starting cloud sync..."),
        "configured human sync must still print Starting cloud sync... on stdout: {human_stdout}"
    );
}

/// A zero batch cannot enter the object-sync loop or mark objects as synced.
/// The CLI helper clears cloud credentials, so this also pins validation ahead
/// of any remote preflight or D1/R2 side effect.
#[test]
fn test_cloud_sync_zero_batch_rejects_before_index_or_remote_write() {
    let repo = create_committed_repo_via_cli();
    let status_before = run_libra_command(&["--json", "cloud", "status"], repo.path());
    assert_cli_success(&status_before, "cloud status before rejected sync failed");
    let status_before = parse_json_stdout(&status_before);
    assert!(
        status_before["data"]["pending"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "committed fixture should contain unsynced objects: {status_before}"
    );

    let sync = run_libra_command(
        &["--json=compact", "cloud", "sync", "--batch-size", "0"],
        repo.path(),
    );
    assert_ne!(sync.status.code(), Some(0));
    assert!(sync.stdout.is_empty(), "failed sync emitted success output");
    let (human, report) = parse_cli_error_stderr(&sync.stderr);
    assert!(
        !human.contains("Starting cloud sync..."),
        "rejected sync should not emit start progress: {human}"
    );
    assert!(
        report.message.contains("Batch size must be at least 1"),
        "unexpected error: {}",
        report.message
    );
    assert_eq!(
        report.details.get("operation"),
        Some(&serde_json::json!("sync"))
    );

    let status_after = run_libra_command(&["--json", "cloud", "status"], repo.path());
    assert_cli_success(&status_after, "cloud status after rejected sync failed");
    let status_after = parse_json_stdout(&status_after);
    assert_eq!(
        status_after["data"]["repo_id"],
        status_before["data"]["repo_id"]
    );
    assert_eq!(status_before["data"]["synced"], 0);
    assert_eq!(
        status_after["data"]["synced"], 0,
        "rejected sync must not mark any local object as uploaded"
    );
    assert_eq!(
        status_after["data"]["total_objects"], status_before["data"]["total_objects"],
        "rejected sync must not create operation-log snapshot objects"
    );
    assert_eq!(
        status_after["data"]["pending"], status_before["data"]["pending"],
        "rejected sync must leave pending object count unchanged"
    );
}

/// Regression: `libra cloud sync` must not write Operation Log v2 snapshot
/// objects into `.libra/objects` / `object_index` before running; otherwise
/// every repeat `cloud sync` creates new unsynced blobs and can never become
/// an idempotent no-op.
#[test]
fn test_cloud_sync_does_not_create_operation_snapshot_objects() {
    let repo = create_committed_repo_via_cli();

    let status_before = run_libra_command(&["--json", "cloud", "status"], repo.path());
    assert_cli_success(&status_before, "cloud status before sync failed");
    let before = parse_json_stdout(&status_before);

    // Fails at missing-credentials preflight after CLI dispatch + operation
    // classification, so any central operation-log pre-snapshot would have
    // already written new blobs into `object_index`.
    let sync = run_libra_command(&["--json", "cloud", "sync"], repo.path());
    assert_ne!(sync.status.code(), Some(0));

    let status_after = run_libra_command(&["--json", "cloud", "status"], repo.path());
    assert_cli_success(&status_after, "cloud status after sync failed");
    let after = parse_json_stdout(&status_after);

    assert_eq!(
        after["data"]["total_objects"], before["data"]["total_objects"],
        "cloud sync must not mint Operation Log snapshot objects: before={before} after={after}"
    );
    assert_eq!(
        after["data"]["pending"], before["data"]["pending"],
        "cloud sync must not inflate pending object count: before={before} after={after}"
    );
}

/// `libra cloud --help` surfaces the EXAMPLES banner so users see the
/// canonical invocation per sub-command (`status`, `sync`, `restore`)
/// plus force-sync and JSON variants without reading the design doc.
/// Cross-cutting `--help` EXAMPLES rollout per
/// `docs/development/commands/_general.md` item B.
#[test]
fn test_cloud_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for cloud --help");
    let output = run_libra_command(&["cloud", "--help"], repo.path());
    assert!(
        output.status.success(),
        "cloud --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "cloud --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra cloud status",
        "libra cloud sync",
        "libra cloud sync --force",
        "libra cloud restore --name my-project",
        "libra cloud restore --repo-id",
        "libra cloud --json sync",
        "libra cloud sync --progress=json",
    ] {
        assert!(
            stdout.contains(invocation),
            "cloud --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
const CLOUD_TEST_OBJECT_INDEX_REJECTION_TRIGGER: &str = "test_reject_object_index_write";

#[cfg(feature = "storage-sqlite")]
async fn set_object_index_write_rejection(repo: &std::path::Path, enabled: bool) {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let db_path = repo.join(".libra/libra.db");
    let conn = Database::connect(format!("sqlite://{}", db_path.display()))
        .await
        .expect("open repository database for object-index fixture");
    let sql = if enabled {
        format!(
            "CREATE TRIGGER {CLOUD_TEST_OBJECT_INDEX_REJECTION_TRIGGER} \
             BEFORE INSERT ON object_index BEGIN \
             SELECT RAISE(ABORT, 'test object-index write rejection'); END"
        )
    } else {
        format!("DROP TRIGGER IF EXISTS {CLOUD_TEST_OBJECT_INDEX_REJECTION_TRIGGER}")
    };
    conn.execute_raw(Statement::from_string(conn.get_database_backend(), sql))
        .await
        .expect("install object-index rejection fixture");
    conn.close()
        .await
        .expect("close object-index fixture connection");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn commit_with_index_failure_is_quiet_without_cloud_config() {
    let repo = tempdir().expect("create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("indexed.txt"), "content\n").expect("write fixture");
    assert_cli_success(
        &run_libra_command(&["add", "indexed.txt"], p),
        "stage fixture",
    );

    set_object_index_write_rejection(p, true).await;
    let cleared_cloud_env = [
        ("LIBRA_D1_ACCOUNT_ID", ""),
        ("LIBRA_D1_API_TOKEN", ""),
        ("LIBRA_D1_DATABASE_ID", ""),
        ("LIBRA_STORAGE_ENDPOINT", ""),
        ("LIBRA_STORAGE_BUCKET", ""),
        ("LIBRA_STORAGE_ACCESS_KEY", ""),
        ("LIBRA_STORAGE_SECRET_KEY", ""),
    ];
    let committed = run_libra_command_with_stdin_and_env(
        &[
            "--exit-code-on-warning",
            "commit",
            "-m",
            "quiet local drain",
            "--no-verify",
        ],
        p,
        "",
        &cleared_cloud_env,
    );
    assert_eq!(
        committed.status.code(),
        Some(0),
        "without cloud config, drain failures must not exit 9 under --exit-code-on-warning; stderr={}",
        String::from_utf8_lossy(&committed.stderr)
    );
    let stderr = String::from_utf8_lossy(&committed.stderr);
    assert!(
        !stderr.contains("cloud object-index") && !stderr.contains("durable repair queue"),
        "without cloud config, stderr must not contain cloud drain warnings: {stderr}"
    );
    let marker_dir = p.join(".libra/object-index-repair");
    let pending = std::fs::read_dir(&marker_dir)
        .expect("repair marker directory should exist")
        .count();
    assert!(
        pending >= 2,
        "durable repair markers must still be written locally (got {pending})"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn commit_with_index_failure_warns_when_cloud_configured() {
    let repo = tempdir().expect("create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("indexed.txt"), "content\n").expect("write fixture");
    assert_cli_success(
        &run_libra_command(&["add", "indexed.txt"], p),
        "stage fixture",
    );

    set_object_index_write_rejection(p, true).await;
    let fake_cloud_env = [
        ("LIBRA_D1_ACCOUNT_ID", "acct-test"),
        ("LIBRA_D1_API_TOKEN", "tok-test"),
        ("LIBRA_D1_DATABASE_ID", "db-test"),
        ("LIBRA_STORAGE_ENDPOINT", "https://r2.invalid"),
        ("LIBRA_STORAGE_BUCKET", "bucket-test"),
        ("LIBRA_STORAGE_ACCESS_KEY", "ak-test"),
        ("LIBRA_STORAGE_SECRET_KEY", "sk-test"),
    ];
    let committed = run_libra_command_with_stdin_and_env(
        &[
            "--exit-code-on-warning",
            "commit",
            "-m",
            "warn configured drain",
            "--no-verify",
        ],
        p,
        "",
        &fake_cloud_env,
    );
    assert_eq!(
        committed.status.code(),
        Some(9),
        "with cloud config, drain failures must exit 9 under --exit-code-on-warning; stderr={}",
        String::from_utf8_lossy(&committed.stderr)
    );
    let stderr = String::from_utf8_lossy(&committed.stderr);
    assert!(
        stderr.contains("durable repair queue") && stderr.contains("libra cloud sync"),
        "with cloud config, stderr must retain cloud drain warning: {stderr}"
    );
    assert!(
        stderr.contains("LBR-WARN-001"),
        "expected LBR-WARN-001 on --exit-code-on-warning: {stderr}"
    );
}

#[test]
fn repair_pending_warning_is_cloud_neutral_without_configured_cloud() {
    let repo = tempdir().expect("create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("tracked.txt"), "hello\n").expect("write fixture");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "stage fixture",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit fixture",
    );

    let cleared_cloud_env = [
        ("LIBRA_D1_ACCOUNT_ID", ""),
        ("LIBRA_D1_API_TOKEN", ""),
        ("LIBRA_D1_DATABASE_ID", ""),
        ("LIBRA_STORAGE_ENDPOINT", ""),
        ("LIBRA_STORAGE_BUCKET", ""),
        ("LIBRA_STORAGE_ACCESS_KEY", ""),
        ("LIBRA_STORAGE_SECRET_KEY", ""),
    ];

    // Drop a malformed repair marker to trigger preflight replay failure across both SQLite and Redb.
    let marker_dir = p.join(".libra/object-index-repair");
    std::fs::create_dir_all(&marker_dir).expect("create repair marker directory");
    let corrupt_marker = marker_dir.join("0000000000000000000000000000000000000000.json");
    std::fs::write(&corrupt_marker, "{not valid json").expect("write corrupt marker");

    // GIC-12 AC3: non-cloud exit-0 repository commands must NOT print object-index
    // repair drain warnings to stderr (even under `--exit-code-on-warning`).
    let status_out = run_libra_command_with_stdin_and_env(
        &["--exit-code-on-warning", "status", "--short"],
        p,
        "",
        &cleared_cloud_env,
    );
    assert_cli_success(
        &status_out,
        "non-cloud status must exit 0 without stderr repair drain warnings",
    );
    let status_stderr = String::from_utf8_lossy(&status_out.stderr);
    assert!(
        !status_stderr.contains("durable object-index repair")
            && !status_stderr.contains("replayed ")
            && status_stderr.trim().is_empty(),
        "non-cloud exit-0 command must not emit repair warnings on stderr: {status_stderr}"
    );

    // `cloud sync` (`require_complete == true`) must still fail closed with LBR-IO-002
    // and a cloud-neutral pending-repair diagnostic.
    let cloud_out =
        run_libra_command_with_stdin_and_env(&["cloud", "sync"], p, "", &cleared_cloud_env);
    assert_eq!(
        cloud_out.status.code(),
        Some(128),
        "cloud sync must fail closed on corrupt repair marker; stderr={}",
        String::from_utf8_lossy(&cloud_out.stderr)
    );
    let cloud_stderr = String::from_utf8_lossy(&cloud_out.stderr);
    assert!(
        cloud_stderr.contains("LBR-IO-002"),
        "expected LBR-IO-002 on cloud preflight failure: {cloud_stderr}"
    );
    assert!(
        cloud_stderr.contains(
            "cannot run this operation while durable local object-index repair is pending"
        ),
        "expected cloud-neutral fail-closed pending-repair diagnostic: {cloud_stderr}"
    );

    // Clean up corrupt marker and verify `cloud status` still succeeds with zero cloud config.
    std::fs::remove_file(&corrupt_marker).expect("remove corrupt marker");
    let cloud_status =
        run_libra_command_with_stdin_and_env(&["cloud", "status"], p, "", &cleared_cloud_env);
    assert_cli_success(&cloud_status, "cloud status without cloud config");
}

/// I1063-03 VER-2: missing cloud configuration maps to `LBR-CLOUD-001` (`config` category,
/// exit 128), preserves the exact message and ordered `missing_keys`, never echoes secret
/// values in `raw_detail`, and provides an actionable non-echoing hint naming `cloud status`.
#[test]
fn cloud_sync_missing_configuration_reports_cloud_not_configured() {
    let repo = tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    let cleared = [
        ("LIBRA_D1_ACCOUNT_ID", ""),
        ("LIBRA_D1_API_TOKEN", ""),
        ("LIBRA_D1_DATABASE_ID", ""),
        ("LIBRA_STORAGE_ENDPOINT", ""),
        ("LIBRA_STORAGE_BUCKET", ""),
        ("LIBRA_STORAGE_ACCESS_KEY", ""),
        ("LIBRA_STORAGE_SECRET_KEY", ""),
    ];
    let output = run_libra_command_with_env(&["cloud", "sync"], repo.path(), &cleared);
    assert_eq!(
        output.status.code(),
        Some(128),
        "missing cloud config must exit 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("Error-Code: LBR-CLOUD-001"),
        "expected Error-Code: LBR-CLOUD-001 in stderr: {human}"
    );
    assert!(
        !human.contains("LBR-AUTH-001"),
        "missing cloud config must not report LBR-AUTH-001: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLOUD-001");
    assert_eq!(report.category, "config");
    assert_eq!(report.exit_code, 128);

    let expected_keys = [
        "LIBRA_D1_ACCOUNT_ID",
        "LIBRA_D1_API_TOKEN",
        "LIBRA_D1_DATABASE_ID",
        "LIBRA_STORAGE_ENDPOINT",
        "LIBRA_STORAGE_BUCKET",
        "LIBRA_STORAGE_ACCESS_KEY",
        "LIBRA_STORAGE_SECRET_KEY",
    ];
    let expected_first_line = format!(
        "fatal: missing cloud configuration for sync: {}",
        expected_keys.join(", ")
    );
    assert_eq!(
        human.lines().next(),
        Some(expected_first_line.as_str()),
        "unexpected stderr message line: {human}"
    );
    assert_eq!(
        report.details.get("missing_keys"),
        Some(&serde_json::json!(expected_keys))
    );
    assert!(
        report.hints.iter().any(|hint| {
            hint.contains(
                "printf '%s' \"$SECRET\" | libra config set --stdin --local vault.env.<KEY>",
            ) && hint.contains("libra config set --local vault.env.<KEY>")
                && hint.contains("optional")
                && hint.contains("libra cloud status")
        }),
        "expected actionable non-echoing config hint mentioning optional cloud and cloud status, got: {:?}",
        report.hints
    );

    // Partial configuration with injected secret values: `raw_detail` and stderr must not echo secrets.
    let secret_token = "super-secret-d1-token-i1063";
    let secret_r2 = "super-secret-r2-key-i1063";
    let partial = [
        ("LIBRA_D1_ACCOUNT_ID", ""),
        ("LIBRA_D1_API_TOKEN", secret_token),
        ("LIBRA_D1_DATABASE_ID", ""),
        ("LIBRA_STORAGE_ENDPOINT", ""),
        ("LIBRA_STORAGE_BUCKET", ""),
        ("LIBRA_STORAGE_ACCESS_KEY", ""),
        ("LIBRA_STORAGE_SECRET_KEY", secret_r2),
    ];
    let partial_out = run_libra_command_with_env(&["cloud", "sync"], repo.path(), &partial);
    assert_eq!(partial_out.status.code(), Some(128));
    let (partial_human, partial_report) = parse_cli_error_stderr(&partial_out.stderr);
    assert_eq!(partial_report.error_code, "LBR-CLOUD-001");
    assert_eq!(partial_report.category, "config");
    assert_eq!(
        partial_report.details.get("missing_keys"),
        Some(&serde_json::json!([
            "LIBRA_D1_ACCOUNT_ID",
            "LIBRA_D1_DATABASE_ID",
            "LIBRA_STORAGE_ENDPOINT",
            "LIBRA_STORAGE_BUCKET",
            "LIBRA_STORAGE_ACCESS_KEY"
        ]))
    );
    let raw_detail = partial_report
        .details
        .get("raw_detail")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(!raw_detail.contains(secret_token));
    assert!(!raw_detail.contains(secret_r2));
    assert!(!partial_human.contains(secret_token));
    assert!(!partial_human.contains(secret_r2));

    // `cloud restore` shares the same MissingEnv -> LBR-CLOUD-001 contract.
    let restore_out = run_libra_command_with_env(
        &["cloud", "restore", "--name", "demo"],
        repo.path(),
        &cleared,
    );
    assert_eq!(restore_out.status.code(), Some(128));
    let (restore_human, restore_report) = parse_cli_error_stderr(&restore_out.stderr);
    assert_eq!(restore_report.error_code, "LBR-CLOUD-001");
    assert_eq!(restore_report.category, "config");
    assert!(
        restore_human.contains("fatal: missing cloud configuration for restore:"),
        "unexpected restore stderr: {restore_human}"
    );
}

/// I1063-04 VER-1: when cloud configuration is missing, `cloud sync` must not
/// print `Starting cloud sync...` (human mode) or emit `cloud_sync.start`
/// (`--progress=json` on stderr) before failing.
#[test]
fn cloud_sync_missing_configuration_emits_no_starting_progress() {
    let repo = tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    let cleared = [
        ("LIBRA_D1_ACCOUNT_ID", ""),
        ("LIBRA_D1_API_TOKEN", ""),
        ("LIBRA_D1_DATABASE_ID", ""),
        ("LIBRA_STORAGE_ENDPOINT", ""),
        ("LIBRA_STORAGE_BUCKET", ""),
        ("LIBRA_STORAGE_ACCESS_KEY", ""),
        ("LIBRA_STORAGE_SECRET_KEY", ""),
    ];

    // Human mode: neither stdout nor stderr contains `Starting cloud sync...`.
    let human_out = run_libra_command_with_env(&["cloud", "sync"], repo.path(), &cleared);
    assert_eq!(human_out.status.code(), Some(128));
    let human_stdout = String::from_utf8_lossy(&human_out.stdout);
    let human_stderr = String::from_utf8_lossy(&human_out.stderr);
    assert!(
        !human_stdout.contains("Starting cloud sync..."),
        "missing config must not print Starting cloud sync... to stdout: {human_stdout}"
    );
    assert!(
        !human_stderr.contains("Starting cloud sync..."),
        "missing config must not print Starting cloud sync... to stderr: {human_stderr}"
    );

    // `--progress=json`: stdout stays empty and stderr contains no `cloud_sync.start` event.
    let json_prog_out =
        run_libra_command_with_env(&["--progress=json", "cloud", "sync"], repo.path(), &cleared);
    assert_eq!(json_prog_out.status.code(), Some(128));
    assert!(
        json_prog_out.stdout.is_empty(),
        "failed --progress=json sync must keep stdout empty: {}",
        String::from_utf8_lossy(&json_prog_out.stdout)
    );
    let json_prog_stderr = String::from_utf8_lossy(&json_prog_out.stderr);
    assert!(
        !json_prog_stderr.contains("\"event\":\"cloud_sync.start\"")
            && !json_prog_stderr.contains("cloud_sync.start"),
        "missing config must not emit cloud_sync.start on stderr: {json_prog_stderr}"
    );
    assert!(
        !json_prog_stderr.contains("Starting cloud sync..."),
        "missing config must not leak Starting cloud sync... on stderr: {json_prog_stderr}"
    );
}

/// I1063-05 VER-5: `LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS=0` gives up after the
/// initial attempt with zero backoff sleep while preserving durable markers.
#[cfg(feature = "storage-sqlite")]
#[test]
fn commit_index_failure_respects_zero_retry_budget() {
    let repo = tempdir().expect("create temp repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // Install a SQLite trigger that forces every object_index insert to fail.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(set_object_index_write_rejection(root, true));

    std::fs::write(root.join("a.txt"), "hello zero budget\n").expect("write a.txt");
    let add = run_libra_command_with_env(
        &["add", "a.txt"],
        root,
        &[("LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS", "0")],
    );
    assert_cli_success(&add, "add with zero budget");

    let start = std::time::Instant::now();
    let commit = run_libra_command_with_env(
        &["commit", "--no-verify", "-m", "zero budget commit"],
        root,
        &[
            ("LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS", "0"),
            #[cfg(windows)]
            ("LIBRA_LOG", "libra_core::utils::client_storage=debug"),
            #[cfg(windows)]
            ("LIBRA_LOG_FILE", ".libra/zero-budget.log"),
        ],
    );
    let elapsed = start.elapsed();
    assert_cli_success(&commit, "commit with zero budget");
    #[cfg(not(windows))]
    assert!(
        elapsed < std::time::Duration::from_secs(4),
        "zero retry budget must avoid multi-second retry backoff, took {elapsed:?}"
    );
    #[cfg(windows)]
    {
        // Whole-process time includes Windows startup and signing. Once the child
        // exits, check the actual retry decisions for replay and live writes.
        let trace = std::fs::read_to_string(root.join(".libra/zero-budget.log"))
            .expect("read commit retry trace");
        assert!(
            !trace.contains("delay_ms="),
            "unexpected backoff during {elapsed:?} commit: {trace}"
        );
        let mut rejected = false;
        for line in trace.lines().filter(|line| line.contains("attempts=")) {
            rejected |= line.contains("test object-index write rejection");
            for field in ["attempts=1", "elapsed_ms=0", "budget_ms=0"] {
                assert!(
                    line.split_whitespace().any(|value| value == field),
                    "expected {field} in {line}"
                );
            }
        }
        assert!(rejected, "missing rejected object-index attempt: {trace}");
    }

    let repair_dir = root.join(".libra").join("object-index-repair");
    let markers = std::fs::read_dir(&repair_dir)
        .expect("read repair marker dir")
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"));
    // A blob marker left by `add` alone cannot prove the commit is repairable.
    #[cfg(windows)]
    let markers = markers.filter(|e| e.file_name().to_string_lossy().ends_with(".commit.json"));
    assert!(
        markers.count() > 0,
        "durable repair markers must remain on disk when budget is exhausted"
    );
}

/// I1063-05 VER-6: multiple failing object-index updates in one invocation
/// share a single wall-clock sleep budget instead of multiplying N * 9s, and
/// preserve durable markers until the next command replays them.
#[cfg(feature = "storage-sqlite")]
#[test]
fn commit_index_failures_share_one_sleep_budget() {
    let repo = tempdir().expect("create temp repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(set_object_index_write_rejection(root, true));

    for idx in 0..6 {
        std::fs::write(root.join(format!("f{idx}.txt")), format!("content {idx}\n"))
            .expect("write file");
    }
    let add = run_libra_command_with_env(
        &["add", "."],
        root,
        &[("LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS", "250")],
    );
    assert_cli_success(&add, "add 6 files with shared 250ms budget");

    let start = std::time::Instant::now();
    let commit = run_libra_command_with_env(
        &["commit", "--no-verify", "-m", "shared budget commit"],
        root,
        &[("LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS", "250")],
    );
    let commit_elapsed = start.elapsed();
    assert_cli_success(&commit, "commit with shared 250ms budget");
    assert!(
        commit_elapsed < std::time::Duration::from_secs(5),
        "6 failing objects must share one sleep budget (not 6 * 9s), took {commit_elapsed:?}"
    );

    // Preflight batch replay also shares the single 250ms sleep budget.
    let replay_start = std::time::Instant::now();
    let status = run_libra_command_with_env(
        &["status", "--short"],
        root,
        &[("LIBRA_OBJECT_INDEX_RETRY_BUDGET_MS", "250")],
    );
    let replay_elapsed = replay_start.elapsed();
    assert_cli_success(&status, "status replay with shared 250ms budget");
    assert!(
        replay_elapsed < std::time::Duration::from_secs(5),
        "batch replay must share one sleep budget, took {replay_elapsed:?}"
    );

    let repair_dir = root.join(".libra").join("object-index-repair");
    let markers_before = std::fs::read_dir(&repair_dir)
        .expect("read repair marker dir")
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
        .count();
    assert!(
        markers_before > 0,
        "markers must remain preserved while trigger rejects inserts"
    );

    // Drop the trigger and confirm the next command replays all markers cleanly.
    rt.block_on(set_object_index_write_rejection(root, false));

    let status_ok = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&status_ok, "status replays markers after trigger removed");
    let markers_after = std::fs::read_dir(&repair_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(markers_after, 0, "all markers must replay cleanly");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_metadata_roundtrip() {
    use libra::{
        command::cloud::managed_restore::{
            export_cloud_metadata_projection, restore_cloud_metadata_projection,
        },
        internal::{
            model::reference,
            protocol::namespace::{
                NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn,
                get_namespace_ref_with_conn, parse_namespace,
            },
        },
    };
    use sea_orm::Database;

    // Source repo with a regular commit plus namespaced branch, tag, and HEAD references.
    let src_repo = create_committed_sqlite_repo_via_cli();
    let head = run_libra_command(&["rev-parse", "HEAD"], src_repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let src_db = src_repo.path().join(".libra").join("libra.db");
    let src_conn = Database::connect(format!("sqlite://{}?mode=rw", src_db.display()))
        .await
        .expect("open source sqlite db");
    let ns_simple = parse_namespace("namespace")
        .expect("parse namespace")
        .expect("non-empty");
    let ns_nested = parse_namespace("foo/bar")
        .expect("parse foo/bar")
        .expect("non-empty");
    assert_eq!(
        cas_update_namespace_ref_with_conn(
            &src_conn,
            &ns_simple,
            "refs/heads/main",
            None,
            Some(&head_oid),
        )
        .await
        .expect("insert simple namespace branch ref"),
        NamespaceRefCasOutcome::Applied
    );
    assert_eq!(
        cas_update_namespace_ref_with_conn(
            &src_conn,
            &ns_nested,
            "refs/tags/v1",
            None,
            Some(&head_oid),
        )
        .await
        .expect("insert nested namespace tag ref"),
        NamespaceRefCasOutcome::Applied
    );
    assert_eq!(
        cas_update_namespace_ref_with_conn(&src_conn, &ns_simple, "HEAD", None, Some(&head_oid))
            .await
            .expect("insert simple namespace HEAD ref"),
        NamespaceRefCasOutcome::Applied
    );

    let projected = export_cloud_metadata_projection(&src_conn)
        .await
        .expect("export cloud metadata projection");
    src_conn.close().await.expect("close source conn");

    let projected_models: Vec<reference::Model> =
        serde_json::from_slice(&projected).expect("deserialize projected reference models");
    let find_kind = |name: &str| {
        projected_models
            .iter()
            .find(|m| m.remote.is_none() && m.name.as_deref() == Some(name))
            .map(|m| m.kind.clone())
    };
    assert_eq!(
        find_kind("refs/namespaces/namespace/refs/heads/main"),
        Some(reference::ConfigKind::Branch),
        "namespaced branch ref must be classified as Branch"
    );
    assert_eq!(
        find_kind("refs/namespaces/foo/refs/namespaces/bar/refs/tags/v1"),
        Some(reference::ConfigKind::Tag),
        "namespaced tag ref must be classified as Tag"
    );
    assert_eq!(
        find_kind("refs/namespaces/namespace/HEAD"),
        Some(reference::ConfigKind::Head),
        "namespaced HEAD ref must be classified as Head"
    );

    // Restore into a brand-new empty repository and verify all three namespace refs roundtrip.
    let dst_repo = tempdir().expect("dst repo");
    init_sqlite_repo_via_cli(dst_repo.path());
    let dst_db = dst_repo.path().join(".libra").join("libra.db");
    let dst_conn = Database::connect(format!("sqlite://{}?mode=rw", dst_db.display()))
        .await
        .expect("open dst sqlite db");
    restore_cloud_metadata_projection(&dst_conn, &projected)
        .await
        .expect("restore cloud metadata projection");

    assert_eq!(
        get_namespace_ref_with_conn(&dst_conn, &ns_simple, "refs/heads/main")
            .await
            .expect("read restored simple namespace ref"),
        Some(head_oid.clone())
    );
    assert_eq!(
        get_namespace_ref_with_conn(&dst_conn, &ns_nested, "refs/tags/v1")
            .await
            .expect("read restored nested namespace ref"),
        Some(head_oid.clone())
    );
    assert_eq!(
        get_namespace_ref_with_conn(&dst_conn, &ns_simple, "HEAD")
            .await
            .expect("read restored simple namespace HEAD ref"),
        Some(head_oid.clone())
    );
    dst_conn.close().await.expect("close dst conn");
}
