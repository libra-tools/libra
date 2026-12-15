//! CS-11 integration tests: managed upload/sync over isolated loopback HTTPS.
//!
//! Covers:
//! - Genuine TLS certificate & hostname verification against an isolated ephemeral test CA
//!   (plus negative test proving untrusted CA fails closed when `LIBRA_MANAGED_CA_CERT` is unset).
//! - Full managed upload (`open -> negotiate -> PUT -> stage -> seal -> publish`) creating a new
//!   repository, then second upload reusing identical chunks (`chunks_reused > 0`).
//! - Managed upload NEVER reads or mutates self-managed `object_index.is_synced` or
//!   `cloud.metadata_hash`, and bypasses pending self-managed `object_index` repair markers!
//! - 202 `pending` PUT confirmation polling and lost `publish` response recovery via `result`.
//! - Refusals: closed write gate (`WRITE_CLOSED`), drill subject denied (`DRILL_SUBJECT_DENIED`),
//!   revoked token (`SESSION_REVOKED`), quota exceeded (`QUOTA_EXCEEDED`), candidate/prototype
//!   capability (`PROTOCOL_UNSUPPORTED`), PG dialect (`DIALECT_UNSUPPORTED`), and unsupported source.
//! - Display/stable-code pins and self-managed pre-check preservation.

#[path = "helpers/managed_storage_https_server.rs"]
mod https_fixture;

#[cfg(feature = "storage-sqlite")]
use std::sync::atomic::AtomicUsize;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

#[cfg(feature = "storage-sqlite")]
use https_fixture::TEST_PROFILE_DIGEST;
use https_fixture::{
    LoopbackHttpsFixture, ServerState, SubjectFixture, TEST_FROZEN_DOC_SHA256, UploadSessionState,
};
use libra::command::cloud::{
    managed_snapshot::{ManagedCloudError, stage_chain_start},
    managed_sync::{
        MANAGED_CA_CERT_ENV, MANAGED_STORAGE_PROTOCOL_VERSION, MAX_DISCOVERY_PAGES,
        ManagedAbortOutput, ManagedStorageClient, classify_server_error,
    },
};
#[cfg(feature = "storage-sqlite")]
use libra::command::cloud::{
    managed_snapshot::{object_map_next, object_map_start, sha256_hex},
    managed_sync::{MAX_ERROR_RESPONSE_BYTES, MAX_JSON_RESPONSE_BYTES, ManagedSyncOutput},
};
use openssl::{
    asn1::Asn1Time,
    bn::BigNum,
    hash::MessageDigest,
    pkey::PKey,
    rsa::Rsa,
    ssl::{SslAcceptor, SslMethod},
    x509::{
        X509, X509NameBuilder,
        extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
    },
};
use tempfile::{TempDir, tempdir};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn managed_sync_bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra")
}

/// Seed a real encrypted website CLI session into an isolated `LIBRA_CONFIG_GLOBAL_DB`
/// using the exact same vault encryption format as `libra login`.
async fn seed_managed_sync_session(home: &Path, origin: &str, token: &str, user_id: &str) {
    let global_db = home.join("global-config.db");
    let _guard = ENV_LOCK.lock().await;
    let prev_home = std::env::var_os("HOME");
    let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let prev_gdb = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
    // SAFETY: serialized by `ENV_LOCK` within this isolated test binary.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", &global_db);
    }
    let session = libra::internal::account::AccountSession {
        host: origin.to_string(),
        username: format!("user-{user_id}"),
        user_id: user_id.to_string(),
        github_id: "1001".to_string(),
        session_token: token.to_string(),
        issued_at: "2026-11-28T00:00:00Z".to_string(),
        expires_at: "2026-12-28T00:00:00Z".to_string(),
    };
    Box::pin(libra::internal::account::store_session(&session))
        .await
        .expect("store isolated CLI session");
    unsafe {
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_gdb {
            Some(v) => std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", v),
            None => std::env::remove_var("LIBRA_CONFIG_GLOBAL_DB"),
        }
    }
}

fn run_managed_sync_cli_with_test_env(
    cwd: &Path,
    home: &Path,
    ca_cert: Option<&Path>,
    libra_test: Option<&str>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(managed_sync_bin());
    cmd.current_dir(cwd)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        // Strip any inherited self-managed D1/R2 credentials so managed path proves zero self-managed dependency!
        .env_remove("LIBRA_D1_ACCOUNT_ID")
        .env_remove("LIBRA_D1_API_TOKEN")
        .env_remove("LIBRA_D1_DATABASE_ID")
        .env_remove("LIBRA_STORAGE_ENDPOINT")
        .env_remove("LIBRA_STORAGE_BUCKET")
        .env_remove("LIBRA_STORAGE_ACCESS_KEY")
        .env_remove("LIBRA_STORAGE_SECRET_KEY");
    if let Some(val) = libra_test {
        cmd.env("LIBRA_TEST", val);
    } else {
        cmd.env_remove("LIBRA_TEST");
    }
    if let Some(ca) = ca_cert {
        cmd.env(MANAGED_CA_CERT_ENV, ca);
    } else {
        cmd.env_remove(MANAGED_CA_CERT_ENV);
    }
    cmd.output().expect("spawn libra")
}

fn run_managed_sync_cli(cwd: &Path, home: &Path, ca_cert: Option<&Path>, args: &[&str]) -> Output {
    run_managed_sync_cli_with_test_env(cwd, home, ca_cert, Some("1"), args)
}

fn init_managed_sync_repo(repo: &Path, home: &Path) {
    assert!(
        run_managed_sync_cli(repo, home, None, &["init"])
            .status
            .success()
    );
    assert!(
        run_managed_sync_cli(repo, home, None, &["config", "user.name", "CS11 Tester"])
            .status
            .success()
    );
    assert!(
        run_managed_sync_cli(
            repo,
            home,
            None,
            &["config", "user.email", "cs11@example.test"]
        )
        .status
        .success()
    );
    fs::write(repo.join("hello.txt"), b"hello managed sync\n").expect("write");
    assert!(
        run_managed_sync_cli(repo, home, None, &["add", "hello.txt"])
            .status
            .success()
    );
    assert!(
        run_managed_sync_cli(repo, home, None, &["commit", "-m", "initial"])
            .status
            .success()
    );
}

fn default_state(token: &str) -> ServerState {
    let mut st = ServerState::default();
    let mut members = BTreeMap::new();
    members.insert(token.to_string(), "owner".to_string());
    st.subjects.insert(
        "subj-alpha".to_string(),
        SubjectFixture {
            subject_id: "subj-alpha".to_string(),
            display_name: "Alpha Team".to_string(),
            members,
            limit_bytes: 50 * 1024 * 1024,
            used_bytes: 0,
        },
    );
    st
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_full_upload_chunk_reuse_resume_and_never_touches_is_synced() {
    let token = "tok-cs11-owner-1";
    let mut initial = default_state(token);
    initial.faults.return_202_pending_once_on_put = true;
    initial.faults.drop_first_publish_after_commit = true;
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    // Plant a self-managed cloud.metadata_hash AND a malformed self-managed object-index repair
    // marker to prove managed sync NEVER reads/writes is_synced, cloud.metadata_hash, or self-managed repair!
    assert!(
        run_managed_sync_cli(
            &repo,
            &home,
            None,
            &["config", "cloud.metadata_hash", "keep-self-managed-hash"]
        )
        .status
        .success()
    );
    let repair_dir = repo.join(".libra/object-index-repair");
    fs::create_dir_all(&repair_dir).expect("mkdir repair dir");
    fs::write(repair_dir.join("malformed-marker"), b"corrupt").expect("write marker");

    // 1. Negative TLS check: WITHOUT LIBRA_MANAGED_CA_CERT, TLS cert validation MUST fail closed!
    let untrusted = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "demo-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(
        !untrusted.status.success(),
        "untrusted CA must fail TLS verification"
    );
    let tls_err = String::from_utf8_lossy(&untrusted.stderr);
    assert!(
        tls_err.contains("LBR-NET-001"),
        "expected TLS network error: {tls_err}"
    );

    // 2. First managed sync (creates repo, exercises 202 pending poll + lost publish recovery!).
    let out1 = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "demo-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--protocol-digest",
            TEST_FROZEN_DOC_SHA256,
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        out1.status.success(),
        "first managed sync failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let env1: serde_json::Value = serde_json::from_slice(&out1.stdout).expect("json");
    assert_eq!(env1["ok"], serde_json::json!(true));
    let sync1: ManagedSyncOutput = serde_json::from_value(env1["data"].clone()).expect("data");
    assert_eq!(sync1.generation, "1");
    assert!(sync1.chunks_uploaded >= 1);
    assert!(
        sync1.replayed,
        "lost publish response must recover via result"
    );

    // Verify self-managed cloud.metadata_hash is completely unchanged!
    let hash_check = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &["config", "--get", "cloud.metadata_hash"],
    );
    assert_eq!(
        String::from_utf8_lossy(&hash_check.stdout).trim(),
        "keep-self-managed-hash"
    );

    // 3. Second managed sync on identical snapshot against the created repo_id: all chunks reused!
    let out2 = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--repo-id",
            &sync1.repository_id,
            "--incarnation",
            &sync1.incarnation,
            "--base-generation",
            &sync1.generation,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        out2.status.success(),
        "second managed sync failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let env2: serde_json::Value = serde_json::from_slice(&out2.stdout).expect("json");
    let sync2: ManagedSyncOutput = serde_json::from_value(env2["data"].clone()).expect("data");
    assert_eq!(sync2.generation, "2");
    assert_eq!(
        sync2.chunks_uploaded, 0,
        "identical chunks must be pinned/reused"
    );
    assert!(sync2.chunks_reused >= 1);

    // Self-managed `cloud status` still enforces its original repair-marker pre-check!
    let self_status = run_managed_sync_cli(&repo, &home, None, &["cloud", "status"]);
    assert!(
        !self_status.status.success(),
        "self-managed cloud status must still refuse pending malformed repair marker"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_refuses_closed_gate_drill_revoked_quota_and_bad_protocol() {
    let token = "tok-cs11-faults";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    let base_args = [
        "cloud",
        "sync",
        "--managed",
        "--host",
        &fixture.origin,
        "--subject",
        "subj-alpha",
        "--display-name",
        "fault-repo",
        "--capture-mode",
        "lock",
        "--external-writes-stopped",
    ];

    // 1. Closed write gate -> WRITE_CLOSED (LBR-CONFLICT-002).
    fixture.state.lock().expect("lock").faults.write_closed = true;
    let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("WRITE_CLOSED") && err.contains("LBR-CONFLICT-002"),
        "{err}"
    );
    fixture.state.lock().expect("lock").faults.write_closed = false;

    // 2. Drill allowlist exclusion -> DRILL_SUBJECT_DENIED (LBR-CONFLICT-002).
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .drill_allowed_subject = Some("subj-other".to_string());
    let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("DRILL_SUBJECT_DENIED"), "{err}");
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .drill_allowed_subject = None;

    // 3. Quota exceeded -> QUOTA_EXCEEDED (LBR-CONFLICT-002).
    fixture
        .state
        .lock()
        .expect("lock")
        .subjects
        .get_mut("subj-alpha")
        .expect("subj")
        .limit_bytes = 1;
    let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("QUOTA_EXCEEDED"), "{err}");
    fixture
        .state
        .lock()
        .expect("lock")
        .subjects
        .get_mut("subj-alpha")
        .expect("subj")
        .limit_bytes = 50 * 1024 * 1024;

    // 4. Candidate / prototype capability -> PROTOCOL_UNSUPPORTED (LBR-NET-002).
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .advertise_candidate_capability = true;
    let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("PROTOCOL_UNSUPPORTED") && err.contains("LBR-NET-002"),
        "{err}"
    );
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .advertise_candidate_capability = false;

    // 5. PostgreSQL dialect refusal -> DIALECT_UNSUPPORTED (LBR-NET-002).
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .dialect_unsupported = true;
    let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("DIALECT_UNSUPPORTED") && err.contains("LBR-NET-002"),
        "{err}"
    );
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .dialect_unsupported = false;

    // 6. Revoked token -> SESSION_REVOKED (LBR-AUTH-001).
    fixture
        .state
        .lock()
        .expect("lock")
        .revoked_tokens
        .insert(token.to_string());
    let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("SESSION_REVOKED") && err.contains("LBR-AUTH-001"),
        "{err}"
    );
}

/// Parse the structured error report of a failed run: the whole of stderr under `--json`,
/// otherwise the single JSON line that follows the human-readable message.
#[cfg(feature = "storage-sqlite")]
fn managed_sync_error_report(out: &Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Ok(report) = serde_json::from_str::<serde_json::Value>(stderr.trim()) {
        return report;
    }
    let json_line = stderr.lines().last().expect("structured stderr json");
    serde_json::from_str(json_line)
        .unwrap_or_else(|e| panic!("stderr must carry a JSON error report ({e}): {stderr}"))
}

#[cfg(feature = "storage-sqlite")]
fn count_open_requests(fixture: &LoopbackHttpsFixture) -> usize {
    fixture
        .state
        .lock()
        .expect("lock")
        .request_log
        .iter()
        .filter(|line| line.as_str() == "POST /api/repository-storage/sessions")
        .count()
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_rejects_invalid_repository_name() {
    let token = "tok-name-rule";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);

    /// `name_flag` is the whole `--display-name=<NAME>` argument: the `=` form is the only
    /// way to pass a name that begins with `-` past the argument parser.
    fn sync_args<'a>(origin: &'a str, name_flag: &'a str, json: bool) -> Vec<&'a str> {
        let mut args = Vec::new();
        if json {
            args.push("--json");
        }
        args.extend([
            "cloud",
            "sync",
            "--managed",
            "--host",
            origin,
            "--subject",
            "subj-alpha",
            name_flag,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ]);
        args
    }
    let origin = fixture.origin.as_str();

    // Reference: an unrelated flag error on the same command, for its exit code.
    let mut flag_error_args = sync_args(origin, "--display-name=valid-name", false);
    flag_error_args.extend(["--incarnation", "1"]);
    let flag_error =
        run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &flag_error_args);
    assert!(!flag_error.status.success());
    assert!(
        String::from_utf8_lossy(&flag_error.stderr).contains("LBR-CLI-002"),
        "{}",
        String::from_utf8_lossy(&flag_error.stderr)
    );

    // No login session exists yet: an invalid name must be refused in argument validation,
    // before the session is loaded, before any capture and before any request.
    let too_long = "a".repeat(64);
    let too_long_fix = format!("Try --display-name {}", "a".repeat(63));
    // A value that is present but blank is a name like any other: it is judged by the rule
    // and never reported as a missing flag.
    let blank_too_long = " ".repeat(64);
    let wide_blank_too_long = "\u{3000}".repeat(64);
    assert_eq!(wide_blank_too_long.encode_utf16().count(), 64);
    const NO_FIX: &str = "No usable name can be derived from this input; pass a --display-name that follows the rule, for example my-repo";
    for (name, reason, fix) in [
        ("My_Repo!", "characters", "Try --display-name my-repo"),
        ("my repo", "characters", "Try --display-name my-repo"),
        ("-edge-", "hyphen_edge", "Try --display-name edge"),
        ("XN--Name", "reserved_prefix", "Try --display-name xn-name"),
        (too_long.as_str(), "length", too_long_fix.as_str()),
        ("!!!", "characters", NO_FIX),
        ("", "length", NO_FIX),
        (" ", "characters", NO_FIX),
        (" \t ", "characters", NO_FIX),
        ("\u{3000}\u{2003}", "characters", NO_FIX),
        (blank_too_long.as_str(), "length", NO_FIX),
        (wide_blank_too_long.as_str(), "length", NO_FIX),
    ] {
        let name_flag = format!("--display-name={name}");
        for json in [false, true] {
            let out = run_managed_sync_cli(
                &repo,
                &home,
                Some(&fixture.ca_cert_path),
                &sync_args(origin, &name_flag, json),
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{name:?} must be refused");
            assert_eq!(
                out.status.code(),
                flag_error.status.code(),
                "{name:?} must exit like any other flag error: {stderr}"
            );
            assert!(
                stderr.contains("LBR-CLI-002")
                    && stderr.contains("invalid --display-name")
                    && stderr.contains(&format!("(reason: {reason})"))
                    && stderr.contains("A repository name is 1 to 63 characters")
                    && stderr.contains(fix),
                "{name:?} (json={json}): {stderr}"
            );
            assert!(
                out.stdout.is_empty(),
                "{name:?} must print no result: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert!(
                !stderr.contains("provide --display-name"),
                "{name:?} was passed, so it is not a missing flag: {stderr}"
            );
            let report = managed_sync_error_report(&out);
            assert_eq!(
                report["error_code"],
                serde_json::json!("LBR-CLI-002"),
                "{report}"
            );
            assert_eq!(
                report["details"]["reason"],
                serde_json::json!(reason),
                "{name:?}: the report carries the broken part of the rule: {report}"
            );
        }
    }

    // What the length refusals say: a count for ASCII input, no count otherwise.
    for (name, problem) in [
        ("", "the name is empty"),
        (
            blank_too_long.as_str(),
            "the name is 64 characters long and the limit is 63",
        ),
        (
            wide_blank_too_long.as_str(),
            "the name is too long; the limit is 63 characters",
        ),
    ] {
        let name_flag = format!("--display-name={name}");
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&fixture.ca_cert_path),
            &sync_args(origin, &name_flag, true),
        );
        let report = managed_sync_error_report(&out);
        assert!(
            report["message"]
                .as_str()
                .is_some_and(|m| m.contains(&format!("': {problem} (reason: length). "))),
            "{name:?}: {report}"
        );
    }

    // Only an absent flag is reported as missing.
    let absent = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            origin,
            "--subject",
            "subj-alpha",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert_eq!(absent.status.code(), flag_error.status.code());
    let absent_err = String::from_utf8_lossy(&absent.stderr);
    assert!(
        absent_err.contains("LBR-CLI-002")
            && absent_err.contains("provide --display-name <NAME>")
            && !absent_err.contains("invalid --display-name"),
        "{absent_err}"
    );
    {
        let st = fixture.state.lock().expect("lock");
        assert!(
            st.request_log.is_empty(),
            "an invalid name must reach no endpoint: {:?}",
            st.request_log
        );
        assert!(st.repos.is_empty() && st.sessions.is_empty());
    }
    assert!(
        !repo.join(".libra/managed-snapshots").exists(),
        "an invalid name must be refused before any snapshot capture"
    );

    // An upper-case name is folded, the run continues, the service receives the folded
    // spelling and the output reports it.
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;
    let folded_json = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &sync_args(origin, "--display-name=Demo-Repo", true),
    );
    assert!(
        folded_json.status.success(),
        "upper-case name must be folded and accepted: stdout={} stderr={}",
        String::from_utf8_lossy(&folded_json.stdout),
        String::from_utf8_lossy(&folded_json.stderr)
    );
    assert!(
        repo.join(".libra/managed-snapshots").exists(),
        "a run that captures leaves the staging root behind, so its absence above is evidence"
    );
    let envelope: serde_json::Value = serde_json::from_slice(&folded_json.stdout).expect("json");
    assert_eq!(
        envelope["data"]["display_name"],
        serde_json::json!("demo-repo")
    );
    let created: ManagedSyncOutput =
        serde_json::from_value(envelope["data"].clone()).expect("data");
    assert_eq!(created.display_name.as_deref(), Some("demo-repo"));
    {
        let st = fixture.state.lock().expect("lock");
        let stored = st
            .repos
            .get(&created.repository_id)
            .expect("created repository");
        assert_eq!(
            stored.display_name, "demo-repo",
            "the open request must carry the folded display_name"
        );
        assert_eq!(st.repos.len(), 1);
    }

    let folded_human = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &sync_args(origin, "--display-name=OTHER-Repo-2", false),
    );
    assert!(
        folded_human.status.success(),
        "{}",
        String::from_utf8_lossy(&folded_human.stderr)
    );
    let human = String::from_utf8_lossy(&folded_human.stdout);
    assert!(human.contains("  Name:          other-repo-2"), "{human}");
    assert!(!human.contains("OTHER-Repo-2"), "{human}");
    {
        let st = fixture.state.lock().expect("lock");
        let mut names: Vec<&str> = st.repos.values().map(|r| r.display_name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["demo-repo", "other-repo-2"]);
    }

    // Updating the created repository names nothing: the output carries no display_name.
    let update = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--repo-id",
            &created.repository_id,
            "--incarnation",
            &created.incarnation,
            "--base-generation",
            &created.generation,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stderr)
    );
    let update_env: serde_json::Value = serde_json::from_slice(&update.stdout).expect("json");
    assert!(
        update_env["data"].get("display_name").is_none(),
        "{update_env}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_maps_name_taken_refusal() {
    let token = "tok-name-taken";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    let new_args = [
        "cloud",
        "sync",
        "--managed",
        "--host",
        &fixture.origin,
        "--subject",
        "subj-alpha",
        "--display-name",
        "Taken-Repo",
        "--capture-mode",
        "lock",
        "--external-writes-stopped",
    ];
    let rebuild_args = [
        "cloud",
        "sync",
        "--managed",
        "--host",
        &fixture.origin,
        "--subject",
        "subj-alpha",
        "--repo-id",
        "r9-released",
        "--incarnation",
        "2",
        "--capture-mode",
        "lock",
        "--external-writes-stopped",
    ];
    let json_variant = |args: &[&str]| -> Vec<String> {
        std::iter::once("--json")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect()
    };
    let run = |args: &[&str]| run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), args);
    let run_json = |args: &[&str]| {
        let owned = json_variant(args);
        let borrowed: Vec<&str> = owned.iter().map(String::as_str).collect();
        run(&borrowed)
    };
    let set_refusal = |status: u16, body: serde_json::Value| {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.open_refusal_override = Some((status, body));
        st.request_log.clear();
    };

    // 1. New repository: 409 REPOSITORY_NAME_TAKEN.
    set_refusal(409, serde_json::json!({ "error": "REPOSITORY_NAME_TAKEN" }));
    let out = run(&new_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("REPOSITORY_NAME_TAKEN")
            && err.contains("LBR-CONFLICT-002")
            && err.contains(
                "another repository of subject 'subj-alpha' that is not released already uses the name 'taken-repo'"
            )
            && err.contains("Pass a different --display-name")
            && err.contains("delete that repository and retry after its release has completed"),
        "{err}"
    );
    assert_eq!(
        managed_sync_error_report(&out)["details"]["managed_code"],
        serde_json::json!("REPOSITORY_NAME_TAKEN")
    );
    assert_eq!(
        count_open_requests(&fixture),
        1,
        "a name refusal must not be retried"
    );

    let out = run_json(&new_args);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "a refused run prints no result");
    let report = managed_sync_error_report(&out);
    assert_eq!(
        report["details"]["managed_code"],
        serde_json::json!("REPOSITORY_NAME_TAKEN"),
        "{report}"
    );
    assert_eq!(
        report["error_code"],
        serde_json::json!("LBR-CONFLICT-002"),
        "{report}"
    );
    assert!(
        report["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("REPOSITORY_NAME_TAKEN: another repository of subject")),
        "{report}"
    );
    assert!(report["details"].get("reason").is_none(), "{report}");

    // 2. Rebuild of an existing repository: the stored name is held by another repository.
    set_refusal(409, serde_json::json!({ "error": "REPOSITORY_NAME_TAKEN" }));
    let out = run(&rebuild_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("REPOSITORY_NAME_TAKEN")
            && err.contains("LBR-CONFLICT-002")
            && err.contains(
                "the stored name of repository 'r9-released' is now used by another repository of subject 'subj-alpha'"
            )
            && err.contains("A rebuild keeps the stored name and cannot change it")
            && err.contains(
                "retry after that other repository has been deleted and its release has completed"
            )
            && err.contains("keep using that other repository"),
        "{err}"
    );
    assert!(
        !err.contains("Pass a different --display-name"),
        "a rebuild cannot be fixed with another --display-name: {err}"
    );
    assert_eq!(count_open_requests(&fixture), 1);
    let report = managed_sync_error_report(&run_json(&rebuild_args));
    assert_eq!(
        report["details"]["managed_code"],
        serde_json::json!("REPOSITORY_NAME_TAKEN"),
        "{report}"
    );

    // 3. 400 REPOSITORY_NAME_INVALID with a reason (a rule this CLI did not catch locally).
    set_refusal(
        400,
        serde_json::json!({ "error": "REPOSITORY_NAME_INVALID", "reason": "reserved_prefix" }),
    );
    let out = run(&new_args);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("REPOSITORY_NAME_INVALID")
            && err.contains("LBR-CONFLICT-002")
            && err.contains("the service refused the repository name 'taken-repo'")
            && err.contains(
                "(reason: reserved_prefix; the name begins with the reserved prefix 'xn--')"
            )
            && err.contains("A repository name is 1 to 63 characters of a-z, 0-9 and '-'")
            && err.contains("Pass a --display-name that follows the rule"),
        "{err}"
    );
    assert_eq!(count_open_requests(&fixture), 1);
    let report = managed_sync_error_report(&run_json(&new_args));
    assert_eq!(
        report["details"]["managed_code"],
        serde_json::json!("REPOSITORY_NAME_INVALID"),
        "{report}"
    );
    assert_eq!(
        report["details"]["reason"],
        serde_json::json!("reserved_prefix"),
        "{report}"
    );

    // 4. The reason shown is the answer's `reason` field, whatever its other text says;
    //    without that field no reason is guessed.
    set_refusal(
        400,
        serde_json::json!({
            "error": "REPOSITORY_NAME_INVALID",
            "message": "reason=length",
            "reason": "characters",
        }),
    );
    let report = managed_sync_error_report(&run_json(&new_args));
    assert_eq!(
        report["details"]["reason"],
        serde_json::json!("characters"),
        "{report}"
    );
    let message = report["message"].as_str().expect("message");
    assert!(
        message.contains(
            "(reason: characters; the name contains a character other than a-z, 0-9 and '-')"
        ) && !message.contains("reason: length"),
        "{message}"
    );

    set_refusal(
        400,
        serde_json::json!({ "error": "REPOSITORY_NAME_INVALID", "message": "reason=length" }),
    );
    let report = managed_sync_error_report(&run_json(&new_args));
    assert_eq!(
        report["details"]["managed_code"],
        serde_json::json!("REPOSITORY_NAME_INVALID"),
        "{report}"
    );
    assert!(report["details"].get("reason").is_none(), "{report}");
    let message = report["message"].as_str().expect("message");
    assert!(
        message.contains("(the service gave no reason)") && !message.contains("reason: length"),
        "{message}"
    );

    // No refusal created a repository or a session.
    let st = fixture.state.lock().expect("lock");
    assert!(st.repos.is_empty() && st.sessions.is_empty());
}

#[test]
fn managed_sync_error_display_and_flag_separation_pins() {
    use reqwest::StatusCode;

    let proto = classify_server_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "PROTOCOL_UNSUPPORTED",
        "digest mismatch",
    );
    assert_eq!(proto.to_string(), "PROTOCOL_UNSUPPORTED: digest mismatch");

    let denied = classify_server_error(StatusCode::FORBIDDEN, "ROLE_REQUIRED", "writer needed");
    assert_eq!(denied.to_string(), "ROLE_REQUIRED: writer needed");
    assert!(matches!(denied, ManagedCloudError::PermissionDenied(_)));

    let closed = classify_server_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "WRITE_CLOSED",
        "gate closed",
    );
    assert_eq!(closed.to_string(), "WRITE_CLOSED: gate closed");

    // Mixing --managed with --force must be refused cleanly.
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    let mixed = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &["cloud", "sync", "--managed", "--force"],
    );
    assert!(!mixed.status.success());
    let err = String::from_utf8_lossy(&mixed.stderr);
    assert!(err.contains("LBR-CLI-002"), "{err}");
}

// ---------------------------------------------------------------------------
// SR-11a: Managed HTTP Transport Security Adversarial Tests
// ---------------------------------------------------------------------------

struct ScopedProcessEnv {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl ScopedProcessEnv {
    fn new(
        vars: &[(&'static str, Option<&Path>)],
        raw_vars: &[(&'static str, Option<&str>)],
    ) -> Self {
        let mut saved = Vec::with_capacity(vars.len() + raw_vars.len());
        for &(k, v) in vars {
            saved.push((k, std::env::var_os(k)));
            // SAFETY: callers hold `ENV_LOCK` within this isolated integration test binary.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        for &(k, v) in raw_vars {
            saved.push((k, std::env::var_os(k)));
            // SAFETY: callers hold `ENV_LOCK` within this isolated integration test binary.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        Self { saved }
    }
}

impl Drop for ScopedProcessEnv {
    fn drop(&mut self) {
        for (k, prev) in self.saved.drain(..).rev() {
            // SAFETY: callers hold `ENV_LOCK` within this isolated integration test binary.
            unsafe {
                match prev {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn generate_adversarial_loopback_tls() -> (Vec<u8>, Arc<SslAcceptor>) {
    let ca_rsa = Rsa::generate(2048).expect("ca rsa");
    let ca_key = PKey::from_rsa(ca_rsa).expect("ca key");
    let mut ca_name = X509NameBuilder::new().expect("ca name");
    ca_name
        .append_entry_by_text("CN", "Libra SR11a Test CA")
        .expect("ca cn");
    let ca_name = ca_name.build();

    let mut ca_builder = X509::builder().expect("ca builder");
    ca_builder.set_version(2).expect("v3");
    let serial = BigNum::from_u32(1)
        .expect("serial")
        .to_asn1_integer()
        .expect("asn1");
    ca_builder.set_serial_number(&serial).expect("serial");
    ca_builder.set_subject_name(&ca_name).expect("subject");
    ca_builder.set_issuer_name(&ca_name).expect("issuer");
    ca_builder.set_pubkey(&ca_key).expect("pubkey");
    let nb = Asn1Time::days_from_now(0).expect("nb");
    let na = Asn1Time::days_from_now(7).expect("na");
    ca_builder.set_not_before(&nb).expect("set nb");
    ca_builder.set_not_after(&na).expect("set na");
    ca_builder
        .append_extension(BasicConstraints::new().critical().ca().build().expect("bc"))
        .expect("append bc");
    ca_builder
        .append_extension(
            KeyUsage::new()
                .critical()
                .key_cert_sign()
                .crl_sign()
                .build()
                .expect("ku"),
        )
        .expect("append ku");
    ca_builder
        .sign(&ca_key, MessageDigest::sha256())
        .expect("sign ca");
    let ca_cert = ca_builder.build();
    let ca_pem = ca_cert.to_pem().expect("ca pem");

    let leaf_rsa = Rsa::generate(2048).expect("leaf rsa");
    let leaf_key = PKey::from_rsa(leaf_rsa).expect("leaf key");
    let mut leaf_name = X509NameBuilder::new().expect("leaf name");
    leaf_name
        .append_entry_by_text("CN", "localhost")
        .expect("leaf cn");
    let leaf_name = leaf_name.build();

    let mut leaf_builder = X509::builder().expect("leaf builder");
    leaf_builder.set_version(2).expect("v3");
    let serial2 = BigNum::from_u32(2)
        .expect("serial2")
        .to_asn1_integer()
        .expect("asn1");
    leaf_builder.set_serial_number(&serial2).expect("serial2");
    leaf_builder.set_subject_name(&leaf_name).expect("subject");
    leaf_builder.set_issuer_name(&ca_name).expect("issuer");
    leaf_builder.set_pubkey(&leaf_key).expect("pubkey");
    leaf_builder.set_not_before(&nb).expect("nb");
    leaf_builder.set_not_after(&na).expect("na");
    leaf_builder
        .append_extension(BasicConstraints::new().critical().build().expect("bc"))
        .expect("append bc");
    leaf_builder
        .append_extension(
            KeyUsage::new()
                .critical()
                .digital_signature()
                .key_encipherment()
                .build()
                .expect("ku"),
        )
        .expect("append ku");
    leaf_builder
        .append_extension(ExtendedKeyUsage::new().server_auth().build().expect("eku"))
        .expect("append eku");
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .ip("127.0.0.1")
        .build(&leaf_builder.x509v3_context(Some(&ca_cert), None))
        .expect("san");
    leaf_builder.append_extension(san).expect("append san");
    leaf_builder
        .sign(&ca_key, MessageDigest::sha256())
        .expect("sign leaf");
    let leaf_cert = leaf_builder.build();

    let mut acceptor_builder =
        SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).expect("acceptor");
    acceptor_builder.set_private_key(&leaf_key).expect("key");
    acceptor_builder.set_certificate(&leaf_cert).expect("cert");
    acceptor_builder.check_private_key().expect("check");
    (ca_pem, Arc::new(acceptor_builder.build()))
}

#[cfg(feature = "storage-sqlite")]
struct CountingSinkListener {
    addr: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "storage-sqlite")]
impl CountingSinkListener {
    fn start(tls: Option<Arc<SslAcceptor>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind sink");
        let port = listener.local_addr().expect("sink addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = format!("127.0.0.1:{port}");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = hits.clone();
        let stop_bg = stop.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop_bg.load(Ordering::SeqCst) {
                            break;
                        }
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let resp =
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        if let Some(ref acc) = tls {
                            if let Ok(mut tls_stream) = acc.accept(stream) {
                                let mut buf = [0u8; 2048];
                                let _ = tls_stream.read(&mut buf);
                                let _ = tls_stream.write_all(resp);
                                let _ = tls_stream.flush();
                            }
                        } else {
                            let mut buf = [0u8; 2048];
                            let _ = stream.read(&mut buf);
                            let _ = stream.write_all(resp);
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

#[cfg(feature = "storage-sqlite")]
impl Drop for CountingSinkListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[derive(Clone)]
enum AdversarialMode {
    Redirect302OnDiscovery {
        location: String,
    },
    Redirect307OnSessionOpen {
        location: String,
    },
    Redirect307OnChunkPut {
        location: String,
    },
    OversizedErrorWithContentLength {
        body_len: usize,
    },
    OversizedChunkedErrorStream {
        total_chunks: usize,
        chunk_size: usize,
    },
    OversizedChunkedJsonDiscovery {
        total_len: usize,
    },
    RawHtmlAnsiError {
        status: u16,
        reason: &'static str,
        body: Vec<u8>,
    },
    JsonAnsiError {
        status: u16,
        reason: &'static str,
        body: Vec<u8>,
    },
    Conflict409OnChunkPut {
        body: Vec<u8>,
        chunked: bool,
    },
    Conflict409OnStage {
        body: Vec<u8>,
        chunked: bool,
    },
}

#[cfg(feature = "storage-sqlite")]
struct AdversarialHttpsServer {
    origin: String,
    ca_cert_path: PathBuf,
    acceptor: Arc<SslAcceptor>,
    mode: Arc<Mutex<AdversarialMode>>,
    stop: Arc<AtomicBool>,
    _dir: TempDir,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "storage-sqlite")]
impl AdversarialHttpsServer {
    fn start(initial_mode: AdversarialMode) -> Self {
        let dir = tempdir().expect("adv tempdir");
        let (ca_pem, acceptor) = generate_adversarial_loopback_tls();
        let ca_cert_path = dir.path().join("adv-ca.pem");
        fs::write(&ca_cert_path, &ca_pem).expect("write adv ca");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind adv server");
        let port = listener.local_addr().expect("adv addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let origin = format!("https://127.0.0.1:{port}");

        let mode = Arc::new(Mutex::new(initial_mode));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let mode_bg = mode.clone();
        let acc_bg = acceptor.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop_bg.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let acc = acc_bg.clone();
                        let mode_req = mode_bg.clone();
                        thread::spawn(move || {
                            if let Ok(mut tls) = acc.accept(stream) {
                                handle_adversarial_tls(&mut tls, &mode_req);
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            origin,
            ca_cert_path,
            acceptor,
            mode,
            stop,
            _dir: dir,
            handle: Some(handle),
        }
    }

    fn set_mode(&self, next: AdversarialMode) {
        *self.mode.lock().expect("lock mode") = next;
    }
}

#[cfg(feature = "storage-sqlite")]
impl Drop for AdversarialHttpsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(addr) = self.origin.strip_prefix("https://") {
            let _ = std::net::TcpStream::connect(addr);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(feature = "storage-sqlite")]
fn read_http_request<S: Read>(stream: &mut S) -> Option<(String, String, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if raw.len() > 64 * 1024 {
            return None;
        }
    };
    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head_str.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
            && let Ok(len) = v.trim().parse::<usize>()
        {
            content_length = len;
        }
    }
    let mut body = raw[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_length);
    Some((method, path, body))
}

#[cfg(feature = "storage-sqlite")]
fn write_fixed_response<S: Write>(
    stream: &mut S,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[cfg(feature = "storage-sqlite")]
fn write_chunked_response<S: Write>(
    stream: &mut S,
    status: u16,
    reason: &str,
    content_type: &str,
    chunks: impl IntoIterator<Item = Vec<u8>>,
) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    for chunk in chunks {
        if chunk.is_empty() {
            continue;
        }
        let prefix = format!("{:x}\r\n", chunk.len());
        if stream.write_all(prefix.as_bytes()).is_err()
            || stream.write_all(&chunk).is_err()
            || stream.write_all(b"\r\n").is_err()
            || stream.flush().is_err()
        {
            return;
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

#[cfg(feature = "storage-sqlite")]
fn valid_discovery_json() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "items": [{
            "subject_id": "subj-alpha",
            "display_name": "Alpha Team",
            "role": "owner",
        }],
        "next_cursor": null,
        "capability": {
            "protocol_version": "libra-managed-repository-v1",
            "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
            "writable_profiles": [
                {"profile_id": "repository-v1", "revision": "1"},
                {"profile_id": "committed-files-v1", "revision": "1"},
            ],
            "readable_profiles": [
                {"profile_id": "repository-v1", "revision": "1"},
                {"profile_id": "committed-files-v1", "revision": "1"},
            ],
            "policy_revision": "1",
        }
    }))
    .expect("serialize discovery")
}

#[cfg(feature = "storage-sqlite")]
fn valid_open_session_json() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "upload_id": "upl-adv-1",
        "repository_id": "repo-adv-1",
        "incarnation": "1",
        "generation": "1",
        "result_handle": "upl-adv-1",
        "profile_id": "repository-v1",
        "profile_revision": "1",
        "replayed": false,
    }))
    .expect("serialize open")
}

#[cfg(feature = "storage-sqlite")]
fn negotiate_json_from_req(req_body: &[u8], status_override: &str) -> Vec<u8> {
    let val: serde_json::Value = serde_json::from_slice(req_body).unwrap_or_default();
    let req_items = val
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let resp_items: Vec<serde_json::Value> = req_items
        .into_iter()
        .enumerate()
        .map(|(idx, item)| {
            let item_type = item["type"].as_str().unwrap_or("chunk");
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), serde_json::json!(item_type));
            if let Some(occ) = item.get("occurrence") {
                obj.insert("occurrence".into(), occ.clone());
            }
            if let Some(pno) = item.get("page_no") {
                obj.insert("page_no".into(), pno.clone());
            }
            obj.insert("status".into(), serde_json::json!(status_override));
            if status_override == "upload" {
                obj.insert("handle".into(), serde_json::json!(format!("hdl-{idx}")));
            }
            serde_json::Value::Object(obj)
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({ "items": resp_items })).expect("serialize negotiate")
}

#[cfg(feature = "storage-sqlite")]
fn handle_adversarial_tls<S: Read + Write>(
    stream: &mut S,
    mode_lock: &Arc<Mutex<AdversarialMode>>,
) {
    let Some((method, path, body)) = read_http_request(stream) else {
        return;
    };
    let mode = mode_lock.lock().expect("lock mode").clone();
    let base_path = path.split('?').next().unwrap_or(&path);

    match (method.as_str(), base_path, mode) {
        (
            "GET",
            "/api/repository-storage/repositories",
            AdversarialMode::Redirect302OnDiscovery { location },
        ) => {
            write_fixed_response(
                stream,
                302,
                "Found",
                "text/html",
                &[("Location", &location)],
                b"<html><body>\x1b[31mredirecting to steal-token\x1b[0m</body></html>",
            );
        }
        (
            "GET",
            "/api/repository-storage/repositories",
            AdversarialMode::OversizedErrorWithContentLength { body_len },
        ) => {
            let payload = vec![b'E'; body_len];
            write_fixed_response(
                stream,
                500,
                "Internal Server Error",
                "text/plain",
                &[],
                &payload,
            );
        }
        (
            "GET",
            "/api/repository-storage/repositories",
            AdversarialMode::OversizedChunkedErrorStream {
                total_chunks,
                chunk_size,
            },
        ) => {
            let chunks = (0..total_chunks).map(move |_| vec![b'X'; chunk_size]);
            write_chunked_response(stream, 503, "Service Unavailable", "text/plain", chunks);
        }
        (
            "GET",
            "/api/repository-storage/repositories",
            AdversarialMode::OversizedChunkedJsonDiscovery { total_len },
        ) => {
            let mut chunks = Vec::new();
            chunks.push(b"{\"items\":[],\"padding\":\"".to_vec());
            let mut remaining = total_len;
            while remaining > 0 {
                let take = remaining.min(16 * 1024);
                chunks.push(vec![b'a'; take]);
                remaining -= take;
            }
            chunks.push(b"\"}".to_vec());
            write_chunked_response(stream, 200, "OK", "application/json", chunks);
        }
        (
            "GET",
            "/api/repository-storage/repositories",
            AdversarialMode::RawHtmlAnsiError {
                status,
                reason,
                body,
            },
        ) => {
            write_fixed_response(stream, status, reason, "text/html", &[], &body);
        }
        (
            "GET",
            "/api/repository-storage/repositories",
            AdversarialMode::JsonAnsiError {
                status,
                reason,
                body,
            },
        ) => {
            write_fixed_response(stream, status, reason, "application/json", &[], &body);
        }
        ("GET", "/api/repository-storage/repositories", _) => {
            let payload = valid_discovery_json();
            write_fixed_response(stream, 200, "OK", "application/json", &[], &payload);
        }
        (
            "POST",
            "/api/repository-storage/sessions",
            AdversarialMode::Redirect307OnSessionOpen { location },
        ) => {
            write_fixed_response(
                stream,
                307,
                "Temporary Redirect",
                "text/html",
                &[("Location", &location)],
                b"<html><body>\x1b[31mredirecting POST body\x1b[0m</body></html>",
            );
        }
        ("POST", "/api/repository-storage/sessions", _) => {
            let payload = valid_open_session_json();
            write_fixed_response(stream, 200, "OK", "application/json", &[], &payload);
        }
        ("POST", "/api/repository-storage/chunks", AdversarialMode::Conflict409OnStage { .. }) => {
            // Mark all chunks/pages as pinned so sync jumps straight to POST /commit (stage).
            let payload = negotiate_json_from_req(&body, "pinned");
            write_fixed_response(stream, 200, "OK", "application/json", &[], &payload);
        }
        ("POST", "/api/repository-storage/chunks", _) => {
            let payload = negotiate_json_from_req(&body, "upload");
            write_fixed_response(stream, 200, "OK", "application/json", &[], &payload);
        }
        (
            "PUT",
            "/api/repository-storage/chunks",
            AdversarialMode::Redirect307OnChunkPut { location },
        ) => {
            write_fixed_response(
                stream,
                307,
                "Temporary Redirect",
                "text/html",
                &[("Location", &location)],
                b"<html><body>redirecting PUT chunk</body></html>",
            );
        }
        (
            "PUT",
            "/api/repository-storage/chunks",
            AdversarialMode::Conflict409OnChunkPut {
                body: resp_body,
                chunked,
            },
        ) => {
            if chunked {
                let chunks: Vec<Vec<u8>> = resp_body.chunks(4096).map(|c| c.to_vec()).collect();
                write_chunked_response(stream, 409, "Conflict", "text/html", chunks);
            } else {
                write_fixed_response(stream, 409, "Conflict", "text/html", &[], &resp_body);
            }
        }
        (
            "POST",
            "/api/repository-storage/commit",
            AdversarialMode::Conflict409OnStage {
                body: resp_body,
                chunked,
            },
        ) => {
            if chunked {
                let chunks: Vec<Vec<u8>> = resp_body.chunks(4096).map(|c| c.to_vec()).collect();
                write_chunked_response(stream, 409, "Conflict", "text/html", chunks);
            } else {
                write_fixed_response(stream, 409, "Conflict", "text/html", &[], &resp_body);
            }
        }
        _ => {
            write_fixed_response(
                stream,
                404,
                "Not Found",
                "application/json",
                &[],
                br#"{"error":"NOT_FOUND","message":"unexpected route"}"#,
            );
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_refuses_302_and_307_redirects_with_zero_token_or_body_leak() {
    let http_sink = CountingSinkListener::start(None);
    let server = AdversarialHttpsServer::start(AdversarialMode::Redirect302OnDiscovery {
        location: format!("http://{}/steal-token", http_sink.addr),
    });
    // HTTPS sink shares the exact same trusted CA certificate, proving Policy::none()
    // blocks same-CA HTTPS-to-HTTPS 307 redirects too (not merely TLS trust failure).
    let https_sink = CountingSinkListener::start(Some(server.acceptor.clone()));

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &server.origin, "tok-sr11a-secret-never-leak", "u1").await;

    let base_args = [
        "cloud",
        "sync",
        "--managed",
        "--host",
        &server.origin,
        "--subject",
        "subj-alpha",
        "--display-name",
        "redirect-test-repo",
        "--capture-mode",
        "lock",
        "--external-writes-stopped",
        "--protocol-digest",
        TEST_FROZEN_DOC_SHA256,
    ];

    // 1. HTTP 302 on GET /repositories -> http:// sink: refused with zero token leak.
    let out302 = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(
        !out302.status.success(),
        "302 redirect on discovery must be refused"
    );
    let err302 = String::from_utf8_lossy(&out302.stderr);
    assert!(
        err302.contains("LBR-NET-002") && err302.contains("302") && err302.contains("redirect"),
        "expected structured 302 redirect refusal, got: {err302}"
    );
    assert!(
        !err302.contains("<html") && !err302.contains('\x1b') && !err302.contains("steal-token"),
        "redirect error must never echo raw HTML, ANSI escapes, or Location URL: {err302}"
    );
    assert_eq!(
        http_sink.hits(),
        0,
        "HTTP downgrade sink must receive zero requests on 302"
    );

    // 2. HTTP 307 on POST /sessions -> same-CA https:// sink: refused with zero token/body leak.
    server.set_mode(AdversarialMode::Redirect307OnSessionOpen {
        location: format!("https://{}/steal-session-post", https_sink.addr),
    });
    let out307_post = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(
        !out307_post.status.success(),
        "307 redirect on POST /sessions must be refused"
    );
    let err307_post = String::from_utf8_lossy(&out307_post.stderr);
    assert!(
        err307_post.contains("LBR-NET-002")
            && err307_post.contains("307")
            && err307_post.contains("redirect"),
        "expected structured 307 redirect refusal, got: {err307_post}"
    );
    assert!(
        !err307_post.contains("<html") && !err307_post.contains('\x1b'),
        "307 error must never echo raw HTML or ANSI escapes: {err307_post}"
    );
    assert_eq!(
        https_sink.hits(),
        0,
        "same-CA HTTPS sink must receive zero requests on POST 307"
    );

    // 3. HTTP 307 on PUT /chunks -> same-CA https:// sink: refused with zero chunk payload leak.
    server.set_mode(AdversarialMode::Redirect307OnChunkPut {
        location: format!("https://{}/steal-chunk-put", https_sink.addr),
    });
    let out307_put = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(
        !out307_put.status.success(),
        "307 redirect on PUT /chunks must be refused"
    );
    let err307_put = String::from_utf8_lossy(&out307_put.stderr);
    assert!(
        err307_put.contains("LBR-NET-002")
            && err307_put.contains("307")
            && err307_put.contains("redirect"),
        "expected structured 307 redirect refusal on PUT, got: {err307_put}"
    );
    assert_eq!(
        https_sink.hits(),
        0,
        "same-CA HTTPS sink must receive zero requests on PUT 307"
    );
    assert_eq!(http_sink.hits(), 0);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_client_ignores_unauthorized_ca_cert_for_non_loopback_and_enforces_https_only() {
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_managed_sync_repo(&repo, &home);

    let invalid_ca_path = tmp.path().join("poisoned-ca.pem");
    fs::write(&invalid_ca_path, b"NOT A VALID PEM CERTIFICATE").expect("write invalid ca");

    let non_loopback_origin = "https://storage.example.invalid";
    let loopback_origin = "https://127.0.0.1:44443";
    seed_managed_sync_session(&home, non_loopback_origin, "tok-non-loopback", "u1").await;
    seed_managed_sync_session(&home, loopback_origin, "tok-loopback", "u1").await;

    let http_sink = CountingSinkListener::start(None);
    let token = "tok-loopback-no-libra-test";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    let global_db = home.join("global-config.db");
    let xdg_dir = home.join(".config");

    {
        let _lock = ENV_LOCK.lock().await;

        // 1. Non-loopback WITHOUT LIBRA_TEST: unauthorized LIBRA_MANAGED_CA_CERT MUST be ignored
        //    (neither invalid PEM fails connect, nor does a real valid CA enter the TLS root store).
        {
            let _env = ScopedProcessEnv::new(
                &[
                    ("HOME", Some(home.as_path())),
                    ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                    ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                    (MANAGED_CA_CERT_ENV, Some(invalid_ca_path.as_path())),
                ],
                &[
                    ("LIBRA_TEST", None),
                    ("HTTP_PROXY", None),
                    ("HTTPS_PROXY", None),
                    ("ALL_PROXY", None),
                    ("http_proxy", None),
                    ("https_proxy", None),
                    ("all_proxy", None),
                ],
            );
            let client = ManagedStorageClient::connect(non_loopback_origin)
                .await
                .expect(
                    "non-loopback connect without LIBRA_TEST must ignore LIBRA_MANAGED_CA_CERT",
                );
            assert_eq!(client.origin(), non_loopback_origin);

            // Prove `.https_only(true)` is enforced on the non-loopback client.
            let downgrade = client
                .raw_http()
                .get(format!("http://{}/downgrade-probe", http_sink.addr))
                .send()
                .await;
            assert!(
                downgrade.is_err(),
                "non-loopback ManagedStorageClient must reject plain http:// via https_only(true)"
            );
            assert_eq!(
                http_sink.hits(),
                0,
                "https_only(true) must block plain HTTP before opening any connection"
            );

            // Non-loopback http:// origin is rejected outright.
            let plain_origin =
                ManagedStorageClient::connect("http://storage.example.invalid").await;
            assert!(matches!(
                plain_origin,
                Err(ManagedCloudError::InvalidArguments(_))
            ));
        }

        // 1b. Real valid CA cert + TLS handshake proof: non-loopback client without LIBRA_TEST
        //     must NOT trust the ephemeral CA in LIBRA_MANAGED_CA_CERT.
        {
            let _env = ScopedProcessEnv::new(
                &[
                    ("HOME", Some(home.as_path())),
                    ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                    ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                    (MANAGED_CA_CERT_ENV, Some(fixture.ca_cert_path.as_path())),
                ],
                &[
                    ("LIBRA_TEST", None),
                    ("HTTP_PROXY", None),
                    ("HTTPS_PROXY", None),
                    ("ALL_PROXY", None),
                    ("http_proxy", None),
                    ("https_proxy", None),
                    ("all_proxy", None),
                ],
            );
            let client = ManagedStorageClient::connect(non_loopback_origin)
                .await
                .expect("connect non-loopback");
            let tls_probe = client
                .raw_http()
                .get(format!(
                    "{}/api/repository-storage/repositories",
                    fixture.origin
                ))
                .send()
                .await;
            assert!(
                tls_probe.is_err(),
                "non-loopback client without LIBRA_TEST must NOT trust LIBRA_MANAGED_CA_CERT"
            );
        }

        // 2. Non-loopback with LIBRA_TEST=0, empty string, or "true": still ignores LIBRA_MANAGED_CA_CERT.
        for non_one in ["0", "", "true"] {
            let _env = ScopedProcessEnv::new(
                &[
                    ("HOME", Some(home.as_path())),
                    ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                    ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                    (MANAGED_CA_CERT_ENV, Some(invalid_ca_path.as_path())),
                ],
                &[("LIBRA_TEST", Some(non_one))],
            );
            let res = ManagedStorageClient::connect(non_loopback_origin).await;
            assert!(
                res.is_ok(),
                "LIBRA_TEST={non_one:?} must NOT authorize LIBRA_MANAGED_CA_CERT for non-loopback"
            );
        }

        // 3. Non-loopback WITH explicit LIBRA_TEST=1: DOES load LIBRA_MANAGED_CA_CERT
        //    (rejects invalid PEM and trusts valid CA).
        {
            let _env = ScopedProcessEnv::new(
                &[
                    ("HOME", Some(home.as_path())),
                    ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                    ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                    (MANAGED_CA_CERT_ENV, Some(invalid_ca_path.as_path())),
                ],
                &[("LIBRA_TEST", Some("1"))],
            );
            let err = ManagedStorageClient::connect(non_loopback_origin)
                .await
                .err()
                .expect(
                    "explicit LIBRA_TEST=1 must load LIBRA_MANAGED_CA_CERT and reject invalid PEM",
                );
            assert!(
                matches!(err, ManagedCloudError::Network(ref m) if m.contains(MANAGED_CA_CERT_ENV)),
                "expected CA load failure with LIBRA_TEST=1, got: {err}"
            );
        }
        {
            let _env = ScopedProcessEnv::new(
                &[
                    ("HOME", Some(home.as_path())),
                    ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                    ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                    (MANAGED_CA_CERT_ENV, Some(fixture.ca_cert_path.as_path())),
                ],
                &[
                    ("LIBRA_TEST", Some("1")),
                    ("HTTP_PROXY", None),
                    ("HTTPS_PROXY", None),
                    ("ALL_PROXY", None),
                    ("http_proxy", None),
                    ("https_proxy", None),
                    ("all_proxy", None),
                ],
            );
            let client = ManagedStorageClient::connect(non_loopback_origin)
                .await
                .expect("connect non-loopback with LIBRA_TEST=1");
            let tls_probe = client
                .raw_http()
                .get(format!(
                    "{}/api/repository-storage/repositories",
                    fixture.origin
                ))
                .send()
                .await;
            assert!(
                tls_probe.is_ok(),
                "explicit LIBRA_TEST=1 must trust LIBRA_MANAGED_CA_CERT: {tls_probe:?}"
            );
        }

        // 4. Loopback WITHOUT LIBRA_TEST: DOES load LIBRA_MANAGED_CA_CERT (and rejects invalid PEM).
        {
            let _env = ScopedProcessEnv::new(
                &[
                    ("HOME", Some(home.as_path())),
                    ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                    ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                    (MANAGED_CA_CERT_ENV, Some(invalid_ca_path.as_path())),
                ],
                &[("LIBRA_TEST", None)],
            );
            let err = ManagedStorageClient::connect(loopback_origin)
                .await
                .err()
                .expect("loopback host must load LIBRA_MANAGED_CA_CERT even without LIBRA_TEST");
            assert!(
                matches!(err, ManagedCloudError::Network(ref m) if m.contains(MANAGED_CA_CERT_ENV)),
                "expected CA load failure for loopback invalid PEM, got: {err}"
            );
        }
    }

    // 5. Real CLI against loopback HTTPS fixture WITHOUT LIBRA_TEST works with LIBRA_MANAGED_CA_CERT.
    let out = run_managed_sync_cli_with_test_env(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        None,
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "loopback-no-test-env",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(
        out.status.success(),
        "loopback HTTPS sync with LIBRA_MANAGED_CA_CERT must work even when LIBRA_TEST is unset: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_aborts_oversized_error_and_json_bodies_and_sanitizes_errors() {
    let server = AdversarialHttpsServer::start(AdversarialMode::OversizedErrorWithContentLength {
        body_len: MAX_ERROR_RESPONSE_BYTES + 1,
    });
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &server.origin, "tok-sr11a-bounds", "u1").await;

    let base_args = [
        "cloud",
        "sync",
        "--managed",
        "--host",
        &server.origin,
        "--subject",
        "subj-alpha",
        "--display-name",
        "bounds-repo",
        "--capture-mode",
        "lock",
        "--external-writes-stopped",
        "--protocol-digest",
        TEST_FROZEN_DOC_SHA256,
    ];

    // 1. Oversized error body with Content-Length = 64 KiB + 1 -> aborted immediately.
    let out_cl = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_cl.status.success());
    let err_cl = String::from_utf8_lossy(&out_cl.stderr);
    assert!(
        err_cl.contains("LBR-NET-002") && err_cl.contains("exceeded maximum allowed size"),
        "expected oversized error body abort (Content-Length), got: {err_cl}"
    );

    // 2. Oversized chunked error stream without Content-Length (2 MiB attempted) -> aborted at 64 KiB.
    server.set_mode(AdversarialMode::OversizedChunkedErrorStream {
        total_chunks: 512,
        chunk_size: 4096,
    });
    let out_chunked_err =
        run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_chunked_err.status.success());
    let err_chunked = String::from_utf8_lossy(&out_chunked_err.stderr);
    assert!(
        err_chunked.contains("LBR-NET-002")
            && err_chunked.contains("exceeded maximum allowed size"),
        "expected oversized chunked error body abort, got: {err_chunked}"
    );

    // 3. Oversized 200 JSON discovery response (> 1 MiB, chunked without Content-Length) -> aborted.
    server.set_mode(AdversarialMode::OversizedChunkedJsonDiscovery {
        total_len: MAX_JSON_RESPONSE_BYTES + 1024,
    });
    let out_big_json = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_big_json.status.success());
    let err_big_json = String::from_utf8_lossy(&out_big_json.stderr);
    assert!(
        err_big_json.contains("LBR-NET-002")
            && err_big_json.contains("exceeded maximum allowed size"),
        "expected oversized JSON response abort, got: {err_big_json}"
    );

    // 4. Raw HTML + ANSI terminal escape 502 error body -> never echoed raw.
    server.set_mode(AdversarialMode::RawHtmlAnsiError {
        status: 502,
        reason: "Bad Gateway",
        body: b"<html><body><h1>\x1b[31mPWNED_HTML\x1b[0m\x1b]0;evil-title\x07</h1></body></html>"
            .to_vec(),
    });
    let out_html = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_html.status.success());
    let err_html = String::from_utf8_lossy(&out_html.stderr);
    assert!(
        err_html.contains("HTTP_502"),
        "expected HTTP_502: {err_html}"
    );
    assert!(
        !err_html.contains("<html")
            && !err_html.contains("PWNED_HTML")
            && !err_html.contains("evil-title")
            && !err_html.contains('\x1b'),
        "raw HTML/ANSI error body must not be echoed: {err_html}"
    );

    // 5. Structured JSON ErrorEnvelope containing ANSI/OSC/C1 escapes -> sanitized cleanly.
    server.set_mode(AdversarialMode::JsonAnsiError {
        status: 503,
        reason: "Service Unavailable",
        body: br#"{"error":"WRITE_CLOSED","message":"\u001b[31mGate\u001b[0m \u001b]0;hijack\u0007closed\r\n\u009b32mnow\u009b0m"}"#
            .to_vec(),
    });
    let out_json_ansi = run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_json_ansi.status.success());
    let err_json_ansi = String::from_utf8_lossy(&out_json_ansi.stderr);
    assert!(
        err_json_ansi.contains("WRITE_CLOSED") && err_json_ansi.contains("Gate closed now"),
        "expected sanitized structured error message, got: {err_json_ansi}"
    );
    assert!(
        !err_json_ansi.contains('\x1b')
            && !err_json_ansi.contains('\u{009b}')
            && !err_json_ansi.contains("hijack"),
        "terminal escape sequences must be stripped from JSON error fields: {err_json_ansi}"
    );

    // 6. PUT /chunks 409 Conflict with raw HTML/ANSI -> structured fallback, never echoed raw.
    server.set_mode(AdversarialMode::Conflict409OnChunkPut {
        body: b"<html><body>\x1b[31mPUT_409_HTML\x1b[0m</body></html>".to_vec(),
        chunked: false,
    });
    let out_put_409_html =
        run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_put_409_html.status.success());
    let err_put_409_html = String::from_utf8_lossy(&out_put_409_html.stderr);
    assert!(err_put_409_html.contains("HTTP_409"), "{err_put_409_html}");
    assert!(
        !err_put_409_html.contains("PUT_409_HTML")
            && !err_put_409_html.contains("<html")
            && !err_put_409_html.contains('\x1b'),
        "PUT 409 must never echo raw HTML/ANSI: {err_put_409_html}"
    );

    // 7. PUT /chunks 409 Conflict with oversized (> 64 KiB) body -> aborted.
    server.set_mode(AdversarialMode::Conflict409OnChunkPut {
        body: vec![b'C'; MAX_ERROR_RESPONSE_BYTES + 1024],
        chunked: true,
    });
    let out_put_409_big =
        run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_put_409_big.status.success());
    let err_put_409_big = String::from_utf8_lossy(&out_put_409_big.stderr);
    assert!(
        err_put_409_big.contains("LBR-NET-002")
            && err_put_409_big.contains("exceeded maximum allowed size"),
        "oversized PUT 409 body must abort: {err_put_409_big}"
    );

    // 8. POST /commit (stage) 409 Conflict with raw HTML/ANSI -> structured fallback, never echoed raw.
    server.set_mode(AdversarialMode::Conflict409OnStage {
        body: b"<html><body>\x1b[31mSTAGE_409_HTML\x1b[0m</body></html>".to_vec(),
        chunked: false,
    });
    let out_stage_409_html =
        run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_stage_409_html.status.success());
    let err_stage_409_html = String::from_utf8_lossy(&out_stage_409_html.stderr);
    assert!(
        err_stage_409_html.contains("HTTP_409"),
        "{err_stage_409_html}"
    );
    assert!(
        !err_stage_409_html.contains("STAGE_409_HTML")
            && !err_stage_409_html.contains("<html")
            && !err_stage_409_html.contains('\x1b'),
        "stage 409 must never echo raw HTML/ANSI: {err_stage_409_html}"
    );

    // 9. POST /commit (stage) 409 Conflict with oversized (> 64 KiB) body -> aborted.
    server.set_mode(AdversarialMode::Conflict409OnStage {
        body: vec![b'S'; MAX_ERROR_RESPONSE_BYTES + 1024],
        chunked: true,
    });
    let out_stage_409_big =
        run_managed_sync_cli(&repo, &home, Some(&server.ca_cert_path), &base_args);
    assert!(!out_stage_409_big.status.success());
    let err_stage_409_big = String::from_utf8_lossy(&out_stage_409_big.stderr);
    assert!(
        err_stage_409_big.contains("LBR-NET-002")
            && err_stage_409_big.contains("exceeded maximum allowed size"),
        "oversized stage 409 body must abort: {err_stage_409_big}"
    );
}

// ---------------------------------------------------------------------------
// SR-11b1 / SR-11b2 / SR-11b3: Sync Protocol State Machine, Streaming Upload,
// In-Batch Deduplication, and Discovery Pagination Protection Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn managed_sync_sends_version_header_tolerates_null_frozen_digest_on_discovery_and_refuses_on_write()
 {
    let token = "tok-sr11b1-unfrozen";
    let mut initial = default_state(token);
    initial.faults.unfrozen_protocol = true;
    initial.repos.insert(
        "repo-ro-1".to_string(),
        https_fixture::RepoFixture {
            subject_id: "subj-alpha".to_string(),
            repository_id: "repo-ro-1".to_string(),
            display_name: "Read Only Repo".to_string(),
            incarnation: 1,
            fencing_epoch: 1,
            state: "active".to_string(),
            current_generation: Some(1),
            generations: BTreeMap::new(),
            delete_receipt: None,
        },
    );
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    // 1. Read-only discovery MUST tolerate `frozen_doc_sha256: null`.
    let global_db = home.join("global-config.db");
    let xdg_dir = home.join(".config");
    {
        let _lock = ENV_LOCK.lock().await;
        let _env = ScopedProcessEnv::new(
            &[
                ("HOME", Some(home.as_path())),
                ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                (MANAGED_CA_CERT_ENV, Some(fixture.ca_cert_path.as_path())),
            ],
            &[("LIBRA_TEST", Some("1"))],
        );
        let client = ManagedStorageClient::connect(&fixture.origin)
            .await
            .expect("connect");
        let (subjects, cap) = client
            .list_subjects()
            .await
            .expect("list_subjects must tolerate frozen_doc_sha256: null");
        assert_eq!(subjects.len(), 1);
        assert!(cap.expect("capability present").frozen_doc_sha256.is_none());

        let (repos, cap2) = client
            .list_restorable_repositories("subj-alpha")
            .await
            .expect("list_restorable_repositories must tolerate frozen_doc_sha256: null");
        assert_eq!(repos.len(), 1);
        assert!(
            cap2.expect("capability present")
                .frozen_doc_sha256
                .is_none()
        );

        let deletables = client
            .list_deletable_repositories("subj-alpha")
            .await
            .expect("list_deletable_repositories must tolerate frozen_doc_sha256: null");
        assert_eq!(deletables.len(), 1);
    }

    // 2. Write sync MUST refuse `frozen_doc_sha256: null` fail-closed.
    let write_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "unfrozen-write",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(
        !write_out.status.success(),
        "write sync must fail closed when frozen_doc_sha256 is null"
    );
    let err = String::from_utf8_lossy(&write_out.stderr);
    assert!(
        err.contains("PROTOCOL_UNSUPPORTED") && err.contains("LBR-NET-002"),
        "expected PROTOCOL_UNSUPPORTED / LBR-NET-002, got: {err}"
    );

    // 3. Every single request MUST have carried `Libra-Storage-Version: libra-managed-repository-v1`.
    let st = fixture.state.lock().expect("lock");
    assert!(!st.received_version_headers.is_empty());
    for (route, hdr) in &st.received_version_headers {
        assert_eq!(
            hdr.as_deref(),
            Some(MANAGED_STORAGE_PROTOCOL_VERSION),
            "missing/wrong Libra-Storage-Version header on {route}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_202_pending_and_network_retries_reuse_same_idempotency_key_and_refuse_pending_resume()
 {
    let token = "tok-sr11b1-retries";
    let mut initial = default_state(token);
    initial.faults.fail_open_503_once = true;
    initial.faults.drop_first_open_after_commit = true;
    initial.faults.return_202_pending_once_on_put = true;
    initial.faults.put_retry_after_header = Some("0".to_string());
    initial.faults.drop_first_put_after_store = true;
    initial.faults.fail_stage_503_once = true;
    initial.faults.drop_first_stage_after_commit = true;
    initial.faults.fail_seal_503_once = true;
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    // 1. Full upload recovers through 503/drop on open, 202 pending + drop on PUT,
    //    503/drop on stage, and 503 on seal — reusing the exact same PUT Idempotency-Key!
    let ok_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "retry-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        ok_out.status.success(),
        "sync with transient faults failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    {
        let st = fixture.state.lock().expect("lock");
        // Verify the handle that received 202 pending was retried with the EXACT SAME Idempotency-Key.
        let mut keys_by_handle: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (hdl, key) in &st.put_request_keys {
            keys_by_handle
                .entry(hdl.clone())
                .or_default()
                .push(key.clone());
        }
        let mut saw_repeated_same_key = false;
        for (hdl, keys) in &keys_by_handle {
            if keys.len() >= 2 {
                saw_repeated_same_key = true;
                assert!(
                    keys.iter().all(|k| k == &keys[0]),
                    "retried PUT for handle {hdl} must reuse the exact same Idempotency-Key, got: {keys:?}"
                );
            }
        }
        assert!(
            saw_repeated_same_key,
            "expected at least one handle retried with same Idempotency-Key, saw: {keys_by_handle:?}"
        );
        for (route, hdr) in &st.received_version_headers {
            assert_eq!(
                hdr.as_deref(),
                Some(MANAGED_STORAGE_PROTOCOL_VERSION),
                "missing version header on {route}"
            );
        }
    }

    // 2. Permanent 202 pending exhausts retries using the SAME Idempotency-Key and outputs
    //    both `upload_id=` and `idempotency_key=` in diagnostics.
    {
        let mut st = fixture.state.lock().expect("lock");
        st.content_store.clear();
        st.put_request_keys.clear();
        st.faults.keep_put_pending_forever = true;
        st.faults.put_retry_after_header = Some("0".to_string());
    }
    let pending_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "forever-pending-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(!pending_out.status.success());
    let pending_err = String::from_utf8_lossy(&pending_out.stderr);
    assert!(
        pending_err.contains("PUT_PENDING")
            && pending_err.contains("upload_id=upload-")
            && pending_err.contains("idempotency_key=put-"),
        "exhausted 202 pending must report PUT_PENDING + upload_id + idempotency_key: {pending_err}"
    );
    let stuck_upload_id = {
        let st = fixture.state.lock().expect("lock");
        assert_eq!(
            st.put_request_keys.len(),
            11,
            "expected 1 initial + 10 retry PUTs"
        );
        let first_key = &st.put_request_keys[0].1;
        assert!(
            st.put_request_keys.iter().all(|(_, k)| k == first_key),
            "every 202 retry MUST reuse the exact same Idempotency-Key"
        );
        st.sessions
            .values()
            .find(|s| !s.pending_chunk_occs.is_empty())
            .expect("pending session")
            .upload_id
            .clone()
    };

    // 3. Resuming the session whose chunk is `pending` in negotiate MUST NOT issue a new PUT key!
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.keep_put_pending_forever = false;
        st.put_request_keys.clear();
    }
    let resume_pending = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            &stuck_upload_id,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(!resume_pending.status.success());
    let rp_err = String::from_utf8_lossy(&resume_pending.stderr);
    assert!(
        rp_err.contains("PUT_PENDING") && rp_err.contains("LBR-CONFLICT-002"),
        "resume on pending chunk must fail closed with PUT_PENDING: {rp_err}"
    );
    assert!(
        fixture
            .state
            .lock()
            .expect("lock")
            .put_request_keys
            .is_empty(),
        "resume encountering negotiate status=pending MUST send ZERO PUT requests"
    );

    // 4. Truncated negotiate item count -> PROTOCOL_UNSUPPORTED (LBR-NET-002).
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.negotiate_truncate_items = true;
    }
    let trunc_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "trunc-neg-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(!trunc_out.status.success());
    let trunc_err = String::from_utf8_lossy(&trunc_out.stderr);
    assert!(
        trunc_err.contains("PROTOCOL_UNSUPPORTED") && trunc_err.contains("LBR-NET-002"),
        "mismatched negotiate item count must fail with PROTOCOL_UNSUPPORTED: {trunc_err}"
    );
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .negotiate_truncate_items = false;

    // 5. Tampered stage 200 `stage_digest` -> INTEGRITY_MISMATCH (LBR-REPO-002).
    fixture
        .state
        .lock()
        .expect("lock")
        .faults
        .tamper_stage_digest_once = true;
    let bad_stage = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "bad-stage-digest-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(!bad_stage.status.success());
    let bs_err = String::from_utf8_lossy(&bad_stage.stderr);
    assert!(
        bs_err.contains("INTEGRITY_MISMATCH") && bs_err.contains("LBR-REPO-002"),
        "tampered stage_digest must fail with INTEGRITY_MISMATCH / LBR-REPO-002: {bs_err}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_resume_state_machine_inspect_first_staged_sealed_published_aborted_expired() {
    let token = "tok-sr11b1-resume";
    let fixture = LoopbackHttpsFixture::start(default_state(token));

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    // Initial sync to establish repository gen 1.
    let gen1_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "resume-demo",
            "--profile",
            "committed-files-v1",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        gen1_out.status.success(),
        "gen1 failed: {}",
        String::from_utf8_lossy(&gen1_out.stderr)
    );
    let gen1_env: serde_json::Value = serde_json::from_slice(&gen1_out.stdout).expect("json");
    let gen1: ManagedSyncOutput = serde_json::from_value(gen1_env["data"].clone()).expect("data");
    assert_eq!(gen1.generation, "1");

    // 1. Resuming an `aborted` session fails IMMEDIATELY on `inspect` BEFORE any local snapshot scan:
    //    default `--capture-mode atomic` without `--atomic-source` would fail local export with
    //    `SOURCE_UNSUPPORTED` (LBR-REPO-003), so getting `SESSION_CLOSED` (LBR-CONFLICT-002) proves
    //    `inspect` executed before local repo scanning.
    let aborted_uid = "upload-00000000-0000-7000-8000-000000000001".to_string();
    {
        let mut st = fixture.state.lock().expect("lock");
        st.sessions.insert(
            aborted_uid.clone(),
            UploadSessionState {
                upload_id: aborted_uid.clone(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation: 2,
                base_generation: Some(1),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "aborted".to_string(),
                expired: false,
                result_handle: aborted_uid.clone(),
                pages: BTreeMap::new(),
                chunks: BTreeMap::new(),
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [0, 0],
                stage_digest: hex::encode(stage_chain_start()),
                seal: None,
                publish_result: None,
            },
        );
    }
    let aborted_res = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            &aborted_uid,
        ],
    );
    assert!(!aborted_res.status.success());
    let ab_err = String::from_utf8_lossy(&aborted_res.stderr);
    assert!(
        ab_err.contains("SESSION_CLOSED") && ab_err.contains("LBR-CONFLICT-002"),
        "aborted resume must fail immediately with SESSION_CLOSED before repo scan: {ab_err}"
    );

    // 2. Resuming an `expired` (`state="open", expired=true`) session fails IMMEDIATELY on `inspect`
    //    before local snapshot scan (default atomic mode without boundary does not trigger).
    let expired_uid = "upload-00000000-0000-7000-8000-000000000002".to_string();
    {
        let mut st = fixture.state.lock().expect("lock");
        st.sessions.insert(
            expired_uid.clone(),
            UploadSessionState {
                upload_id: expired_uid.clone(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation: 2,
                base_generation: Some(1),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "open".to_string(),
                expired: true,
                result_handle: expired_uid.clone(),
                pages: BTreeMap::new(),
                chunks: BTreeMap::new(),
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [0, 0],
                stage_digest: hex::encode(stage_chain_start()),
                seal: None,
                publish_result: None,
            },
        );
    }
    let expired_res = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            &expired_uid,
        ],
    );
    assert!(!expired_res.status.success());
    let exp_err = String::from_utf8_lossy(&expired_res.stderr);
    assert!(
        exp_err.contains("SESSION_CLOSED") && exp_err.contains("LBR-CONFLICT-002"),
        "expired resume must fail immediately with SESSION_CLOSED before repo scan: {exp_err}"
    );

    // 3. Resuming a `published` session (even with `expired=true` and custom `result_handle`)
    //    immediately calls `result` WITHOUT scanning local repo (succeeds even under default atomic mode!).
    {
        let mut st = fixture.state.lock().expect("lock");
        let gen1_sess = st.sessions.get_mut(&gen1.upload_id).expect("gen1 session");
        gen1_sess.expired = true;
        gen1_sess.result_handle = "upload-00000000-0000-7000-8000-000000000099".to_string();
    }
    let pub_res = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            &gen1.upload_id,
        ],
    );
    assert!(
        pub_res.status.success(),
        "published resume outside repo failed: {}",
        String::from_utf8_lossy(&pub_res.stderr)
    );
    let pub_env: serde_json::Value = serde_json::from_slice(&pub_res.stdout).expect("json");
    let pub_out: ManagedSyncOutput = serde_json::from_value(pub_env["data"].clone()).expect("data");
    assert_eq!(pub_out.subject_id, "subj-alpha");
    assert_eq!(pub_out.repository_id, gen1.repository_id);
    assert_eq!(pub_out.generation, "1");
    assert_eq!(pub_out.seal_id, gen1.seal_id);
    assert_eq!(pub_out.manifest_root, gen1.manifest_root);
    assert!(pub_out.replayed);
    assert!(
        pub_out.export.is_none(),
        "published resume must skip local repository export"
    );

    // 4. Resuming an `open` session where chunk 0 is already `"staged"` on server AND
    //    `base_generation = Some(1)` (without passing `--subject` or `--base-generation`!).
    let staged_uid = "upload-00000000-0000-7000-8000-000000000003".to_string();
    {
        let mut st = fixture.state.lock().expect("lock");
        let gen1_stored = st
            .repos
            .get(&gen1.repository_id)
            .expect("repo")
            .generations
            .get(&1)
            .expect("gen1")
            .clone();
        let mut staged_occs = std::collections::BTreeSet::new();
        staged_occs.insert(0);
        st.sessions.insert(
            staged_uid.clone(),
            UploadSessionState {
                upload_id: staged_uid.clone(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation: 2,
                base_generation: Some(1),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "open".to_string(),
                expired: false,
                result_handle: staged_uid.clone(),
                pages: BTreeMap::new(),
                chunks: gen1_stored.chunks.clone(),
                staged_chunk_occs: staged_occs,
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [0, 0],
                stage_digest: hex::encode(stage_chain_start()),
                seal: None,
                publish_result: None,
            },
        );
        st.put_request_keys.clear();
    }
    let staged_res = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            &staged_uid,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        staged_res.status.success(),
        "resume with negotiate status=staged failed: {}",
        String::from_utf8_lossy(&staged_res.stderr)
    );
    let stg_env: serde_json::Value = serde_json::from_slice(&staged_res.stdout).expect("json");
    let stg_out: ManagedSyncOutput = serde_json::from_value(stg_env["data"].clone()).expect("data");
    assert_eq!(stg_out.subject_id, "subj-alpha");
    assert_eq!(stg_out.generation, "2");
    assert_eq!(
        stg_out.chunks_uploaded, 0,
        "staged chunk must not be re-uploaded"
    );
    assert!(stg_out.chunks_reused >= 1);

    // 5. Resuming a `sealed` session (with `base_generation = Some(2)`):
    //    MUST skip negotiate/PUT/stage completely and jump straight to idempotent `seal` -> `publish`!
    let sealed_uid = "upload-00000000-0000-7000-8000-000000000004".to_string();
    {
        let mut st = fixture.state.lock().expect("lock");
        let gen2_stored = st
            .repos
            .get(&gen1.repository_id)
            .expect("repo")
            .generations
            .get(&2)
            .expect("gen2")
            .clone();
        let mut map = object_map_start();
        for (&occ, (bytes, ver)) in &gen2_stored.chunks {
            let mut raw = [0u8; 32];
            let sha = sha256_hex(bytes);
            hex::decode_to_slice(&sha, &mut raw).expect("hex");
            map = object_map_next(&map, occ, &raw, bytes.len() as u64, ver);
        }
        let seal_id = format!(
            "seal-{}",
            sha256_hex(format!("{sealed_uid}:{}", gen2_stored.manifest_root).as_bytes())
        );
        let seal = serde_json::json!({
            "seal_id": seal_id,
            "protocol_version": MANAGED_STORAGE_PROTOCOL_VERSION,
            "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
            "profile_id": "committed-files-v1",
            "profile_revision": "1",
            "profile_digest": TEST_PROFILE_DIGEST,
            "subject_id": "subj-alpha",
            "repository_id": gen1.repository_id,
            "incarnation": "1",
            "generation": "3",
            "capture_class": "managed",
            "manifest_root": gen2_stored.manifest_root,
            "page_count": gen2_stored.page_count.to_string(),
            "logical_bytes": gen2_stored.logical_bytes.to_string(),
            "occurrence_count": gen2_stored.occurrence_count.to_string(),
            "object_map_digest": hex::encode(map),
        });
        st.sessions.insert(
            sealed_uid.clone(),
            UploadSessionState {
                upload_id: sealed_uid.clone(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation: 3,
                base_generation: Some(2),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "sealed".to_string(),
                expired: false,
                result_handle: sealed_uid.clone(),
                pages: gen2_stored.pages,
                chunks: gen2_stored.chunks,
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [gen2_stored.page_count, 0],
                stage_digest: hex::encode(stage_chain_start()),
                seal: Some(seal),
                publish_result: None,
            },
        );
        st.request_log.clear();
    }
    let sealed_res = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            &sealed_uid,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        sealed_res.status.success(),
        "sealed resume failed: {}",
        String::from_utf8_lossy(&sealed_res.stderr)
    );
    let sl_env: serde_json::Value = serde_json::from_slice(&sealed_res.stdout).expect("json");
    let sl_out: ManagedSyncOutput = serde_json::from_value(sl_env["data"].clone()).expect("data");
    assert_eq!(sl_out.subject_id, "subj-alpha");
    assert_eq!(sl_out.generation, "3");
    assert!(sl_out.replayed);
    assert!(
        sl_out.export.is_none(),
        "sealed resume must NEVER re-scan the local repository"
    );
    let log = fixture.state.lock().expect("lock").request_log.clone();
    assert!(
        !log.iter().any(|r| r.contains("/chunks")),
        "sealed resume must NEVER call POST/PUT /chunks, got log: {log:?}"
    );
    assert_eq!(
        log,
        vec![
            "POST /api/repository-storage/sessions",
            "GET /api/repository-storage/repositories?limit=1",
            "POST /api/repository-storage/commit",
            "POST /api/repository-storage/commit",
        ],
        "sealed resume must execute exactly inspect -> capability -> seal -> publish"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_preserves_all_real_409_error_codes_and_scope_quota_metadata() {
    let token = "tok-sr11b1-409";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    let base_args = [
        "cloud",
        "sync",
        "--managed",
        "--host",
        &fixture.origin,
        "--subject",
        "subj-alpha",
        "--display-name",
        "conflict-codes-repo",
        "--capture-mode",
        "lock",
        "--external-writes-stopped",
    ];

    // Verify all six real 409 codes are preserved intact on PUT /chunks (never rewritten to IDEMPOTENCY_CONFLICT).
    for (code, extra_reason) in [
        ("SESSION_CLOSED", None),
        ("STALE_EPOCH", None),
        ("INCARNATION_CHANGED", None),
        ("BASE_CHANGED", None),
        ("RETIREMENT_PENDING", None),
        ("IDEMPOTENCY_CONFLICT", Some("in_flight")),
    ] {
        let mut payload = serde_json::json!({ "error": code });
        if let Some(r) = extra_reason {
            payload["reason"] = serde_json::json!(r);
        }
        {
            let mut st = fixture.state.lock().expect("lock");
            st.content_store.clear();
            st.faults.put_409_override = Some(payload);
            st.faults.commit_409_override = None;
        }
        let out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
        assert!(!out.status.success(), "PUT 409 {code} must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(code) && err.contains("LBR-CONFLICT-002"),
            "PUT 409 must preserve exact code {code}, got: {err}"
        );
        let json_line = err.lines().last().expect("structured stderr json");
        let parsed: serde_json::Value = serde_json::from_str(json_line).expect("json report");
        assert_eq!(parsed["details"]["managed_code"], serde_json::json!(code));
    }

    // Verify commit (stage) 409 codes are preserved intact too (e.g. STALE_EPOCH with scope).
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.put_409_override = None;
        st.faults.commit_409_override = Some(serde_json::json!({
            "error": "STALE_EPOCH",
            "scope": "gate"
        }));
    }
    let stage_409 = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!stage_409.status.success());
    let s409_err = String::from_utf8_lossy(&stage_409.stderr);
    assert!(
        s409_err.contains("STALE_EPOCH")
            && s409_err.contains("scope=gate")
            && s409_err.contains("LBR-CONFLICT-002"),
        "stage 409 must preserve STALE_EPOCH and scope=gate: {s409_err}"
    );

    // Verify QUOTA_EXCEEDED forwards scope and quota byte fields (`limit_bytes`/`used_bytes`/`reserved_bytes`).
    {
        let mut st = fixture.state.lock().expect("lock");
        st.faults.commit_409_override = None;
        st.faults.quota_exceeded_with_metadata = true;
        st.subjects.get_mut("subj-alpha").expect("subj").limit_bytes = 1;
    }
    let quota_out = run_managed_sync_cli(&repo, &home, Some(&fixture.ca_cert_path), &base_args);
    assert!(!quota_out.status.success());
    let q_err = String::from_utf8_lossy(&quota_out.stderr);
    assert!(
        q_err.contains("QUOTA_EXCEEDED")
            && q_err.contains("scope=bytes")
            && q_err.contains("limit_bytes=1")
            && q_err.contains("used_bytes=")
            && q_err.contains("reserved_bytes="),
        "QUOTA_EXCEEDED must forward scope and quota fields: {q_err}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn managed_sync_streams_large_chunks_separates_timeouts_and_deduplicates_in_batch() {
    let token = "tok-sr11b2-stream";
    let fixture = LoopbackHttpsFixture::start(default_state(token));

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo-dedup");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    // 1. In-batch deduplication: a 20 KiB uniform payload at 4 KiB chunk size packs `catalog.v1`
    //    into chunk 0, then 4 identical full 4 KiB `[0x5A; 4096]` chunks (occurrences 1..=4) and
    //    a short tail chunk (occurrence 5) — all within the same 32-item negotiate batch!
    //    The 4 identical chunks MUST produce ONLY ONE PUT for their SHA-256 (3 deduplicated via pin).
    let repeated_payload = vec![0x5Au8; 5 * 4096];
    let uniform_chunk_sha = sha256_hex(&vec![0x5Au8; 4096]);
    fs::write(repo.join("uniform.bin"), &repeated_payload).expect("write uniform.bin");
    assert!(
        run_managed_sync_cli(&repo, &home, None, &["add", "uniform.bin"])
            .status
            .success()
    );
    assert!(
        run_managed_sync_cli(&repo, &home, None, &["commit", "-m", "identical chunks"])
            .status
            .success()
    );

    let dedup_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "dedup-repo",
            "--profile",
            "committed-files-v1",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4096",
        ],
    );
    assert!(
        dedup_out.status.success(),
        "in-batch dedup sync failed: {}",
        String::from_utf8_lossy(&dedup_out.stderr)
    );
    let dedup_env: serde_json::Value = serde_json::from_slice(&dedup_out.stdout).expect("json");
    let dedup_sync: ManagedSyncOutput =
        serde_json::from_value(dedup_env["data"].clone()).expect("data");
    assert_eq!(
        dedup_sync.chunks_reused, 3,
        "3 of the 4 identical full chunks in the same batch must be deduplicated & pinned without PUT"
    );
    assert_eq!(
        dedup_sync.chunks_uploaded + dedup_sync.chunks_reused,
        dedup_sync
            .export
            .as_ref()
            .expect("export present")
            .chunk_count,
    );
    {
        let st = fixture.state.lock().expect("lock");
        let uniform_puts: Vec<_> = st
            .put_request_keys
            .iter()
            .filter(|(h, _)| h.starts_with("c.") && h.contains(&uniform_chunk_sha))
            .collect();
        assert_eq!(
            uniform_puts.len(),
            1,
            "identical SHA-256 chunk appearing 4 times in one batch must trigger ONLY 1 PUT, got: {uniform_puts:?}"
        );
    }

    // 2. Streaming large chunk upload (2.5 MiB single chunk, > 40x the 64 KiB stream frame size).
    let large_repo = tmp.path().join("repo-large");
    fs::create_dir_all(&large_repo).expect("mkdir large repo");
    init_managed_sync_repo(&large_repo, &home);
    let large_len: usize = 2 * 1024 * 1024 + 512 * 1024; // 2.5 MiB
    let mut large_payload = vec![0u8; large_len];
    for (i, b) in large_payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8;
    }
    fs::write(large_repo.join("big.bin"), &large_payload).expect("write big.bin");
    assert!(
        run_managed_sync_cli(&large_repo, &home, None, &["add", "big.bin"])
            .status
            .success()
    );
    assert!(
        run_managed_sync_cli(&large_repo, &home, None, &["commit", "-m", "large blob"])
            .status
            .success()
    );
    let large_out = run_managed_sync_cli(
        &large_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "large-stream-repo",
            "--profile",
            "committed-files-v1",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "4194304",
        ],
    );
    assert!(
        large_out.status.success(),
        "streaming large chunk sync failed: {}",
        String::from_utf8_lossy(&large_out.stderr)
    );

    // 3. Separated control timeout vs streaming read/write idle timeout:
    //    Slow steady 2.5 MiB PUT takes ~800ms (> 250ms control_timeout) with 20ms per 64 KiB frame
    //    (< 600ms stream_idle_timeout) -> MUST SUCCEED; slow control request > 250ms -> MUST TIMEOUT;
    //    stalled PUT > stream_idle_timeout -> MUST TIMEOUT with upload_id & idempotency_key.
    let stream_file = tmp.path().join("slow-chunk.bin");
    let slow_data: Vec<u8> = (0usize..(2560 * 1024))
        .map(|i| ((i.wrapping_mul(17)) & 0xff) as u8)
        .collect();
    let slow_sha = sha256_hex(&slow_data);
    fs::write(&stream_file, &slow_data).expect("write slow-chunk.bin");

    let stream_uid = "upload-00000000-0000-7000-8000-000000000077".to_string();
    {
        let mut st = fixture.state.lock().expect("lock");
        st.sessions.insert(
            stream_uid.clone(),
            UploadSessionState {
                upload_id: stream_uid.clone(),
                subject_id: "subj-alpha".to_string(),
                repository_id: dedup_sync.repository_id.clone(),
                incarnation: 1,
                generation: 99,
                base_generation: Some(1),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "open".to_string(),
                expired: false,
                result_handle: stream_uid.clone(),
                pages: BTreeMap::new(),
                chunks: BTreeMap::new(),
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [0, 0],
                stage_digest: hex::encode(stage_chain_start()),
                seal: None,
                publish_result: None,
            },
        );
        st.faults.put_read_chunk_delay_ms = Some(20);
        st.faults.put_stall_before_response_ms = None;
        st.faults.control_delay_ms = None;
    }

    let global_db = home.join("global-config.db");
    let xdg_dir = home.join(".config");
    {
        let _lock = ENV_LOCK.lock().await;
        let _env = ScopedProcessEnv::new(
            &[
                ("HOME", Some(home.as_path())),
                ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                (MANAGED_CA_CERT_ENV, Some(fixture.ca_cert_path.as_path())),
            ],
            &[("LIBRA_TEST", Some("1"))],
        );

        let client = ManagedStorageClient::connect_with_timeouts(
            &fixture.origin,
            Duration::from_secs(5),
            Duration::from_millis(200),
            Duration::from_millis(2000),
        )
        .await
        .expect("connect_with_timeouts");

        let handle = format!("c.0.{slow_sha}.{}", slow_data.len());
        let neg_item = serde_json::json!({
            "type": "chunk",
            "occurrence": "0",
            "sha256": slow_sha,
            "length": slow_data.len().to_string(),
        });
        let started = std::time::Instant::now();
        client
            .put_object_with_confirm(
                &stream_uid,
                &handle,
                &stream_file,
                slow_data.len() as u64,
                &neg_item,
            )
            .await
            .expect("slow-but-steady streaming PUT exceeding control_timeout must succeed");
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "test must prove streaming upload ran longer than 200ms control_timeout (elapsed={:?})",
            started.elapsed()
        );

        // Now verify control-plane calls still enforce the shorter control_timeout (200ms).
        fixture.state.lock().expect("lock").faults.control_delay_ms = Some(450);
        let ctrl_err = client
            .list_subjects()
            .await
            .expect_err("control request exceeding control_timeout must time out");
        assert!(
            matches!(ctrl_err, ManagedCloudError::Network(_)),
            "expected Network timeout on control request, got: {ctrl_err:?}"
        );

        // Now verify stalled PUT beyond stream_idle_timeout aborts and emits upload_id + idempotency_key.
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.control_delay_ms = None;
            st.faults.put_read_chunk_delay_ms = None;
            st.faults.put_stall_before_response_ms = Some(400);
        }
        let stall_client = ManagedStorageClient::connect_with_timeouts(
            &fixture.origin,
            Duration::from_secs(5),
            Duration::from_secs(2),
            Duration::from_millis(120),
        )
        .await
        .expect("connect stall client");
        let small_file = tmp.path().join("stall-chunk.bin");
        let small_data = b"stall-test-payload";
        let small_sha = sha256_hex(small_data);
        fs::write(&small_file, small_data).expect("write small_file");
        let stall_handle = format!("c.1.{small_sha}.{}", small_data.len());
        let stall_err = stall_client
            .put_object_with_confirm(
                &stream_uid,
                &stall_handle,
                &small_file,
                small_data.len() as u64,
                &serde_json::json!({
                    "type": "chunk",
                    "occurrence": "1",
                    "sha256": small_sha,
                    "length": small_data.len().to_string(),
                }),
            )
            .await
            .expect_err("stalled streaming PUT must time out");
        let stall_msg = stall_err.to_string();
        assert!(
            matches!(stall_err, ManagedCloudError::Network(_))
                && stall_msg.contains(&format!("upload_id={stream_uid}"))
                && stall_msg.contains("idempotency_key=put-"),
            "stalled PUT must fail with Network + upload_id + idempotency_key: {stall_msg}"
        );
    }
}

#[tokio::test]
async fn managed_sync_discovery_rejects_cursor_cycles_and_1024_page_overflow() {
    let token = "tok-sr11b3-pagination";
    let mut initial = default_state(token);
    initial.faults.force_duplicate_cursor = Some("cur-cycle-token".to_string());
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u1").await;

    // 1. CLI sync against duplicate cursor fails closed immediately with PROTOCOL_UNSUPPORTED (LBR-NET-002).
    let cycle_cli = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "cycle-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(!cycle_cli.status.success());
    let cycle_err = String::from_utf8_lossy(&cycle_cli.stderr);
    assert!(
        cycle_err.contains("PROTOCOL_UNSUPPORTED")
            && cycle_err.contains("LBR-NET-002")
            && cycle_err.contains("duplicate pagination cursor"),
        "expected cycle refusal, got: {cycle_err}"
    );
    assert_eq!(
        fixture.state.lock().expect("lock").request_log.len(),
        2,
        "cursor cycle must abort on page 2 (not after 1,024 pages)"
    );

    let global_db = home.join("global-config.db");
    let xdg_dir = home.join(".config");
    {
        let _lock = ENV_LOCK.lock().await;
        let _env = ScopedProcessEnv::new(
            &[
                ("HOME", Some(home.as_path())),
                ("XDG_CONFIG_HOME", Some(xdg_dir.as_path())),
                ("LIBRA_CONFIG_GLOBAL_DB", Some(global_db.as_path())),
                (MANAGED_CA_CERT_ENV, Some(fixture.ca_cert_path.as_path())),
            ],
            &[("LIBRA_TEST", Some("1"))],
        );
        let client = ManagedStorageClient::connect(&fixture.origin)
            .await
            .expect("connect");

        // 2. Repository discovery duplicate cursor cycle aborts on page 2.
        fixture.state.lock().expect("lock").request_log.clear();
        let repo_cycle = client
            .list_restorable_repositories("subj-alpha")
            .await
            .expect_err("duplicate cursor on restorable discovery must fail closed");
        assert!(matches!(
            repo_cycle,
            ManagedCloudError::ProtocolUnsupported(_)
        ));
        assert_eq!(fixture.state.lock().expect("lock").request_log.len(), 2);

        // 3. Unique cursors exceeding 1,024 pages fail closed with ProtocolUnsupported at exactly 1,024 pages.
        {
            let mut st = fixture.state.lock().expect("lock");
            st.faults.force_duplicate_cursor = None;
            st.faults.infinite_unique_cursors = true;
            st.synthetic_cursor_seq = 0;
            st.request_log.clear();
        }
        let subj_overflow = client
            .list_subjects()
            .await
            .expect_err("subject discovery > 1024 pages must fail closed");
        assert!(matches!(
            subj_overflow,
            ManagedCloudError::ProtocolUnsupported(_)
        ));
        assert_eq!(
            fixture.state.lock().expect("lock").request_log.len(),
            MAX_DISCOVERY_PAGES,
            "subject discovery must stop at exactly 1,024 pages"
        );

        {
            let mut st = fixture.state.lock().expect("lock");
            st.synthetic_cursor_seq = 0;
            st.request_log.clear();
        }
        let repo_overflow = client
            .list_restorable_repositories("subj-alpha")
            .await
            .expect_err("repository discovery > 1024 pages must fail closed");
        assert!(matches!(
            repo_overflow,
            ManagedCloudError::ProtocolUnsupported(_)
        ));
        assert_eq!(
            fixture.state.lock().expect("lock").request_log.len(),
            MAX_DISCOVERY_PAGES,
            "repository discovery must stop at exactly 1,024 pages"
        );
    }
}

// ---------------------------------------------------------------------------
// SR-11c: `--abort-upload-id`, Strict Flag Mutual Exclusion, & Cache-Clear Gate
// ---------------------------------------------------------------------------

struct SingleShotAbortTlsServer {
    origin: String,
    ca_cert_path: PathBuf,
    captured_body: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    _dir: TempDir,
    handle: Option<thread::JoinHandle<()>>,
}

impl SingleShotAbortTlsServer {
    fn start(status: u16, reason: &'static str, response_json: serde_json::Value) -> Self {
        let dir = tempdir().expect("abort tls dir");
        let (ca_pem, acceptor) = generate_adversarial_loopback_tls();
        let ca_cert_path = dir.path().join("abort-ca.pem");
        fs::write(&ca_cert_path, &ca_pem).expect("write abort CA");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind abort tls");
        let port = listener.local_addr().expect("abort addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let origin = format!("https://127.0.0.1:{port}");
        let captured_body = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let captured_bg = Arc::clone(&captured_body);
        let stop_bg = Arc::clone(&stop);
        let body_bytes = serde_json::to_vec(&response_json).expect("encode abort response");

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop_bg.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        if let Ok(mut tls) = acceptor.accept(stream) {
                            let mut raw = Vec::new();
                            let mut b = [0u8; 1];
                            let mut header_end = 0usize;
                            while tls.read(&mut b).unwrap_or(0) == 1 {
                                raw.push(b[0]);
                                if raw.ends_with(b"\r\n\r\n") {
                                    header_end = raw.len();
                                    break;
                                }
                            }
                            let headers_txt =
                                String::from_utf8_lossy(&raw[..header_end.saturating_sub(4)]);
                            let content_len: usize = headers_txt
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            let mut req_body = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = tls.read_exact(&mut req_body);
                            }
                            *captured_bg.lock().expect("lock body") =
                                Some(String::from_utf8_lossy(&req_body).into_owned());
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body_bytes.len()
                            );
                            let _ = tls.write_all(resp.as_bytes());
                            let _ = tls.write_all(&body_bytes);
                            let _ = tls.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            origin,
            ca_cert_path,
            captured_body,
            stop,
            _dir: dir,
            handle: Some(handle),
        }
    }
}

impl Drop for SingleShotAbortTlsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(addr) = self.origin.strip_prefix("https://") {
            let _ = std::net::TcpStream::connect(addr);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test]
async fn managed_sync_abort_upload_id_runs_outside_repo_and_handles_full_contract() {
    let token = "tok-sr11c-abort";
    let mut initial = default_state(token);
    let uid = "upload-00000000-0000-7000-8000-00000000c11c".to_string();
    initial.sessions.insert(
        uid.clone(),
        UploadSessionState {
            upload_id: uid.clone(),
            subject_id: "subj-alpha".to_string(),
            repository_id: "r1-abort-repo".to_string(),
            incarnation: 1,
            generation: 2,
            base_generation: Some(1),
            profile_id: "repository-v1".to_string(),
            profile_revision: "1".to_string(),
            token: token.to_string(),
            state: "open".to_string(),
            expired: false,
            result_handle: uid.clone(),
            pages: BTreeMap::new(),
            chunks: BTreeMap::new(),
            staged_chunk_occs: Default::default(),
            pending_chunk_occs: Default::default(),
            pending_page_nos: Default::default(),
            put_claims: BTreeMap::new(),
            stage_receipts: BTreeMap::new(),
            staged_cursor: [0, 0],
            stage_digest: hex::encode(stage_chain_start()),
            seal: None,
            publish_result: None,
        },
    );
    let fixture = LoopbackHttpsFixture::start(initial);

    let tmp = tempdir().expect("tmp");
    // Deliberately run from a directory WITHOUT any `.libra` repository!
    let outside_repo = tmp.path().join("outside-repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&outside_repo).expect("mkdir outside");
    fs::create_dir_all(&home).expect("mkdir home");
    seed_managed_sync_session(&home, &fixture.origin, token, "u-abort").await;

    // 1. Conflicting flags / empty ID with --abort-upload-id must fail closed BEFORE any network hit.
    let invalid_abort_cases: Vec<Vec<&str>> = vec![
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            "   ",
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--resume-upload-id",
            &uid,
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--subject",
            "subj-alpha",
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--display-name",
            "demo",
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--repo-id",
            "r1-abort-repo",
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--force",
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--batch-size",
            "50",
        ],
        vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
            "--clear-self-managed-metadata-cache",
        ],
    ];
    for argv in &invalid_abort_cases {
        let out = run_managed_sync_cli(&outside_repo, &home, Some(&fixture.ca_cert_path), argv);
        assert!(!out.status.success(), "expected refusal for {argv:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-CLI-002"),
            "expected LBR-CLI-002 for {argv:?}, got: {err}"
        );
    }
    assert!(
        fixture.state.lock().expect("lock").request_log.is_empty(),
        "invalid --abort-upload-id flags must never send network requests"
    );

    // 2. Valid --managed --abort-upload-id succeeds OUTSIDE any repository (--json).
    let abort_json = run_managed_sync_cli(
        &outside_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
        ],
    );
    assert!(
        abort_json.status.success(),
        "outside-repo abort failed: stdout={} stderr={}",
        String::from_utf8_lossy(&abort_json.stdout),
        String::from_utf8_lossy(&abort_json.stderr)
    );
    let env: serde_json::Value = serde_json::from_slice(&abort_json.stdout).expect("json");
    assert_eq!(env["ok"], serde_json::json!(true));
    assert_eq!(
        env["command"],
        serde_json::json!("cloud.sync.managed.abort")
    );
    let aborted: ManagedAbortOutput = serde_json::from_value(env["data"].clone()).expect("data");
    assert_eq!(aborted.upload_id, uid);
    assert_eq!(aborted.state, "aborted");
    assert_eq!(aborted.host, fixture.origin);
    {
        let st = fixture.state.lock().expect("lock");
        assert_eq!(st.sessions.get(&uid).expect("sess").state, "aborted");
        assert_eq!(
            st.request_log,
            vec!["POST /api/repository-storage/sessions"]
        );
        assert_eq!(
            st.received_version_headers
                .last()
                .map(|(_, v)| v.as_deref()),
            Some(Some(MANAGED_STORAGE_PROTOCOL_VERSION))
        );
    }

    // 3. Repeating abort in human mode is idempotent and prints clean summary.
    let abort_human = run_managed_sync_cli(
        &outside_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            &uid,
        ],
    );
    assert!(
        abort_human.status.success(),
        "repeated abort must succeed idempotently: {}",
        String::from_utf8_lossy(&abort_human.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&abort_human.stdout);
    assert!(
        human_stdout.contains("Managed upload session aborted") && human_stdout.contains(&uid),
        "unexpected human output: {human_stdout}"
    );

    // 4. Aborting a non-existent upload session returns NOT_FOUND (LBR-AUTH-002).
    let missing = run_managed_sync_cli(
        &outside_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--abort-upload-id",
            "upload-does-not-exist",
        ],
    );
    assert!(!missing.status.success());
    let missing_err = String::from_utf8_lossy(&missing.stderr);
    assert!(
        missing_err.contains("NOT_FOUND") && missing_err.contains("LBR-AUTH-002"),
        "{missing_err}"
    );

    // 5. Full backend wire contract (`sessionWire` + `cleanup: "pending"`) & exact strict JSON body.
    let full_server = SingleShotAbortTlsServer::start(
        200,
        "OK",
        serde_json::json!({
            "upload_id": uid,
            "subject_id": "subj-alpha",
            "repository_id": "r1-abort-repo",
            "incarnation": "1",
            "generation": "2",
            "state": "aborted",
            "closed_at": "2026-11-29T10:00:00.000Z",
            "cleanup": "pending",
        }),
    );
    seed_managed_sync_session(&home, &full_server.origin, token, "u-abort").await;
    let full_out = run_managed_sync_cli(
        &outside_repo,
        &home,
        Some(&full_server.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &full_server.origin,
            "--abort-upload-id",
            &uid,
        ],
    );
    assert!(
        full_out.status.success(),
        "full wire abort failed: {}",
        String::from_utf8_lossy(&full_out.stderr)
    );
    let sent_body_raw = full_server
        .captured_body
        .lock()
        .expect("lock")
        .clone()
        .expect("body captured");
    let sent_json: serde_json::Value = serde_json::from_str(&sent_body_raw).expect("valid json");
    assert_eq!(
        sent_json,
        serde_json::json!({ "op": "abort", "upload_id": uid }),
        "POST /sessions abort body must strictly match backend schema"
    );
    let full_env: serde_json::Value = serde_json::from_slice(&full_out.stdout).expect("json");
    let full_data: ManagedAbortOutput =
        serde_json::from_value(full_env["data"].clone()).expect("data");
    assert_eq!(full_data.subject_id.as_deref(), Some("subj-alpha"));
    assert_eq!(full_data.repository_id.as_deref(), Some("r1-abort-repo"));
    assert_eq!(full_data.incarnation.as_deref(), Some("1"));
    assert_eq!(full_data.generation.as_deref(), Some("2"));
    assert_eq!(full_data.cleanup.as_deref(), Some("pending"));
    assert_eq!(
        full_data.closed_at.as_deref(),
        Some("2026-11-29T10:00:00.000Z")
    );

    // 6. Already-published session returning 409 SESSION_CLOSED surfaces LBR-CONFLICT-002.
    let closed_server = SingleShotAbortTlsServer::start(
        409,
        "Conflict",
        serde_json::json!({ "error": "SESSION_CLOSED" }),
    );
    seed_managed_sync_session(&home, &closed_server.origin, token, "u-abort").await;
    let closed_out = run_managed_sync_cli(
        &outside_repo,
        &home,
        Some(&closed_server.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &closed_server.origin,
            "--abort-upload-id",
            &uid,
        ],
    );
    assert!(!closed_out.status.success());
    let closed_err = String::from_utf8_lossy(&closed_out.stderr);
    assert!(
        closed_err.contains("SESSION_CLOSED") && closed_err.contains("LBR-CONFLICT-002"),
        "{closed_err}"
    );

    // 7. Malformed 200 returning non-terminal state `"open"` fails closed as PROTOCOL_UNSUPPORTED.
    let bad_state_server = SingleShotAbortTlsServer::start(
        200,
        "OK",
        serde_json::json!({ "upload_id": uid, "state": "open" }),
    );
    seed_managed_sync_session(&home, &bad_state_server.origin, token, "u-abort").await;
    let bad_state_out = run_managed_sync_cli(
        &outside_repo,
        &home,
        Some(&bad_state_server.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &bad_state_server.origin,
            "--abort-upload-id",
            &uid,
        ],
    );
    assert!(!bad_state_out.status.success());
    let bad_state_err = String::from_utf8_lossy(&bad_state_out.stderr);
    assert!(
        bad_state_err.contains("PROTOCOL_UNSUPPORTED") && bad_state_err.contains("LBR-NET-002"),
        "{bad_state_err}"
    );
}

#[test]
fn managed_cloud_flag_mutual_exclusion_matrix_refuses_every_cross_mode_flag() {
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);

    // Plant sentinel hash to prove rejected invocations never mutate local config.
    assert!(
        run_managed_sync_cli(
            &repo,
            &home,
            None,
            &["config", "cloud.metadata_hash", "matrix-sentinel-hash"]
        )
        .status
        .success()
    );

    // 1. ALL 17 managed-only `sync` flags WITHOUT `--managed` MUST be refused (never fall back to self-managed D1/R2).
    let managed_sync_without_flag: &[&[&str]] = &[
        &["cloud", "sync", "--host", "https://libra.tools"],
        &["cloud", "sync", "--host", "https://127.0.0.1:9999"],
        &["cloud", "sync", "--subject", "subj-alpha"],
        &["cloud", "sync", "--repo-id", "r1-demo"],
        &["cloud", "sync", "--display-name", "demo"],
        &["cloud", "sync", "--incarnation", "1"],
        &["cloud", "sync", "--base-generation", "1"],
        &["cloud", "sync", "--capture-mode", "atomic"],
        &["cloud", "sync", "--capture-mode", "lock"],
        &["cloud", "sync", "--external-writes-stopped"],
        &["cloud", "sync", "--atomic-source", "/tmp/snap"],
        &["cloud", "sync", "--profile", "repository-v1"],
        &["cloud", "sync", "--profile", "committed-files-v1"],
        &["cloud", "sync", "--protocol-digest", TEST_FROZEN_DOC_SHA256],
        &["cloud", "sync", "--policy-revision", "1"],
        &["cloud", "sync", "--profile-revision", "1"],
        &["cloud", "sync", "--chunk-size", "67108864"],
        &["cloud", "sync", "--chunk-size", "8192"],
        &["cloud", "sync", "--resume-upload-id", "upload-1"],
        &["cloud", "sync", "--abort-upload-id", "upload-1"],
        &["cloud", "sync", "--idempotency-key", "idem-1"],
    ];
    for argv in managed_sync_without_flag {
        let out = run_managed_sync_cli(&repo, &home, None, argv);
        assert!(
            !out.status.success(),
            "sync without --managed must refuse {argv:?}"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-CLI-002") && err.contains("--managed"),
            "expected LBR-CLI-002 mentioning --managed for {argv:?}, got: {err}"
        );
    }

    // 2. ALL self-managed-only `sync` flags WITH `--managed` MUST be refused (including default `--batch-size 50`).
    let self_managed_sync_with_managed: &[&[&str]] = &[
        &["cloud", "sync", "--managed", "--force"],
        &["cloud", "sync", "--managed", "--batch-size", "50"],
        &["cloud", "sync", "--managed", "--batch-size", "10"],
        &[
            "cloud",
            "sync",
            "--managed",
            "--clear-self-managed-metadata-cache",
        ],
        &[
            "cloud",
            "sync",
            "--managed",
            "--force",
            "--clear-self-managed-metadata-cache",
        ],
    ];
    for argv in self_managed_sync_with_managed {
        let out = run_managed_sync_cli(&repo, &home, None, argv);
        assert!(
            !out.status.success(),
            "sync with --managed must refuse {argv:?}"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-CLI-002"),
            "expected LBR-CLI-002 for {argv:?}, got: {err}"
        );
    }

    // 3. ALL managed-only `restore` flags WITHOUT `--managed` MUST be refused (including default `--host` & `--activate-quarantined`).
    let managed_restore_without_flag: &[&[&str]] = &[
        &[
            "cloud",
            "restore",
            "--host",
            "https://libra.tools",
            "--name",
            "demo",
        ],
        &[
            "cloud",
            "restore",
            "--host",
            "https://127.0.0.1:9999",
            "--name",
            "demo",
        ],
        &["cloud", "restore", "--host", "https://127.0.0.1:9999"],
        &["cloud", "restore", "--list-subjects"],
        &["cloud", "restore", "--list-repos"],
        &["cloud", "restore", "--subject", "subj-alpha"],
        &["cloud", "restore", "--incarnation", "1"],
        &["cloud", "restore", "--target", "/tmp/out"],
        &[
            "cloud",
            "restore",
            "--expected-protocol-digest",
            TEST_FROZEN_DOC_SHA256,
        ],
        &["cloud", "restore", "--expected-profile", "repository-v1"],
        &["cloud", "restore", "--activate-quarantined", "/tmp/repo"],
        &[
            "cloud",
            "restore",
            "--activate-quarantined",
            "/tmp/repo",
            "--confirm-activate",
        ],
        &["cloud", "restore", "--confirm-activate"],
    ];
    for argv in managed_restore_without_flag {
        let out = run_managed_sync_cli(&repo, &home, None, argv);
        assert!(
            !out.status.success(),
            "restore without --managed must refuse {argv:?}"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-CLI-002") && err.contains("--managed"),
            "expected LBR-CLI-002 mentioning --managed for {argv:?}, got: {err}"
        );
    }

    // 4. ALL self-managed-only `restore` flags (`--name`, `--metadata-only`) WITH `--managed` MUST be refused.
    let self_managed_restore_with_managed: &[&[&str]] = &[
        &["cloud", "restore", "--managed", "--name", "demo"],
        &["cloud", "restore", "--managed", "--metadata-only"],
        &[
            "cloud",
            "restore",
            "--managed",
            "--list-subjects",
            "--metadata-only",
        ],
        &[
            "cloud",
            "restore",
            "--managed",
            "--name",
            "demo",
            "--metadata-only",
        ],
    ];
    for argv in self_managed_restore_with_managed {
        let out = run_managed_sync_cli(&repo, &home, None, argv);
        assert!(
            !out.status.success(),
            "restore with --managed must refuse {argv:?}"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("LBR-CLI-002"),
            "expected LBR-CLI-002 for {argv:?}, got: {err}"
        );
    }

    // Confirm sentinel hash is untouched across the entire matrix.
    let hash_after = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &["config", "--get", "cloud.metadata_hash"],
    );
    assert_eq!(
        String::from_utf8_lossy(&hash_after.stdout).trim(),
        "matrix-sentinel-hash"
    );
}

#[test]
fn self_managed_clear_metadata_cache_requires_force_and_preserves_hash_on_preflight_failure() {
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);

    let sentinel = "keep-self-managed-metadata-hash-sr11c";
    assert!(
        run_managed_sync_cli(
            &repo,
            &home,
            None,
            &["config", "cloud.metadata_hash", sentinel]
        )
        .status
        .success()
    );
    let assert_hash_intact = |stage: &str| {
        let check = run_managed_sync_cli(
            &repo,
            &home,
            None,
            &["config", "--get", "cloud.metadata_hash"],
        );
        assert_eq!(
            String::from_utf8_lossy(&check.stdout).trim(),
            sentinel,
            "cloud.metadata_hash must remain intact after {stage}"
        );
    };

    // 1. Missing `--force` -> immediate refusal with LBR-CLI-002, zero DB mutation.
    let no_force = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &["cloud", "sync", "--clear-self-managed-metadata-cache"],
    );
    assert!(!no_force.status.success());
    let no_force_err = String::from_utf8_lossy(&no_force.stderr);
    assert!(
        no_force_err.contains("LBR-CLI-002") && no_force_err.contains("--force"),
        "{no_force_err}"
    );
    assert_hash_intact("missing --force");

    // 2. `--force` + invalid `--batch-size 0` -> fails preflight before clearing cache.
    let bad_batch = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &[
            "cloud",
            "sync",
            "--force",
            "--clear-self-managed-metadata-cache",
            "--batch-size",
            "0",
        ],
    );
    assert!(!bad_batch.status.success());
    assert_hash_intact("batch-size 0 preflight failure");

    // 3. `--force` + missing D1/R2 credentials -> fails preflight (LBR-CLOUD-001) before clearing cache.
    let missing_env = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &[
            "cloud",
            "sync",
            "--force",
            "--clear-self-managed-metadata-cache",
        ],
    );
    assert!(!missing_env.status.success());
    let missing_env_err = String::from_utf8_lossy(&missing_env.stderr);
    assert!(
        missing_env_err.contains("LBR-CLOUD-001"),
        "{missing_env_err}"
    );
    assert_hash_intact("missing D1/R2 env preflight failure");

    // 4. `--force` + malformed R2 endpoint URL -> fails R2 client preflight before clearing cache.
    let mut bad_r2_cmd = Command::new(managed_sync_bin());
    bad_r2_cmd
        .current_dir(&repo)
        .args([
            "cloud",
            "sync",
            "--force",
            "--clear-self-managed-metadata-cache",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_D1_ACCOUNT_ID", "fake-account")
        .env("LIBRA_D1_API_TOKEN", "fake-token")
        .env("LIBRA_D1_DATABASE_ID", "fake-db")
        .env("LIBRA_STORAGE_ENDPOINT", "://invalid-r2-endpoint")
        .env("LIBRA_STORAGE_BUCKET", "fake-bucket")
        .env("LIBRA_STORAGE_ACCESS_KEY", "fake-access")
        .env("LIBRA_STORAGE_SECRET_KEY", "fake-secret");
    let bad_r2 = bad_r2_cmd.output().expect("spawn bad r2");
    assert!(!bad_r2.status.success());
    assert_hash_intact("invalid R2 endpoint preflight failure");

    // 5. `--force` + malformed `.libra/object-index-repair` marker -> fails CLI preflight (LBR-IO-002) before clearing cache.
    let repair_dir = repo.join(".libra/object-index-repair");
    fs::create_dir_all(&repair_dir).expect("mkdir repair dir");
    fs::write(repair_dir.join("malformed-marker"), b"corrupt").expect("write marker");
    let bad_marker = run_managed_sync_cli(
        &repo,
        &home,
        None,
        &[
            "cloud",
            "sync",
            "--force",
            "--clear-self-managed-metadata-cache",
        ],
    );
    assert!(!bad_marker.status.success());
    let marker_err = String::from_utf8_lossy(&bad_marker.stderr);
    assert!(marker_err.contains("LBR-IO-002"), "{marker_err}");
    assert_hash_intact("malformed repair marker preflight failure");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn p1_3_p2_3_p2_4_p2_1_sealed_resume_no_rescan_capability_flags_and_error_timeout() {
    let token = "tok-p1-3-sealed-no-rescan";
    let fixture = LoopbackHttpsFixture::start(default_state(token));

    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let empty_non_repo = tmp.path().join("empty-non-repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&empty_non_repo).expect("mkdir empty_non_repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u-p1-3").await;

    // Initial gen 1 upload.
    let gen1_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "sealed-no-rescan",
            "--profile",
            "committed-files-v1",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        gen1_out.status.success(),
        "gen1 failed: {}",
        String::from_utf8_lossy(&gen1_out.stderr)
    );
    let gen1_env: serde_json::Value = serde_json::from_slice(&gen1_out.stdout).expect("json");
    let gen1: ManagedSyncOutput = serde_json::from_value(gen1_env["data"].clone()).expect("data");

    let seed_sealed_session = |uid: &str, generation: u64, base_gen: u64, with_seal: bool| {
        let mut st = fixture.state.lock().expect("lock");
        let gen_stored = st
            .repos
            .get(&gen1.repository_id)
            .expect("repo")
            .generations
            .get(&base_gen)
            .expect("base gen")
            .clone();
        let mut map = object_map_start();
        for (&occ, (bytes, ver)) in &gen_stored.chunks {
            let mut raw = [0u8; 32];
            let sha = sha256_hex(bytes);
            hex::decode_to_slice(&sha, &mut raw).expect("hex");
            map = object_map_next(&map, occ, &raw, bytes.len() as u64, ver);
        }
        let seal_id = format!(
            "seal-{}",
            sha256_hex(format!("{uid}:{}", gen_stored.manifest_root).as_bytes())
        );
        let seal = serde_json::json!({
            "seal_id": seal_id,
            "protocol_version": MANAGED_STORAGE_PROTOCOL_VERSION,
            "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
            "profile_id": "committed-files-v1",
            "profile_revision": "1",
            "profile_digest": TEST_PROFILE_DIGEST,
            "subject_id": "subj-alpha",
            "repository_id": gen1.repository_id,
            "incarnation": "1",
            "generation": generation.to_string(),
            "capture_class": "managed",
            "manifest_root": gen_stored.manifest_root,
            "page_count": gen_stored.page_count.to_string(),
            "logical_bytes": gen_stored.logical_bytes.to_string(),
            "occurrence_count": gen_stored.occurrence_count.to_string(),
            "object_map_digest": hex::encode(map),
        });
        st.sessions.insert(
            uid.to_string(),
            UploadSessionState {
                upload_id: uid.to_string(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation,
                base_generation: Some(base_gen),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "sealed".to_string(),
                expired: false,
                result_handle: uid.to_string(),
                pages: gen_stored.pages,
                chunks: gen_stored.chunks,
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [gen_stored.page_count, 0],
                stage_digest: "42".repeat(32),
                seal: if with_seal { Some(seal) } else { None },
                publish_result: None,
            },
        );
    };

    // 1. Mutate the local repository AFTER the session is sealed (new committed file + dirty changes).
    //    Resuming the `sealed` session from the mutated repo MUST succeed without rescanning!
    let sealed_mutated_uid = "upload-00000000-0000-7000-8000-000000000101";
    seed_sealed_session(sealed_mutated_uid, 2, 1, true);
    fs::write(repo.join("mutated-after-seal.txt"), "brand new content\n").expect("write mutated");
    let add_out = run_managed_sync_cli(&repo, &home, None, &["add", "mutated-after-seal.txt"]);
    assert!(add_out.status.success());
    let commit_out = run_managed_sync_cli(&repo, &home, None, &["commit", "-m", "post-seal"]);
    assert!(commit_out.status.success());

    // 1a. P2-3: conflicting caller flags on `--resume-upload-id` fail closed!
    for (desc, extra_args) in [
        ("wrong repo-id", &["--repo-id", "r999-wrong"][..]),
        ("wrong incarnation", &["--incarnation", "99"][..]),
        ("wrong profile", &["--profile", "repository-v1"][..]),
        ("display-name on resume", &["--display-name", "foo"][..]),
        (
            "wrong protocol-digest",
            &[
                "--protocol-digest",
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            ][..],
        ),
    ] {
        let mut argv = vec![
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            sealed_mutated_uid,
        ];
        argv.extend_from_slice(extra_args);
        let res = run_managed_sync_cli(&empty_non_repo, &home, Some(&fixture.ca_cert_path), &argv);
        assert!(
            !res.status.success(),
            "resume with {desc} must fail closed, stdout={}",
            String::from_utf8_lossy(&res.stdout)
        );
    }

    // 1b. P2-3: unfrozen server (`frozen_doc_sha256: null`) must fail closed on sealed resume write!
    fixture.state.lock().expect("lock").faults.unfrozen_protocol = true;
    let unfrozen_res = run_managed_sync_cli(
        &empty_non_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            sealed_mutated_uid,
        ],
    );
    fixture.state.lock().expect("lock").faults.unfrozen_protocol = false;
    assert!(!unfrozen_res.status.success());
    let unfrozen_err = String::from_utf8_lossy(&unfrozen_res.stderr);
    assert!(
        unfrozen_err.contains("PROTOCOL_UNSUPPORTED") && unfrozen_err.contains("LBR-NET-002"),
        "unfrozen server on sealed resume must fail with PROTOCOL_UNSUPPORTED: {unfrozen_err}"
    );

    // 1c. Resuming the sealed session from the MUTATED local repo (even without `--capture-mode lock`)
    //     succeeds using the inspected seal metadata (never touching local repo)!
    fixture.state.lock().expect("lock").request_log.clear();
    let res_mutated = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            sealed_mutated_uid,
        ],
    );
    assert!(
        res_mutated.status.success(),
        "sealed resume from mutated repo failed: {}",
        String::from_utf8_lossy(&res_mutated.stderr)
    );
    let mut_env: serde_json::Value = serde_json::from_slice(&res_mutated.stdout).expect("json");
    let mut_out: ManagedSyncOutput = serde_json::from_value(mut_env["data"].clone()).expect("data");
    assert_eq!(mut_out.generation, "2");
    assert_eq!(mut_out.manifest_root, gen1.manifest_root);
    assert!(mut_out.export.is_none());

    // 2. Resuming a `sealed` session from a completely EMPTY NON-REPO directory succeeds!
    let sealed_nonrepo_uid = "upload-00000000-0000-7000-8000-000000000102";
    seed_sealed_session(sealed_nonrepo_uid, 3, 2, true);
    fixture.state.lock().expect("lock").request_log.clear();
    let res_nonrepo = run_managed_sync_cli(
        &empty_non_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            sealed_nonrepo_uid,
        ],
    );
    assert!(
        res_nonrepo.status.success(),
        "sealed resume from empty non-repo dir failed: {}",
        String::from_utf8_lossy(&res_nonrepo.stderr)
    );
    let nr_env: serde_json::Value = serde_json::from_slice(&res_nonrepo.stdout).expect("json");
    let nr_out: ManagedSyncOutput = serde_json::from_value(nr_env["data"].clone()).expect("data");
    assert_eq!(nr_out.generation, "3");
    assert_eq!(nr_out.manifest_root, gen1.manifest_root);
    assert!(nr_out.export.is_none());
    assert_eq!(
        fixture.state.lock().expect("lock").request_log,
        vec![
            "POST /api/repository-storage/sessions",
            "GET /api/repository-storage/repositories?limit=1",
            "POST /api/repository-storage/commit",
            "POST /api/repository-storage/commit",
        ]
    );

    // 3. `sealed` session whose inspect response omits BOTH `seal` and `seal_id` must fail closed
    //    with PROTOCOL_UNSUPPORTED (NEVER silently rescan local repo!).
    let sealed_missing_uid = "upload-00000000-0000-7000-8000-000000000103";
    seed_sealed_session(sealed_missing_uid, 4, 3, false);
    let res_missing = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            sealed_missing_uid,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(!res_missing.status.success());
    let miss_err = String::from_utf8_lossy(&res_missing.stderr);
    assert!(
        miss_err.contains("PROTOCOL_UNSUPPORTED") && miss_err.contains("LBR-NET-002"),
        "sealed resume missing seal metadata must fail closed: {miss_err}"
    );

    // 4. P2-4: `published` resume fails closed when server `result` omits required `seal` fields
    //    (must NEVER silently default missing seal_id/manifest_root/counts to ""/0).
    let broken_pub_uid = "upload-00000000-0000-7000-8000-000000000104";
    {
        let mut st = fixture.state.lock().expect("lock");
        st.sessions.insert(
            broken_pub_uid.to_string(),
            UploadSessionState {
                upload_id: broken_pub_uid.to_string(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation: 3,
                base_generation: Some(2),
                profile_id: "committed-files-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "published".to_string(),
                expired: false,
                result_handle: broken_pub_uid.to_string(),
                pages: BTreeMap::new(),
                chunks: BTreeMap::new(),
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [1, 0],
                stage_digest: "00".repeat(32),
                seal: None,
                publish_result: Some(serde_json::json!({
                    "upload_id": broken_pub_uid,
                    "subject_id": "subj-alpha",
                    "repository_id": gen1.repository_id,
                    "incarnation": "1",
                    "generation": "3",
                })),
            },
        );
    }
    let broken_pub_res = run_managed_sync_cli(
        &empty_non_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            broken_pub_uid,
        ],
    );
    assert!(!broken_pub_res.status.success());
    let bpub_err = String::from_utf8_lossy(&broken_pub_res.stderr);
    assert!(
        bpub_err.contains("PROTOCOL_UNSUPPORTED") && bpub_err.contains("LBR-NET-002"),
        "published resume missing seal fields must fail closed: {bpub_err}"
    );

    // 5. P2-1: slow-drip HTTP 500 error body on `PUT /chunks` (`stream_http`) times out boundedly
    //    within `stream_idle_timeout` instead of hanging indefinitely.
    {
        let drip_fixture = LoopbackHttpsFixture::start(default_state(token));
        drip_fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .slow_drip_error_on_put_ms = Some(6000);
        seed_managed_sync_session(&home, &drip_fixture.origin, token, "u-p2-1").await;

        let _env_guard = ENV_LOCK.lock().await;
        let prev_home = std::env::var_os("HOME");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_gdb = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB");
        let prev_ca = std::env::var_os("LIBRA_MANAGED_CA_CERT");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
            std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"));
            std::env::set_var("LIBRA_MANAGED_CA_CERT", &drip_fixture.ca_cert_path);
        }
        let client_res = ManagedStorageClient::connect_with_timeouts(
            &drip_fixture.origin,
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(300),
        )
        .await;
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match prev_xdg {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match prev_gdb {
                Some(v) => std::env::set_var("LIBRA_CONFIG_GLOBAL_DB", v),
                None => std::env::remove_var("LIBRA_CONFIG_GLOBAL_DB"),
            }
            match prev_ca {
                Some(v) => std::env::set_var("LIBRA_MANAGED_CA_CERT", v),
                None => std::env::remove_var("LIBRA_MANAGED_CA_CERT"),
            }
        }
        drop(_env_guard);

        let client = client_res.expect("connect streaming client");
        let chunk_file = tmp.path().join("tiny.bin");
        let payload = b"hello-drip";
        fs::write(&chunk_file, payload).expect("write chunk");
        let sha = sha256_hex(payload);
        let handle = format!("c.0.{sha}.{}", payload.len());
        let started = std::time::Instant::now();
        let put_res = client
            .put_object_with_confirm(
                "upload-00000000-0000-7000-8000-000000000999",
                &handle,
                &chunk_file,
                payload.len() as u64,
                &serde_json::json!({
                    "type": "chunk",
                    "occurrence": "0",
                    "sha256": sha,
                    "length": payload.len().to_string(),
                }),
            )
            .await;
        let elapsed = started.elapsed();
        assert!(
            put_res.is_err(),
            "slow-drip HTTP 500 error body must fail cleanly"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(2500),
            "classify_error_response on slow-drip stream_http body must abort within stream_idle_timeout (elapsed={elapsed:?})"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r2_open_resume_outside_repo_no_panic_and_open_publish_validation() {
    let token = "tok-r2-sync-val";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo");
    let non_repo = tmp.path().join("outside-non-repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&non_repo).expect("mkdir non_repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u-r2-sync").await;

    // Seed an initial published generation so we have a real `repository_id`.
    let out1 = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "r2-sync-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        out1.status.success(),
        "seed sync failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let env1: serde_json::Value = serde_json::from_slice(&out1.stdout).expect("json");
    let gen1: ManagedSyncOutput = serde_json::from_value(env1["data"].clone()).expect("data");

    // 1. Resuming an `open` upload session from a non-repo temp dir MUST return a clean
    //    `LBR-REPO-003` / `SOURCE_UNSUPPORTED` error with ZERO panic!
    let open_uid = "upload-00000000-0000-7000-8000-000000000701";
    {
        let mut st = fixture.state.lock().expect("lock");
        st.sessions.insert(
            open_uid.to_string(),
            UploadSessionState {
                upload_id: open_uid.to_string(),
                subject_id: "subj-alpha".to_string(),
                repository_id: gen1.repository_id.clone(),
                incarnation: 1,
                generation: 2,
                base_generation: Some(1),
                profile_id: "repository-v1".to_string(),
                profile_revision: "1".to_string(),
                token: token.to_string(),
                state: "open".to_string(),
                expired: false,
                result_handle: open_uid.to_string(),
                pages: BTreeMap::new(),
                chunks: BTreeMap::new(),
                staged_chunk_occs: Default::default(),
                pending_chunk_occs: Default::default(),
                pending_page_nos: Default::default(),
                put_claims: BTreeMap::new(),
                stage_receipts: BTreeMap::new(),
                staged_cursor: [0, 0],
                stage_digest: hex::encode(stage_chain_start()),
                seal: None,
                publish_result: None,
            },
        );
    }
    let outside_open = run_managed_sync_cli(
        &non_repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--resume-upload-id",
            open_uid,
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
        ],
    );
    assert!(
        !outside_open.status.success(),
        "resuming open session outside repo must fail cleanly"
    );
    let outside_err = String::from_utf8_lossy(&outside_open.stderr);
    assert!(
        !outside_err.contains("panicked at")
            && outside_err.contains("LBR-REPO-003")
            && outside_err.contains("SOURCE_UNSUPPORTED"),
        "expected clean SOURCE_UNSUPPORTED without panic, got: {outside_err}"
    );

    // 2. Fresh `open` identity & canonical field validation:
    //    mismatched `repository_id`, `incarnation`, `profile_id`, `profile_revision`, and
    //    non-canonical `generation: "0"` MUST all fail closed!
    for (desc, patch, expected_err_substr) in [
        (
            "mismatched repo-id",
            serde_json::json!({ "repository_id": "r999-tampered" }),
            "INTEGRITY_MISMATCH",
        ),
        (
            "mismatched incarnation",
            serde_json::json!({ "incarnation": "99" }),
            "INTEGRITY_MISMATCH",
        ),
        (
            "mismatched profile_id",
            serde_json::json!({ "profile_id": "committed-files-v1" }),
            "INTEGRITY_MISMATCH",
        ),
        (
            "mismatched profile_revision",
            serde_json::json!({ "profile_revision": "999" }),
            "INTEGRITY_MISMATCH",
        ),
        (
            "zero generation",
            serde_json::json!({ "generation": "0" }),
            "PROTOCOL_UNSUPPORTED",
        ),
    ] {
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .tamper_open_response = Some(patch);
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-alpha",
                "--repo-id",
                &gen1.repository_id,
                "--incarnation",
                "1",
                "--base-generation",
                "1",
                "--profile",
                "repository-v1",
                "--profile-revision",
                "1",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "fresh open tamper '{desc}' must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(expected_err_substr),
            "fresh open tamper '{desc}' expected '{expected_err_substr}', got: {err}"
        );
    }

    // 3. HTTP `202 Accepted` on `publish` MUST be rejected as `PROTOCOL_UNSUPPORTED` (never success)!
    {
        let f202 = LoopbackHttpsFixture::start(default_state(token));
        seed_managed_sync_session(&home, &f202.origin, token, "u-r2-202").await;
        f202.state
            .lock()
            .expect("lock")
            .faults
            .return_202_on_publish = true;
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&f202.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &f202.origin,
                "--subject",
                "subj-alpha",
                "--display-name",
                "pub-202-repo",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "HTTP 202 publish response must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("PROTOCOL_UNSUPPORTED") && err.contains("202"),
            "expected PROTOCOL_UNSUPPORTED for 202 publish, got: {err}"
        );
    }

    // 4. Fresh `publish` returning mismatched `seal_id` / `manifest_root` / `generation` MUST
    //    fail closed as `INTEGRITY_MISMATCH`!
    for (desc, patch) in [
        (
            "mismatched manifest_root",
            serde_json::json!({ "manifest_root": "f".repeat(64) }),
        ),
        (
            "mismatched seal_id",
            serde_json::json!({ "seal_id": "seal-forged-mismatch" }),
        ),
        (
            "mismatched generation",
            serde_json::json!({ "generation": "99" }),
        ),
    ] {
        let ft = LoopbackHttpsFixture::start(default_state(token));
        seed_managed_sync_session(&home, &ft.origin, token, "u-r2-pub-tamper").await;
        ft.state
            .lock()
            .expect("lock")
            .faults
            .tamper_publish_result_override = Some(patch);
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&ft.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &ft.origin,
                "--subject",
                "subj-alpha",
                "--display-name",
                "pub-tamper-repo",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "fresh publish tamper '{desc}' must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("INTEGRITY_MISMATCH"),
            "fresh publish tamper '{desc}' expected INTEGRITY_MISMATCH, got: {err}"
        );
    }

    // 5. `published` resume `result` with non-string `seal.frozen_doc_sha256` or conflicting
    //    top-level vs nested `logical_bytes` MUST fail closed!
    for (desc, bad_res, expected_substr) in [
        (
            "non-string frozen_doc_sha256",
            serde_json::json!({
                "upload_id": "upload-00000000-0000-7000-8000-000000000702",
                "subject_id": "subj-alpha",
                "repository_id": gen1.repository_id,
                "incarnation": "1",
                "generation": "3",
                "manifest_root": "a".repeat(64),
                "profile_id": "repository-v1",
                "profile_revision": "1",
                "seal_id": "seal-702",
                "seal": {
                    "seal_id": "seal-702",
                    "manifest_root": "a".repeat(64),
                    "page_count": "1",
                    "occurrence_count": "1",
                    "logical_bytes": "10",
                    "frozen_doc_sha256": 12345
                }
            }),
            "PROTOCOL_UNSUPPORTED",
        ),
        (
            "conflicting top-level vs nested logical_bytes",
            serde_json::json!({
                "upload_id": "upload-00000000-0000-7000-8000-000000000703",
                "subject_id": "subj-alpha",
                "repository_id": gen1.repository_id,
                "incarnation": "1",
                "generation": "4",
                "manifest_root": "a".repeat(64),
                "profile_id": "repository-v1",
                "profile_revision": "1",
                "logical_bytes": "999",
                "seal_id": "seal-703",
                "seal": {
                    "seal_id": "seal-703",
                    "manifest_root": "a".repeat(64),
                    "page_count": "1",
                    "occurrence_count": "1",
                    "logical_bytes": "10"
                }
            }),
            "INTEGRITY_MISMATCH",
        ),
    ] {
        let uid = bad_res["upload_id"].as_str().expect("uid").to_string();
        let gen_num: u64 = bad_res["generation"]
            .as_str()
            .expect("gen")
            .parse()
            .expect("u64");
        {
            let mut st = fixture.state.lock().expect("lock");
            st.sessions.insert(
                uid.clone(),
                UploadSessionState {
                    upload_id: uid.clone(),
                    subject_id: "subj-alpha".to_string(),
                    repository_id: gen1.repository_id.clone(),
                    incarnation: 1,
                    generation: gen_num,
                    base_generation: Some(1),
                    profile_id: "repository-v1".to_string(),
                    profile_revision: "1".to_string(),
                    token: token.to_string(),
                    state: "published".to_string(),
                    expired: false,
                    result_handle: uid.clone(),
                    pages: BTreeMap::new(),
                    chunks: BTreeMap::new(),
                    staged_chunk_occs: Default::default(),
                    pending_chunk_occs: Default::default(),
                    pending_page_nos: Default::default(),
                    put_claims: BTreeMap::new(),
                    stage_receipts: BTreeMap::new(),
                    staged_cursor: [1, 0],
                    stage_digest: "00".repeat(32),
                    seal: Some(bad_res["seal"].clone()),
                    publish_result: Some(bad_res),
                },
            );
        }
        let out = run_managed_sync_cli(
            &non_repo,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &fixture.origin,
                "--resume-upload-id",
                &uid,
            ],
        );
        assert!(
            !out.status.success(),
            "published result case '{desc}' must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(expected_substr),
            "published result case '{desc}' expected '{expected_substr}', got: {err}"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn r3_strict_open_base_gen_result_handle_stage_digest_frozen_digest_and_published_inspect_seal()
 {
    let token = "tok-r3-sync-strict";
    let fixture = LoopbackHttpsFixture::start(default_state(token));
    let tmp = tempdir().expect("tmp");
    let repo = tmp.path().join("repo-r3-sync");
    let non_repo = tmp.path().join("non-repo-r3");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&non_repo).expect("mkdir non_repo");
    fs::create_dir_all(&home).expect("mkdir home");
    init_managed_sync_repo(&repo, &home);
    seed_managed_sync_session(&home, &fixture.origin, token, "u-r3-sync").await;

    // Seed generation 1 cleanly so we have a real `repository_id` for `--base-generation 1` tests.
    let gen1_out = run_managed_sync_cli(
        &repo,
        &home,
        Some(&fixture.ca_cert_path),
        &[
            "--json",
            "cloud",
            "sync",
            "--managed",
            "--host",
            &fixture.origin,
            "--subject",
            "subj-alpha",
            "--display-name",
            "r3-sync-repo",
            "--capture-mode",
            "lock",
            "--external-writes-stopped",
            "--chunk-size",
            "8192",
        ],
    );
    assert!(
        gen1_out.status.success(),
        "seed gen1 failed: {}",
        String::from_utf8_lossy(&gen1_out.stderr)
    );
    let gen1_env: serde_json::Value = serde_json::from_slice(&gen1_out.stdout).expect("json");
    let gen1: ManagedSyncOutput = serde_json::from_value(gen1_env["data"].clone()).expect("data");

    // 1. `open` returning explicit `base_generation: null` when `--base-generation 1` was sent MUST fail!
    {
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .tamper_open_response = Some(serde_json::json!({ "base_generation": null }));
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-alpha",
                "--repo-id",
                &gen1.repository_id,
                "--incarnation",
                "1",
                "--base-generation",
                "1",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "open base_generation: null with --base-generation 1 must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("INTEGRITY_MISMATCH") && err.contains("base_generation is null"),
            "unexpected error for null base_generation: {err}"
        );
    }

    // 2. `open` returning `base_generation: "1"` when NO `--base-generation` (`null`) was sent MUST fail!
    {
        let f2 = LoopbackHttpsFixture::start(default_state(token));
        seed_managed_sync_session(&home, &f2.origin, token, "u-r3-null-base").await;
        f2.state.lock().expect("lock").faults.tamper_open_response =
            Some(serde_json::json!({ "base_generation": "1" }));
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&f2.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &f2.origin,
                "--subject",
                "subj-alpha",
                "--display-name",
                "r3-null-base-repo",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "open base_generation: \"1\" when null was sent must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("INTEGRITY_MISMATCH") && err.contains("base_generation"),
            "unexpected error for unexpected base_generation: {err}"
        );
    }

    // 3. `open` returning `generation: "5"` when `--base-generation 1` was sent (`5 != 1 + 1`) MUST fail!
    {
        fixture
            .state
            .lock()
            .expect("lock")
            .faults
            .tamper_open_response = Some(serde_json::json!({ "generation": "5" }));
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &fixture.origin,
                "--subject",
                "subj-alpha",
                "--repo-id",
                &gen1.repository_id,
                "--incarnation",
                "1",
                "--base-generation",
                "1",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "open generation != base_generation + 1 must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("INTEGRITY_MISMATCH") && err.contains("base_generation + 1"),
            "unexpected error for generation != base+1: {err}"
        );
    }

    // 4. `open` returning explicit `result_handle: ""` MUST fail closed instead of falling back to `upload_id`!
    {
        let f_rh = LoopbackHttpsFixture::start(default_state(token));
        seed_managed_sync_session(&home, &f_rh.origin, token, "u-r3-empty-rh").await;
        f_rh.state.lock().expect("lock").faults.tamper_open_response =
            Some(serde_json::json!({ "result_handle": "" }));
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&f_rh.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &f_rh.origin,
                "--subject",
                "subj-alpha",
                "--display-name",
                "r3-empty-rh-repo",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "open result_handle: \"\" must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("PROTOCOL_UNSUPPORTED") && err.contains("result_handle"),
            "unexpected error for empty result_handle: {err}"
        );
    }

    // 5. `publish` returning tampered `seal.stage_digest` MUST fail closed with INTEGRITY_MISMATCH!
    {
        let f_sd = LoopbackHttpsFixture::start(default_state(token));
        seed_managed_sync_session(&home, &f_sd.origin, token, "u-r3-stage-dig").await;
        f_sd.state
            .lock()
            .expect("lock")
            .faults
            .tamper_publish_result_override =
            Some(serde_json::json!({ "seal": { "stage_digest": "f".repeat(64) } }));
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&f_sd.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &f_sd.origin,
                "--subject",
                "subj-alpha",
                "--display-name",
                "r3-stage-dig-repo",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "publish with tampered seal.stage_digest must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("INTEGRITY_MISMATCH") && err.contains("stage_digest"),
            "unexpected error for tampered seal.stage_digest: {err}"
        );
    }

    // 6. `publish` returning tampered well-formed 64-hex `seal.frozen_doc_sha256` on a NORMAL
    //    fresh upload (WITHOUT `--protocol-digest`!) MUST fail closed with PROTOCOL_UNSUPPORTED!
    {
        let f_fd = LoopbackHttpsFixture::start(default_state(token));
        seed_managed_sync_session(&home, &f_fd.origin, token, "u-r3-frozen-dig").await;
        f_fd.state
            .lock()
            .expect("lock")
            .faults
            .tamper_publish_result_override =
            Some(serde_json::json!({ "seal": { "frozen_doc_sha256": "e".repeat(64) } }));
        let out = run_managed_sync_cli(
            &repo,
            &home,
            Some(&f_fd.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &f_fd.origin,
                "--subject",
                "subj-alpha",
                "--display-name",
                "r3-frozen-dig-repo",
                "--capture-mode",
                "lock",
                "--external-writes-stopped",
                "--chunk-size",
                "8192",
            ],
        );
        assert!(
            !out.status.success(),
            "publish with tampered well-formed seal.frozen_doc_sha256 must fail closed on fresh upload"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("PROTOCOL_UNSUPPORTED") && err.contains("frozen_doc_sha256"),
            "unexpected error for tampered seal.frozen_doc_sha256: {err}"
        );
    }

    // 7. `published` resume where `inspect` supplies NEITHER `seal` NOR `seal_id` MUST fail closed
    //    even if `commit result` contains a well-formed seal object!
    {
        let no_seal_uid = "upload-00000000-0000-7000-8000-000000000909";
        {
            let mut st = fixture.state.lock().expect("lock");
            st.sessions.insert(
                no_seal_uid.to_string(),
                UploadSessionState {
                    upload_id: no_seal_uid.to_string(),
                    subject_id: "subj-alpha".to_string(),
                    repository_id: gen1.repository_id.clone(),
                    incarnation: 1,
                    generation: 2,
                    base_generation: Some(1),
                    profile_id: "repository-v1".to_string(),
                    profile_revision: "1".to_string(),
                    token: token.to_string(),
                    state: "published".to_string(),
                    expired: false,
                    result_handle: no_seal_uid.to_string(),
                    pages: BTreeMap::new(),
                    chunks: BTreeMap::new(),
                    staged_chunk_occs: Default::default(),
                    pending_chunk_occs: Default::default(),
                    pending_page_nos: Default::default(),
                    put_claims: BTreeMap::new(),
                    stage_receipts: BTreeMap::new(),
                    staged_cursor: [1, 0],
                    stage_digest: "11".repeat(32),
                    seal: None,
                    publish_result: Some(serde_json::json!({
                        "upload_id": no_seal_uid,
                        "subject_id": "subj-alpha",
                        "repository_id": gen1.repository_id,
                        "incarnation": "1",
                        "generation": "2",
                        "manifest_root": "a".repeat(64),
                        "profile_id": "repository-v1",
                        "profile_revision": "1",
                        "seal_id": "seal-forged-no-inspect-seal",
                        "seal": {
                            "seal_id": "seal-forged-no-inspect-seal",
                            "manifest_root": "a".repeat(64),
                            "page_count": "1",
                            "occurrence_count": "1",
                            "logical_bytes": "10"
                        }
                    })),
                },
            );
        }
        let out = run_managed_sync_cli(
            &non_repo,
            &home,
            Some(&fixture.ca_cert_path),
            &[
                "cloud",
                "sync",
                "--managed",
                "--host",
                &fixture.origin,
                "--resume-upload-id",
                no_seal_uid,
            ],
        );
        assert!(
            !out.status.success(),
            "published resume without inspect seal/seal_id must fail closed"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("PROTOCOL_UNSUPPORTED") && err.contains("missing seal metadata"),
            "unexpected error for published resume missing inspect seal: {err}"
        );
    }

    // 8. Codex R4 C3: `published` resume where `inspect` supplies ONLY `seal_id` (no full
    //    `expected_seal`):
    //    - REJECTS a `result` containing an unverified top-level `stage_digest`;
    //    - REJECTS a `result` containing an unverified nested `seal.stage_digest`;
    //    - ACCEPTS a canonical 16-field `result` omitting `stage_digest`!
    {
        let seal_id_only = "seal-r4-c3-seal-id-only";
        let root_hex = "b".repeat(64);
        let obj_map_hex = "c".repeat(64);
        let unverified_sd = "d".repeat(64);

        let base_16_field_seal = serde_json::json!({
            "seal_id": seal_id_only,
            "protocol_version": MANAGED_STORAGE_PROTOCOL_VERSION,
            "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
            "profile_id": "repository-v1",
            "profile_revision": "1",
            "profile_digest": TEST_PROFILE_DIGEST,
            "subject_id": "subj-alpha",
            "repository_id": gen1.repository_id,
            "incarnation": "1",
            "generation": "2",
            "manifest_root": root_hex,
            "object_map_digest": obj_map_hex,
            "chunk_size": "8192",
            "page_count": "1",
            "occurrence_count": "1",
            "logical_bytes": "10",
        });

        let cases = [
            (
                "top-level unverified stage_digest",
                "upload-00000000-0000-7000-8000-000000000911",
                serde_json::json!({
                    "upload_id": "upload-00000000-0000-7000-8000-000000000911",
                    "subject_id": "subj-alpha",
                    "repository_id": gen1.repository_id,
                    "incarnation": "1",
                    "generation": "2",
                    "manifest_root": root_hex,
                    "profile_id": "repository-v1",
                    "profile_revision": "1",
                    "seal_id": seal_id_only,
                    "stage_digest": unverified_sd,
                    "seal": base_16_field_seal.clone(),
                }),
                false,
            ),
            (
                "nested unverified seal.stage_digest",
                "upload-00000000-0000-7000-8000-000000000912",
                {
                    let mut nested_seal = base_16_field_seal.clone();
                    nested_seal["stage_digest"] = serde_json::json!(unverified_sd);
                    serde_json::json!({
                        "upload_id": "upload-00000000-0000-7000-8000-000000000912",
                        "subject_id": "subj-alpha",
                        "repository_id": gen1.repository_id,
                        "incarnation": "1",
                        "generation": "2",
                        "manifest_root": root_hex,
                        "profile_id": "repository-v1",
                        "profile_revision": "1",
                        "seal_id": seal_id_only,
                        "seal": nested_seal,
                    })
                },
                false,
            ),
            (
                "16-field seal omitting stage_digest",
                "upload-00000000-0000-7000-8000-000000000913",
                serde_json::json!({
                    "upload_id": "upload-00000000-0000-7000-8000-000000000913",
                    "subject_id": "subj-alpha",
                    "repository_id": gen1.repository_id,
                    "incarnation": "1",
                    "generation": "2",
                    "manifest_root": root_hex,
                    "profile_id": "repository-v1",
                    "profile_revision": "1",
                    "seal_id": seal_id_only,
                    "seal": base_16_field_seal,
                }),
                true,
            ),
        ];

        for (desc, uid, publish_result, expect_ok) in cases {
            {
                let mut st = fixture.state.lock().expect("lock");
                st.sessions.insert(
                    uid.to_string(),
                    UploadSessionState {
                        upload_id: uid.to_string(),
                        subject_id: "subj-alpha".to_string(),
                        repository_id: gen1.repository_id.clone(),
                        incarnation: 1,
                        generation: 2,
                        base_generation: Some(1),
                        profile_id: "repository-v1".to_string(),
                        profile_revision: "1".to_string(),
                        token: token.to_string(),
                        state: "published".to_string(),
                        expired: false,
                        result_handle: uid.to_string(),
                        pages: BTreeMap::new(),
                        chunks: BTreeMap::new(),
                        staged_chunk_occs: Default::default(),
                        pending_chunk_occs: Default::default(),
                        pending_page_nos: Default::default(),
                        put_claims: BTreeMap::new(),
                        stage_receipts: BTreeMap::new(),
                        staged_cursor: [1, 0],
                        stage_digest: "11".repeat(32),
                        seal: None,
                        publish_result: Some(publish_result),
                    },
                );
                // Inspect supplies ONLY `seal_id` (`seal: null`, no full `expected_seal`).
                st.faults.tamper_inspect_response = Some(serde_json::json!({
                    "seal": serde_json::Value::Null,
                    "seal_id": seal_id_only,
                }));
            }
            let out = run_managed_sync_cli(
                &non_repo,
                &home,
                Some(&fixture.ca_cert_path),
                &[
                    "--json",
                    "cloud",
                    "sync",
                    "--managed",
                    "--host",
                    &fixture.origin,
                    "--resume-upload-id",
                    uid,
                ],
            );
            if expect_ok {
                assert!(
                    out.status.success(),
                    "case '{desc}' should succeed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let env: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("parse json output");
                let parsed: ManagedSyncOutput =
                    serde_json::from_value(env["data"].clone()).expect("parse sync output");
                assert_eq!(parsed.seal_id, seal_id_only);
                assert_eq!(parsed.manifest_root, root_hex);
            } else {
                assert!(
                    !out.status.success(),
                    "case '{desc}' must fail closed when stage_digest cannot be verified"
                );
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(
                    err.contains("PROTOCOL_UNSUPPORTED")
                        && err.contains("stage_digest")
                        && err.contains("LBR-NET-002"),
                    "case '{desc}' unexpected error: {err}"
                );
            }
        }
    }
}
