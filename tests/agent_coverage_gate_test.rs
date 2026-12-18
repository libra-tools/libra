//! plan-20260713 DR-05c-0 — live coverage-gate integration tests.
//!
//! Drives the real CLI hook entry (`libra agent hooks claude-code stop`)
//! end-to-end against a tempdir repo + fake `LIBRA_TEST_HOME`, then inspects
//! the checkpoint catalog (CLI JSON) and the `agent_coverage_claim` /
//! `agent_coverage_revision` tables (direct read-only SQLite) to pin the
//! gate's externally observable guarantees:
//!
//! - a repeated TurnEnd over unchanged content appends NO second checkpoint
//!   (`live_repeat_turn_noops_via_coverage_gate`);
//! - a truncated turn later completed advances ONE claim through two
//!   revisions — both checkpoints stay visible, supersede lives in the
//!   revision table, never on `agent_checkpoint`
//!   (`coverage_same_turn_truncated_then_complete_single_current_revision`);
//! - concurrent writers on the same content produce exactly one append
//!   (`coverage_gate_concurrent_writers_single_append`);
//! - a still-live foreign reservation is a visible replayable error, never a
//!   silent successful no-op (`coverage_gate_inflight_only_fails_visibly`);
//! - a missing/broken claim gate fails the write CLOSED — no ungated append
//!   (`coverage_gate_db_error_does_not_append`).

#[cfg(feature = "storage-sqlite")]
use std::{
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use libra::internal::ai::{
    coverage_gate::{
        LiveClaimCommitPlan, ReservedTurnClaim, VersionedLiveClaimCommitPlan,
        VersionedReservedTurnClaim,
    },
    observed_agents::Completeness,
};
#[cfg(feature = "storage-sqlite")]
use libra::{
    internal::{
        ai::{history::HistoryManager, observed_agents::claude_project_slug},
        branch::TRACES_BRANCH,
        metadata::{MetadataKv, MetadataScope, MetadataValueType},
    },
    utils::{client_storage::ClientStorage, object::write_git_object},
};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement, Value as SqlValue};
#[cfg(feature = "storage-sqlite")]
use serde_json::{Value, json};
#[cfg(feature = "storage-sqlite")]
use tempfile::TempDir;

#[cfg(feature = "storage-sqlite")]
fn sqlite_url(path: &Path, query: Option<&str>) -> String {
    #[cfg(windows)]
    let normalized = {
        let text = path.to_string_lossy().replace('\\', "/");
        if let Some(rest) = text.strip_prefix("//?/") {
            if rest
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"UNC/"))
            {
                format!("//{}", &rest[4..])
            } else {
                rest.to_string()
            }
        } else {
            text
        }
    };
    #[cfg(not(windows))]
    let normalized = path.display().to_string();
    match query {
        Some(q) => format!("sqlite://{normalized}?{q}"),
        None => format!("sqlite://{normalized}"),
    }
}

#[cfg(feature = "storage-sqlite")]
struct HookRepo {
    _tmp: TempDir,
    repo: PathBuf,
    home: PathBuf,
}

#[cfg(feature = "storage-sqlite")]
impl HookRepo {
    fn init() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        // The verified hook cwd is canonicalized before Claude's project
        // slug is derived. Canonical fixture paths avoid the macOS
        // `/var -> /private/var` alias yielding a different source root.
        let this = Self {
            _tmp: tmp,
            repo: repo.canonicalize().expect("canonical repo dir"),
            home: home.canonicalize().expect("canonical fake home"),
        };
        let out = this.run(&["init"], None);
        assert!(
            out.status.success(),
            "libra init failed: {}",
            describe(&out)
        );
        this
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("LIBRA_TEST_HOME", &self.home)
            .env_remove("CODEX_HOME");
        cmd
    }

    /// A realtime hook only queues its event: run it without its detached
    /// consumer (debug-build seam), then one consumer, and report the hook's
    /// failure or else the consumer's status with both outputs. A delivery
    /// the consumer could not store is dropped, as a failed hook was before.
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Output {
        if !args.iter().take(3).any(|arg| *arg == "hooks") {
            return self.run_raw(args, stdin, &[]);
        }
        let queued = self.run_raw(
            args,
            stdin,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CAPTURE_SPOOL_NO_CONSUMER", "1"),
            ],
        );
        if !queued.status.success() {
            return queued;
        }
        let consumer = self.drain_once();
        let mut stdout = queued.stdout;
        stdout.extend(consumer.stdout);
        let mut stderr = queued.stderr;
        stderr.extend(consumer.stderr);
        Output {
            status: consumer.status,
            stdout,
            stderr,
        }
    }

    /// One consumer run; anything it could not store is dropped.
    fn drain_once(&self) -> Output {
        let consumer = self.run_raw(&["__capture-spool-drain"], None, &[]);
        if !consumer.status.success()
            && let Ok(entries) =
                std::fs::read_dir(self.repo.join(".libra/private/capture-spool/ready"))
        {
            for entry in entries {
                std::fs::remove_file(entry.expect("ready entry").path())
                    .expect("drop an abandoned delivery");
            }
        }
        consumer
    }

    fn run_raw(&self, args: &[&str], stdin: Option<&str>, envs: &[(&str, &str)]) -> Output {
        let mut cmd = self.command();
        cmd.args(args);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        if let Some(input) = stdin {
            cmd.stdin(Stdio::piped());
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn libra");
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .expect("stdin piped")
                .write_all(input.as_bytes())
                .expect("write stdin");
            child.wait_with_output().expect("wait libra")
        } else {
            cmd.output().expect("run libra")
        }
    }

    fn hook(&self, envelope: &str) -> Output {
        self.run(&["agent", "hooks", "claude-code", "stop"], Some(envelope))
    }

    fn spawn_hook(&self) -> std::process::Child {
        let mut cmd = self.command();
        cmd.env("LIBRA_TEST", "1")
            .env("LIBRA_TEST_CAPTURE_SPOOL_NO_CONSUMER", "1")
            .args(["agent", "hooks", "claude-code", "stop"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.spawn().expect("spawn hook")
    }

    fn checkpoints(&self) -> Vec<Value> {
        let out = self.run(&["agent", "checkpoint", "list", "--json"], None);
        assert!(out.status.success(), "checkpoint list: {}", describe(&out));
        let parsed: Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).expect("json");
        parsed["data"]["checkpoints"]
            .as_array()
            .expect("checkpoints array")
            .clone()
    }

    fn envelope(&self, hook_event_name: &str, session_id: &str) -> String {
        json!({
            "hook_event_name": hook_event_name,
            "session_id": session_id,
            "cwd": self.repo.to_string_lossy(),
            // The hook-provided locator is deliberately false: capture must
            // derive Claude's source from the verified cwd and session id.
            "transcript_path": self.home.join("untrusted-hook-pointer.jsonl").to_string_lossy(),
        })
        .to_string()
    }

    /// Write a coverage-v1-parseable Claude transcript at the native path
    /// `claude_session_dir(verified_cwd)/<session_id>.jsonl`. The child hook
    /// process maps this fake home through `LIBRA_TEST_HOME`.
    fn write_transcript(&self, session_id: &str, content: &str) {
        let dir = self
            .home
            .join(".claude")
            .join("projects")
            .join(claude_project_slug(&self.repo));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{session_id}.jsonl"));
        std::fs::write(&path, content).unwrap();
    }

    /// Make object publication fail after the checkpoint writer has acquired
    /// its marker. This is a real filesystem condition, rather than a
    /// production-binary test environment switch.
    fn block_object_directory(&self) {
        let objects = self.repo.join(".libra").join("objects");
        let preserved = self.repo.join(".libra").join("objects-preserved");
        if objects.exists() {
            std::fs::rename(&objects, &preserved).expect("preserve objects directory");
        }
        std::fs::write(&objects, "not a directory").expect("block objects directory");
    }

    /// Catalog tables live in `capture.db` once the capture store opens.
    fn catalog_path(&self) -> std::path::PathBuf {
        let capture = self.repo.join(".libra").join("private").join("capture.db");
        if capture.is_file() {
            capture
        } else {
            self.repo.join(".libra").join("libra.db")
        }
    }

    async fn db(&self) -> DatabaseConnection {
        let url = sqlite_url(&self.catalog_path(), Some("mode=ro"));
        Database::connect(url).await.expect("open capture catalog")
    }

    async fn query_rows(&self, sql: &str) -> Vec<sea_orm::QueryResult> {
        // Repository tables stay in libra.db; catalog tables are in capture.db.
        let conn = if sql.contains("metadata_kv")
            || sql.contains("object_index")
            || sql.contains("FROM reference")
        {
            let url = sqlite_url(&self.repo.join(".libra").join("libra.db"), Some("mode=ro"));
            Database::connect(url).await.expect("open libra.db")
        } else {
            self.db().await
        };
        conn.query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            sql.to_string(),
        ))
        .await
        .expect("query")
    }
}

#[cfg(feature = "storage-sqlite")]
fn describe(out: &Output) -> String {
    format!(
        "status: {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    )
}

#[cfg(feature = "storage-sqlite")]
const TURN_COMPLETE: &str = concat!(
    r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"run it"}}"#,
    "\n",
    r#"{"type":"assistant","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#,
    "\n",
);

/// Same logical turn (`u1`) but with a truncated assistant line — parses as
/// `incomplete` with a different digest.
#[cfg(feature = "storage-sqlite")]
const TURN_TRUNCATED: &str = concat!(
    r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"run it"}}"#,
    "\n",
    r#"{"type":"assistant","uuid":"a1","message":{"role":"assistant","content":[{"type":"te"#,
);

/// Pure contract check: this case does not start or simulate a provider
/// Session. It pins the old struct literals while exercising the separate
/// per-claim version carrier needed by pending recovery.
#[test]
fn cov2_v1_claim_and_legacy_literals_stay_valid() {
    let v1 = ReservedTurnClaim {
        logical_turn_key: "same-logical-key".to_owned(),
        coverage_digest: "a".repeat(64),
        completeness: Completeness::Complete,
        fence_token: 1,
        next_revision: 1,
    };
    let v2 = ReservedTurnClaim {
        coverage_digest: "b".repeat(64),
        ..v1.clone()
    };
    let legacy = LiveClaimCommitPlan {
        source_channel: "live",
        session_id: "legacy-session".to_owned(),
        checkpoint_id: "legacy-checkpoint".to_owned(),
        owner: "legacy-owner".to_owned(),
        parent_commit: None,
        created_at: 1,
        now_ms: 1,
        claims: vec![v1.clone(), v2.clone()],
        import_session: None,
        import_identity: None,
        capture_scope: None,
    };
    let claims = [
        VersionedReservedTurnClaim::new(1, v1).expect("v1 carrier"),
        VersionedReservedTurnClaim::new(2, v2).expect("v2 carrier"),
    ];
    let bound = VersionedLiveClaimCommitPlan::new(legacy, &claims)
        .expect("same logical key is distinct across versions");
    assert_eq!(
        bound
            .claims()
            .map(|(version, claim)| (version.as_i64(), claim.logical_turn_key.as_str()))
            .collect::<Vec<_>>(),
        [(1, "same-logical-key"), (2, "same-logical-key")]
    );
    assert_eq!(bound.ordinary().claims.len(), 2);
    assert!(VersionedReservedTurnClaim::new(3, claims[0].claim.clone()).is_err());
}

/// DB-owned lifecycle gate: these values deliberately have no authenticated
/// codec or model Session. Clean, GC, and erasure must act on the private
/// scope without decoding either map or treating its OID-looking contents as
/// object roots. A real cloud snapshot is a separate endpoint-dependent gate.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn cov2_identity_v2_lifecycle_erasure_and_gc_exclusion() {
    let repo = HookRepo::init();
    let db_path = repo.repo.join(".libra/libra.db");
    let conn = Database::connect(sqlite_url(&db_path, Some("mode=rw")))
        .await
        .expect("open writable repository DB");
    let backend = conn.get_database_backend();
    let session_id = "cov2-private-lifecycle";
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, stopped_at
         ) VALUES (?, 'claude_code', 'cov2-private-provider', 'stopped', ?, '{}', '{}', 1, 2, 3)",
        [
            SqlValue::from(session_id),
            SqlValue::from(repo.repo.to_string_lossy().to_string()),
        ],
    ))
    .await
    .expect("seed stopped local session");
    let old_checkpoint_at = chrono::Utc::now().timestamp() - 2 * 86_400;
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, scope, parent_commit, tree_oid,
            metadata_blob_oid, traces_commit, created_at
         ) VALUES ('cov2-private-old-checkpoint', ?, 'committed', ?, ?, ?, '', ?)",
        [
            SqlValue::from(session_id),
            SqlValue::from("1".repeat(40)),
            SqlValue::from("2".repeat(40)),
            SqlValue::from("3".repeat(40)),
            SqlValue::from(old_checkpoint_at),
        ],
    ))
    .await
    .expect("seed DB-only expired checkpoint");

    let store = repo.repo.join(".libra");
    let v1_oid = write_git_object(&store, "blob", b"cov2-private-v1-gc-control")
        .expect("write v1 private GC control")
        .to_string();
    let v2_oid = write_git_object(&store, "blob", b"cov2-private-v2-gc-control")
        .expect("write v2 private GC control")
        .to_string();
    let loose_path = |oid: &str| store.join("objects").join(&oid[..2]).join(&oid[2..]);
    for oid in [&v1_oid, &v2_oid] {
        #[cfg(windows)]
        {
            let path = loose_path(oid);
            let was_readonly = std::fs::metadata(&path)
                .expect("stat private GC control")
                .permissions()
                .readonly();
            if was_readonly {
                let mut perms = std::fs::metadata(&path)
                    .expect("stat private GC control")
                    .permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                std::fs::set_permissions(&path, perms).expect("clear read-only private GC control");
            }
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open private GC control");
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1))
                .expect("age private GC control");
            drop(file);
            if was_readonly {
                let mut perms = std::fs::metadata(&path)
                    .expect("stat private GC control")
                    .permissions();
                perms.set_readonly(true);
                std::fs::set_permissions(&path, perms)
                    .expect("restore read-only private GC control");
            }
        }
        #[cfg(not(windows))]
        {
            std::fs::File::open(loose_path(oid))
                .expect("open private GC control")
                .set_modified(UNIX_EPOCH + Duration::from_secs(1))
                .expect("age private GC control");
        }
    }
    for (key, oid) in [("identity-v1", &v1_oid), ("identity-v2", &v2_oid)] {
        MetadataKv::set_with_conn(
            &conn,
            MetadataScope::AgentReasoningIdentity,
            session_id,
            key,
            &json!({"root": oid}).to_string(),
            MetadataValueType::Text,
        )
        .await
        .expect("seed private identity map key");
    }
    conn.close()
        .await
        .expect("release writable seed connection");

    const PRIVATE_ROWS_SQL: &str = "SELECT `key`, value FROM metadata_kv
         WHERE scope = 'agent_reasoning_identity'
           AND target = 'cov2-private-lifecycle' ORDER BY `key`";
    let entries = |rows: Vec<sea_orm::QueryResult>| {
        rows.iter()
            .map(|row| {
                (
                    row.try_get_by::<String, _>("key").expect("private key"),
                    row.try_get_by::<String, _>("value").expect("private value"),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = entries(repo.query_rows(PRIVATE_ROWS_SQL).await);
    assert_eq!(
        before,
        vec![
            (
                "identity-v1".to_owned(),
                json!({"root": &v1_oid}).to_string()
            ),
            (
                "identity-v2".to_owned(),
                json!({"root": &v2_oid}).to_string()
            ),
        ],
        "both private map keys and values share the session scope"
    );

    let cleaned = repo.run(&["agent", "clean", "--gc", "--retention-days", "1"], None);
    assert!(
        cleaned.status.success(),
        "retention clean: {}",
        describe(&cleaned)
    );
    assert!(
        repo.query_rows(
            "SELECT checkpoint_id FROM agent_checkpoint
             WHERE checkpoint_id = 'cov2-private-old-checkpoint'",
        )
        .await
        .is_empty(),
        "retention removes the expired checkpoint"
    );
    assert_eq!(
        entries(repo.query_rows(PRIVATE_ROWS_SQL).await),
        before,
        "retention keeps both session-owned identity maps unchanged until erasure"
    );

    let first_gc = repo.run(&["maintenance", "run", "--task", "gc"], None);
    assert!(
        first_gc.status.success(),
        "first GC: {}",
        describe(&first_gc)
    );
    let ledger_path = store.join("gc-prune-candidates.json");
    let mut ledger: Value =
        serde_json::from_slice(&std::fs::read(&ledger_path).expect("first GC candidate ledger"))
            .expect("parse GC candidate ledger");
    let candidates = ledger.as_object_mut().expect("GC candidate map");
    for oid in [&v1_oid, &v2_oid] {
        *candidates
            .get_mut(oid)
            .expect("private map value must not root its orphan object") = json!(1);
    }
    std::fs::write(
        &ledger_path,
        serde_json::to_vec(&ledger).expect("encode aged ledger"),
    )
    .expect("age private GC candidates");
    let second_gc = repo.run(&["maintenance", "run", "--task", "gc"], None);
    assert!(
        second_gc.status.success(),
        "second GC: {}",
        describe(&second_gc)
    );
    for oid in [&v1_oid, &v2_oid] {
        assert!(
            !loose_path(oid).exists(),
            "private map key must not retain an otherwise orphan object"
        );
    }
    assert_eq!(
        entries(repo.query_rows(PRIVATE_ROWS_SQL).await),
        before,
        "GC must not delete or rewrite either map"
    );

    let conn = Database::connect(sqlite_url(&db_path, Some("mode=rw")))
        .await
        .expect("open DB for local erasure");
    let history = HistoryManager::new_with_ref(
        Arc::new(ClientStorage::try_init(store.join("objects")).expect("storage")),
        store,
        Arc::new(conn.clone()),
        TRACES_BRANCH,
    );
    assert!(
        history
            .erase_session_local(session_id)
            .await
            .expect("erase private-map owner")
            .session_deleted
    );
    assert!(
        repo.query_rows(PRIVATE_ROWS_SQL).await.is_empty(),
        "erasure removes both private keys by scope and session target"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn live_repeat_turn_noops_via_coverage_gate() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-repeat", TURN_COMPLETE);
    let envelope = repo.envelope("Stop", "sess-repeat");

    let first = repo.hook(&envelope);
    assert!(first.status.success(), "first stop: {}", describe(&first));
    assert_eq!(repo.checkpoints().len(), 1, "first stop appends once");

    // Identical content again: the gate must no-op, not append a duplicate.
    let second = repo.hook(&envelope);
    assert!(
        second.status.success(),
        "second stop: {}",
        describe(&second)
    );
    assert_eq!(
        repo.checkpoints().len(),
        1,
        "repeated TurnEnd over unchanged content must not append a second checkpoint"
    );

    // One committed claim, revision 1, and exactly one revision row.
    let claims = repo
        .query_rows(
            "SELECT state, revision, completeness FROM agent_coverage_claim \
             WHERE logical_turn_key = 'u1'",
        )
        .await;
    assert_eq!(claims.len(), 1);
    let state: String = claims[0].try_get_by("state").unwrap();
    let revision: i64 = claims[0].try_get_by("revision").unwrap();
    assert_eq!(state, "catalog_committed");
    assert_eq!(revision, 1);
    let revisions = repo
        .query_rows("SELECT revision FROM agent_coverage_revision WHERE logical_turn_key = 'u1'")
        .await;
    assert_eq!(revisions.len(), 1);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn coverage_same_turn_truncated_then_complete_single_current_revision() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-upgrade", TURN_TRUNCATED);
    let envelope = repo.envelope("Stop", "sess-upgrade");

    let first = repo.hook(&envelope);
    assert!(first.status.success(), "first stop: {}", describe(&first));
    assert_eq!(repo.checkpoints().len(), 1);

    // The agent finishes flushing: same logical turn, now complete.
    repo.write_transcript("sess-upgrade", TURN_COMPLETE);
    let second = repo.hook(&envelope);
    assert!(
        second.status.success(),
        "second stop: {}",
        describe(&second)
    );

    // Both checkpoints stay visible (ADR-DR-16: no checkpoint-level
    // supersede) …
    assert_eq!(
        repo.checkpoints().len(),
        2,
        "upgrade appends a new checkpoint without hiding the old one"
    );
    // … while the CLAIM advanced through two revisions to a single current
    // complete one.
    let claims = repo
        .query_rows(
            "SELECT state, revision, completeness FROM agent_coverage_claim \
             WHERE logical_turn_key = 'u1'",
        )
        .await;
    assert_eq!(claims.len(), 1, "one claim row per logical turn");
    let state: String = claims[0].try_get_by("state").unwrap();
    let revision: i64 = claims[0].try_get_by("revision").unwrap();
    let completeness: String = claims[0].try_get_by("completeness").unwrap();
    assert_eq!(state, "catalog_committed");
    assert_eq!(revision, 2, "incomplete→complete advanced the revision");
    assert_eq!(completeness, "complete");
    let revisions = repo
        .query_rows(
            "SELECT revision, completeness FROM agent_coverage_revision \
             WHERE logical_turn_key = 'u1' ORDER BY revision",
        )
        .await;
    assert_eq!(revisions.len(), 2, "append-only history keeps both");
    let r1: String = revisions[0].try_get_by("completeness").unwrap();
    let r2: String = revisions[1].try_get_by("completeness").unwrap();
    assert_eq!((r1.as_str(), r2.as_str()), ("incomplete", "complete"));

    // A third stop with the same complete content: no third append.
    let third = repo.hook(&envelope);
    assert!(third.status.success(), "third stop: {}", describe(&third));
    assert_eq!(repo.checkpoints().len(), 2);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn coverage_gate_concurrent_writers_single_append() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-race", TURN_COMPLETE);
    // Session must exist before the race so both writers contend on the
    // claim gate rather than on session creation.
    let start_envelope = repo.envelope("SessionStart", "sess-race");
    let start = repo.run(
        &["agent", "hooks", "claude-code", "session-start"],
        Some(&start_envelope),
    );
    assert!(
        start.status.success(),
        "session-start: {}",
        describe(&start)
    );

    let envelope = repo.envelope("Stop", "sess-race");
    let mut children = Vec::new();
    for _ in 0..2 {
        let mut child = repo.spawn_hook();
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(envelope.as_bytes())
            .expect("write envelope");
        drop(child.stdin.take());
        children.push(child);
    }
    let mut successes = 0;
    for child in children {
        let out = child.wait_with_output().expect("wait hook");
        if out.status.success() {
            successes += 1;
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(
                    "capture could not be completed; retry the hook or inspect the local repository"
                ),
                "loser must fail with the sanitized retry direction: {}",
                describe(&out)
            );
            assert!(
                !stderr.contains("foreign-owner") && !stderr.contains("foreign-digest"),
                "foreign reservation details must not escape the capture boundary: {}",
                describe(&out)
            );
        }
    }
    assert!(successes >= 1, "one concurrent writer must commit");
    // Both hooks queued the same event; one consumer stores it.
    let stored = repo.drain_once();
    assert!(stored.status.success(), "{}", describe(&stored));

    assert_eq!(
        repo.checkpoints().len(),
        1,
        "exactly one checkpoint for the same content under concurrency"
    );
    let claims = repo
        .query_rows("SELECT state FROM agent_coverage_claim WHERE logical_turn_key = 'u1'")
        .await;
    assert_eq!(claims.len(), 1);
    let state: String = claims[0].try_get_by("state").unwrap();
    assert_eq!(state, "catalog_committed");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn coverage_gate_inflight_only_fails_visibly() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-inflight", TURN_COMPLETE);
    let start_envelope = repo.envelope("SessionStart", "sess-inflight");
    let start = repo.run(
        &["agent", "hooks", "claude-code", "session-start"],
        Some(&start_envelope),
    );
    assert!(
        start.status.success(),
        "session-start: {}",
        describe(&start)
    );

    let url = sqlite_url(&repo.catalog_path(), Some("mode=rw"));
    let conn = Database::connect(url).await.expect("open rw");
    let inserted = conn
        .execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO agent_coverage_claim (
                session_id, logical_turn_key, coverage_schema_version,
                coverage_digest, completeness, revision, state, owner,
                lease_expires_at, fence_token, source_channel, created_at, updated_at
             ) SELECT session_id, 'u1', 1, 'foreign-digest', 'complete', 0,
                      'reserved_live', 'foreign-owner', 4102444800000, 1, 'live', 0, 0
               FROM agent_session WHERE provider_session_id = ?",
            ["sess-inflight".into()],
        ))
        .await
        .expect("insert foreign reservation");
    assert_eq!(inserted.rows_affected(), 1);

    let blocked = repo.hook(&repo.envelope("Stop", "sess-inflight"));
    assert!(
        !blocked.status.success(),
        "an uncovered in-flight turn must not report success: {}",
        describe(&blocked)
    );
    // The hook only queued the event; the consumer reports the failure with
    // its fixed, content-free direction and keeps the event in quarantine.
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains(
            "queued capture event(s) could not be stored and were moved to quarantine; run `libra agent doctor`"
        ),
        "failure must give the caller the sanitized retry direction: {}",
        describe(&blocked)
    );
    assert!(
        !stderr.contains("foreign-owner") && !stderr.contains("foreign-digest"),
        "foreign reservation details must not escape the capture boundary: {}",
        describe(&blocked)
    );
    assert!(
        repo.checkpoints().is_empty(),
        "no checkpoint is durably covered while the foreign lease is active"
    );
}

/// ADR-DR-09: a live/export writer may preempt an import reservation even
/// while its lease is nominally live. The fence increments, so the stale
/// importer cannot later publish its already-constructed ref/catalog plan.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn live_writer_preempts_reserved_import_and_fences_stale_owner() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-import-preempt", TURN_COMPLETE);
    let start_envelope = repo.envelope("SessionStart", "sess-import-preempt");
    let start = repo.run(
        &["agent", "hooks", "claude-code", "session-start"],
        Some(&start_envelope),
    );
    assert!(
        start.status.success(),
        "session-start: {}",
        describe(&start)
    );

    let url = sqlite_url(&repo.catalog_path(), Some("mode=rw"));
    let conn = Database::connect(url).await.expect("open rw");
    let inserted = conn
        .execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO agent_coverage_claim (
                session_id, logical_turn_key, coverage_schema_version,
                coverage_digest, completeness, revision, state, owner,
                lease_expires_at, fence_token, source_channel, created_at, updated_at
             ) SELECT session_id, 'u1', 1, 'import-digest', 'complete', 0,
                      'reserved_import', 'stale-import', 4102444800000, 7, 'import', 0, 0
               FROM agent_session WHERE provider_session_id = ?",
            ["sess-import-preempt".into()],
        ))
        .await
        .expect("insert import reservation");
    assert_eq!(inserted.rows_affected(), 1);
    drop(conn);

    let live = repo.hook(&repo.envelope("Stop", "sess-import-preempt"));
    assert!(
        live.status.success(),
        "live preemption: {}",
        describe(&live)
    );
    assert_eq!(repo.checkpoints().len(), 1);
    let claims = repo
        .query_rows(
            "SELECT state, fence_token, source_channel FROM agent_coverage_claim \
             WHERE logical_turn_key = 'u1'",
        )
        .await;
    assert_eq!(claims.len(), 1);
    assert_eq!(
        claims[0].try_get_by::<String, _>("state").unwrap(),
        "catalog_committed"
    );
    assert_eq!(claims[0].try_get_by::<i64, _>("fence_token").unwrap(), 8);
    assert_eq!(
        claims[0].try_get_by::<String, _>("source_channel").unwrap(),
        "live"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn coverage_gate_db_error_does_not_append() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-failclosed", TURN_COMPLETE);
    let envelope = repo.envelope("Stop", "sess-failclosed");

    // Healthy first write.
    let first = repo.hook(&envelope);
    assert!(first.status.success(), "first stop: {}", describe(&first));
    assert_eq!(repo.checkpoints().len(), 1);

    // Break the gate: drop the claim table (simulates schema/gate
    // unavailability). The next gated write must fail CLOSED — error out,
    // no ungated append.
    {
        let url = sqlite_url(&repo.catalog_path(), Some("mode=rw"));
        let conn = Database::connect(url).await.expect("open rw");
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            "DROP TABLE agent_coverage_claim".to_string(),
        ))
        .await
        .expect("drop claim table");
    }

    let new_content = TURN_COMPLETE.replace("run it", "run it again");
    repo.write_transcript("sess-failclosed", &new_content);
    let broken = repo.hook(&envelope);
    assert!(
        !broken.status.success(),
        "gate unavailable must fail the write closed, got: {}",
        describe(&broken)
    );
    assert_eq!(
        repo.checkpoints().len(),
        1,
        "no checkpoint may be appended without passing the coverage gate"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn live_object_store_failure_after_marker_registration_releases_claim_and_marker() {
    let repo = HookRepo::init();
    repo.write_transcript("sess-registered-failure", TURN_COMPLETE);
    let envelope = repo.envelope("Stop", "sess-registered-failure");
    repo.block_object_directory();
    let failed = repo.hook(&envelope);
    assert!(!failed.status.success(), "{}", describe(&failed));
    assert!(repo.checkpoints().is_empty());
    let claims = repo
        .query_rows("SELECT state, owner, lease_expires_at FROM agent_coverage_claim")
        .await;
    assert_eq!(claims.len(), 1);
    assert_eq!(
        claims[0].try_get_by::<String, _>("state").unwrap(),
        "abandoned"
    );
    assert!(
        claims[0]
            .try_get_by::<Option<String>, _>("owner")
            .unwrap()
            .is_none()
    );
    assert!(
        repo.query_rows("SELECT `key` FROM metadata_kv WHERE scope = 'agent_traces_inflight'")
            .await
            .is_empty(),
        "registered live failure leaked its marker"
    );
}
