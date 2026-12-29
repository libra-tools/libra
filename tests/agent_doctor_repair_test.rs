// The in-process capture harness awaits a deeply nested future; its layout
// query needs more than the default depth (as `src/lib.rs` does).
//! AG-20 `libra agent doctor [--repair]` three-class detection/repair
//! contract (plan.md Task A5, `agent.md` doctor repair matrix).
//!
//! Drives the built `libra` binary end-to-end: `libra init` in a tempdir,
//! real checkpoint ingestion through `libra agent hooks claude-code …`,
//! then direct DB/object-store manipulation to fabricate each inconsistency
//! class, and finally `libra agent doctor [--json] [--repair]` assertions:
//!
//! - **class 2** (`missing_catalog_row`): DELETE the `agent_checkpoint` row
//!   of a ref-reachable checkpoint → detected; `--repair` re-INSERTs it with
//!   the original key fields (reconstructed from the commit's metadata.json
//!   + `Libra-*` trailers); a second run is clean (idempotent).
//! - **class 1** (`stale_catalog_row` / `missing_objects`): corrupting the
//!   row's OID columns → repaired back from `refs/libra/traces`; deleting
//!   the objects themselves (ref gone) → `missing_objects`, manual only,
//!   row untouched by `--repair`. E4 sidecar coverage: deleting a single
//!   sidecar blob (`redaction_report.json`) or the `manifest.json` blob
//!   itself → `missing_objects` naming the sidecar (never `legacy-v1`),
//!   with the remaining sidecars still checked, and a healthy report only
//!   after the object returns.
//! - **class 3** (`missing_object_index`): DELETE the `object_index` rows
//!   of checkpoint objects → `--repair` re-inserts them idempotently with
//!   the writer's row semantics (payload size is proven by bounded streaming
//!   validation of the descriptor-pinned content-addressed object, never by
//!   a manifest `byte_len`; o_type commit/tree/blob and `agent_transcript`
//!   for the transcript blob), compared against the writer-enqueued baseline rows — for the
//!   row-column OIDs and for sidecar blobs alike. A checkpoint with BOTH a
//!   stale row and missing index rows is fully fixed by one `--repair`
//!   run (auto-repairable class-1 findings do not suppress class 3).
//! - **legacy-v1**: the committed fixture
//!   (`tests/fixtures/agent_checkpoints/v1_claude_code`) seeded as a real
//!   traces commit is classified `legacy_v1_checkpoints`, never enters the
//!   three classes, and is byte-identical after `--repair`.
//! - **orphan rule fidelity**: session-without-checkpoint is legal and
//!   never flagged.
//! - **gemini**: leftover hook config yields the uninstall-channel hint;
//!   captured gemini rows are read-only data and never flagged.
//! - **span coverage**: `--repair` emits `agent.doctor.repair` with the §6
//!   required fields (asserted via `LIBRA_LOG_FILE`); detection-only runs
//!   emit none, and no transcript content ever reaches the sink.

#![cfg(unix)]

#[cfg(feature = "storage-sqlite")]
use std::ffi::OsString;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

#[cfg(feature = "storage-sqlite")]
use git_internal::{
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        commit::Commit,
        signature::{Signature, SignatureType},
        tree::{Tree, TreeItem, TreeItemMode},
    },
};
#[cfg(feature = "storage-sqlite")]
use libra::internal::ai::{
    capture::{
        ingress::lower_in_process_capture_frame_for_test,
        test_support::ingest_agent_traces_ingress_outcome_for_test,
    },
    hooks::{LifecycleEventKind, ProviderHookCommand, claude_provider},
    traces::{TracesInflightMarker, write_traces_inflight_marker},
};

#[cfg(feature = "test-live-agent")]
#[tokio::test]
#[ignore = "operator-local Codex legacy repair; never run in CI"]
async fn codex_legacy_revision_is_scoped_tombstone_safe_and_idempotent() {
    let repo = DoctorRepo::init();
    let provider_session = "01a1612f-68a5-7fd3-9698-a145dae2a4e5";
    let session = format!("codex__{provider_session}");
    let codex_home = repo.home.join(".codex");
    let dir = repo.home.join(".codex/sessions/2026/10/21");
    std::fs::create_dir_all(&dir).expect("create Codex source directory");
    let rollout = dir.join(format!(
        "rollout-2026-10-21T02-24-40-{provider_session}.jsonl"
    ));
    let rows = [
        json!({"type":"session_meta","timestamp":"2026-10-21T02:24:40Z","payload":{"id":provider_session,"cli_version":"0.162.1","cwd":repo.repo}}),
        json!({"type":"event_msg","timestamp":"2026-10-21T02:24:41Z","payload":{"type":"task_started","turn_id":"turn-legacy"}}),
        json!({"type":"response_item","timestamp":"2026-10-21T02:24:41Z","payload":{"type":"message","role":"user","id":"user-legacy","content":[{"type":"input_text","text":"build a snake"}]}}),
        json!({"type":"response_item","timestamp":"2026-10-21T02:24:42Z","payload":{"type":"reasoning","id":"reason-legacy","summary":[{"type":"summary_text","text":"old readable"}],"encrypted_content":"OLD-OPAQUE"}}),
        json!({"type":"response_item","timestamp":"2026-10-21T02:24:42Z","payload":{"type":"message","role":"assistant","id":"assistant-legacy","content":[{"type":"output_text","text":"snake built"}]}}),
        json!({"type":"event_msg","timestamp":"2026-10-21T02:24:43Z","payload":{"type":"task_complete","turn_id":"turn-legacy"}}),
        json!({"type":"session_end","timestamp":"2026-10-21T02:24:44Z","payload":{"type":"session_end","cwd":repo.repo}}),
    ];
    std::fs::write(
        &rollout,
        format!(
            "{}\n",
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        ),
    )
    .expect("write Codex source");
    for (verb, event) in [
        ("session-start", "SessionStart"),
        ("prompt", "UserPromptSubmit"),
        ("stop", "Stop"),
        ("session-end", "SessionEnd"),
    ] {
        let envelope = json!({
            "hook_event_name": event,
            "session_id": provider_session,
            "cwd": repo.repo,
            "transcript_path": rollout,
            "turn_id": "turn-legacy",
            "prompt": "build a snake",
            "last_assistant_message": "snake built",
            "event_id": format!("codex-legacy-{verb}"),
        });
        let out = repo.run_env(
            &["agent", "hooks", "codex", verb],
            Some(&envelope.to_string()),
            &[("CODEX_HOME", codex_home.to_str().expect("Codex home UTF-8"))],
        );
        assert!(out.status.success(), "{verb}: {}", describe(&out));
    }
    let path = rollout.to_string_lossy().into_owned();
    let imported = repo.run(
        &[
            "agent", "import", "--path", &path, "--agent", "codex", "--yes", "--json",
        ],
        None,
    );
    assert!(
        imported.status.success(),
        "Codex import: {}",
        describe(&imported)
    );
    let before = repo.checkpoint_rows().await;
    assert!(!before.is_empty(), "Codex hooks must write a checkpoint");
    assert!(before.iter().any(|row| row.session_id == session));
    let content_checkpoints = before
        .iter()
        .filter_map(|row| {
            let exported = repo.run(&["agent", "checkpoint", "export", &row.checkpoint_id], None);
            (exported.status.success()
                && exported
                    .stdout
                    .windows(b"OLD-OPAQUE".len())
                    .any(|part| part == b"OLD-OPAQUE"))
            .then_some(row.checkpoint_id.clone())
        })
        .collect::<Vec<_>>();
    assert!(
        !content_checkpoints.is_empty(),
        "the authorized import must retain ordinary reasoning"
    );
    let tombstone_id = "codex-legacy-test-tombstone";
    repo.exec_sql(
        "INSERT INTO agent_import_tombstone
         (tombstone_id, agent_kind, provider_session_id, erased_session_id, erased_at)
         VALUES (?, 'codex', ?, ?, 1)",
        vec![
            tombstone_id.into(),
            provider_session.into(),
            session.clone().into(),
        ],
    )
    .await;
    let erased = repo.doctor_json(true);
    assert!(
        !erased["checkpoint_store"]
            .to_string()
            .contains("codex_legacy_reasoning_revision")
    );
    repo.exec_sql(
        "DELETE FROM agent_import_tombstone WHERE tombstone_id = ?",
        vec![tombstone_id.into()],
    )
    .await;
    let diagnostic = repo.doctor_json(false);
    assert!(
        diagnostic["checkpoint_store"]
            .to_string()
            .contains("codex_legacy_reasoning_revision"),
        "doctor must identify a repairable Codex legacy revision"
    );
    let repaired = repo.doctor_json(true);
    assert!(
        repaired["checkpoint_store"]
            .to_string()
            .contains("codex_legacy_reasoning_revision")
    );
    let again = repo.doctor_json(true);
    assert!(
        !again["checkpoint_store"]
            .to_string()
            .contains("codex_legacy_reasoning_revision"),
        "repair must be idempotent: {again}"
    );
    assert_eq!(
        repo.checkpoint_rows().await,
        before,
        "metadata repair must not rewrite source objects"
    );
    let conn = repo.db().await;
    let count = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS count FROM agent_coverage_revision
         WHERE session_id = ? AND logical_turn_key LIKE 'codex-legacy:%'",
            [session.clone().into()],
        ))
        .await
        .expect("query legacy revision")
        .expect("count row");
    let count: i64 = count.try_get_by("count").expect("decode count");
    assert_eq!(count, content_checkpoints.len() as i64);

    // Sixty-five ineligible, catalog-only rows must not permanently hide a
    // later eligible checkpoint. The explicit keyset cursor advances past them
    // without reading their unrelated object bodies or minting revisions.
    let target_id = &content_checkpoints[0];
    repo.exec_sql(
        "DELETE FROM agent_coverage_claim WHERE session_id = ? AND logical_turn_key = ?",
        vec![
            session.clone().into(),
            format!("codex-legacy:{target_id}").into(),
        ],
    )
    .await;
    repo.exec_sql(
        "DELETE FROM agent_coverage_revision WHERE session_id = ? AND logical_turn_key = ?",
        vec![
            session.clone().into(),
            format!("codex-legacy:{target_id}").into(),
        ],
    )
    .await;
    let mut fake_ids = Vec::new();
    for ordinal in 1..=65 {
        let fake_id = format!("00000000-0000-0000-0000-{ordinal:012x}");
        repo.exec_sql(
            "INSERT INTO agent_checkpoint
             (checkpoint_id, session_id, parent_checkpoint_id, scope, parent_commit,
              tree_oid, metadata_blob_oid, traces_commit, tool_use_id,
              subagent_session_id, description, created_at)
             SELECT ?, session_id, parent_checkpoint_id, scope, parent_commit,
                    tree_oid, metadata_blob_oid, traces_commit, tool_use_id,
                    subagent_session_id, description, created_at
             FROM agent_checkpoint WHERE checkpoint_id = ?",
            vec![fake_id.clone().into(), target_id.clone().into()],
        )
        .await;
        fake_ids.push(fake_id);
    }
    assert!(
        target_id > &fake_ids[64],
        "fixture cursor must precede real row"
    );
    let first_page = repo.doctor_json(false);
    let next = format!("--codex-legacy-after {}", fake_ids[63]);
    assert!(
        first_page["checkpoint_store"]["note"]
            .as_str()
            .is_some_and(|note| note.contains(&next)),
        "first page must report a stable cursor: {first_page}"
    );
    let page = repo.run(
        &[
            "agent",
            "doctor",
            "--codex-legacy-after",
            &fake_ids[63],
            "--json",
        ],
        None,
    );
    assert!(page.status.success(), "paged doctor: {}", describe(&page));
    let page: Value = serde_json::from_slice(&page.stdout).expect("paged doctor JSON");
    assert!(
        page["data"]["checkpoint_store"]["findings"]
            .to_string()
            .contains(target_id),
        "later eligible checkpoint must be reachable: {page}"
    );
    let repair = repo.run(
        &[
            "agent",
            "doctor",
            "--repair",
            "--codex-legacy-after",
            &fake_ids[63],
            "--json",
        ],
        None,
    );
    assert!(
        repair.status.success(),
        "paged repair: {}",
        describe(&repair)
    );
    let repaired: Value = serde_json::from_slice(&repair.stdout).expect("paged repair JSON");
    assert!(
        repaired["data"]["checkpoint_store"]["findings"]
            .as_array()
            .is_some_and(|findings| findings.iter().any(|finding| {
                finding["checkpoint_id"] == json!(target_id)
                    && finding["inconsistency_type"] == "codex_legacy_reasoning_revision"
                    && finding["repaired"] == true
            })),
        "paged repair must complete the later checkpoint: {repaired}"
    );
}

#[cfg(feature = "test-live-agent")]
#[tokio::test]
#[ignore = "local-only Codex commit recovery; never run in CI"]
async fn agent_commit_recovery_replays_reachable_journal_idempotently() {
    use libra::internal::ai::capture_scope::CaptureScope;

    let repo = DoctorRepo::init();
    let baseline = repo.run(
        &["commit", "--allow-empty", "--no-gpg-sign", "-m", "baseline"],
        None,
    );
    assert!(
        baseline.status.success(),
        "baseline: {}",
        describe(&baseline)
    );
    let head = repo.run(&["rev-parse", "HEAD"], None);
    assert!(head.status.success(), "resolve HEAD: {}", describe(&head));
    let parent = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let conn = repo.db().await;
    let scope = CaptureScope::resolve(&conn, &repo.repo)
        .await
        .expect("resolve local capture scope");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
             state, working_dir, parent_commit, started_at, last_event_at,
             repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
         VALUES ('codex__recovery', 'codex', 'provider-recovery', 'active',
                 ?, ?, 1, 2, ?, ?, ?, ?, 'scoped')",
        [
            repo.repo.to_string_lossy().to_string().into(),
            parent.clone().into(),
            scope.repo_id.into(),
            scope.worktree_id.into(),
            scope.workspace_id.into(),
            scope.workspace_fence.into(),
        ],
    ))
    .await
    .expect("insert scoped Codex session");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
             parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
         VALUES ('checkpoint-recovery', 'codex__recovery', 'committed', ?, ?, ?, ?, 2)",
        [
            parent.clone().into(),
            parent.clone().into(),
            parent.clone().into(),
            parent.into(),
        ],
    ))
    .await
    .expect("insert committed checkpoint");
    drop(conn);
    let enabled = repo.run(&["config", "agent.commit_trailer", "true"], None);
    assert!(
        enabled.status.success(),
        "enable links: {}",
        describe(&enabled)
    );
    let linked = repo.run(
        &[
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "--no-agent-trailer",
            "-m",
            "journal-recovery",
        ],
        None,
    );
    assert!(
        linked.status.success(),
        "linked commit: {}",
        describe(&linked)
    );
    let head = repo.run(&["rev-parse", "HEAD"], None);
    assert!(
        head.status.success(),
        "resolve linked HEAD: {}",
        describe(&head)
    );
    let commit_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let journal_path = repo.repo.join(".libra/agent-commit-links.v1");
    let bytes_before = std::fs::read(&journal_path).expect("durable journal evidence");
    let refused_reset = repo.run(
        &["agent", "doctor", "--repair", "--reset-commit-link-journal"],
        None,
    );
    assert!(
        !refused_reset.status.success(),
        "healthy journal reset must be refused: {}",
        describe(&refused_reset)
    );
    assert_eq!(
        std::fs::read(&journal_path).expect("read journal after refused reset"),
        bytes_before
    );
    repo.exec_sql(
        "INSERT INTO reference (name, kind, \"commit\", remote, worktree_id)
         VALUES ('main', 'Head', ?, 'origin', NULL)",
        vec![commit_oid.clone().into()],
    )
    .await;
    repo.exec_sql(
        "DELETE FROM agent_session_commit WHERE session_id = 'codex__recovery'",
        vec![],
    )
    .await;
    let diagnostic = repo.doctor_json(false);
    assert_eq!(
        diagnostic["commit_links"]["missing_links"], 1,
        "{diagnostic}"
    );
    assert_eq!(
        diagnostic["commit_links"]["history_incomplete"], false,
        "remote HEAD must not confuse local recovery authority: {diagnostic}"
    );
    assert_eq!(
        diagnostic["commit_links"]["evidence_completeness"],
        "unknown"
    );
    assert_eq!(
        std::fs::read(&journal_path).expect("read unchanged journal"),
        bytes_before,
        "read-only doctor must not rewrite the journal"
    );
    let repaired = repo.doctor_json(true);
    assert_eq!(repaired["commit_links"]["repaired_links"], 1);
    assert_eq!(repo.doctor_json(true)["commit_links"]["repaired_links"], 0);
    let session = repo.session_show("codex__recovery");
    assert!(
        session.to_string().contains(&commit_oid),
        "session show must expose the repaired local link: {session}"
    );

    let mut foreign_scope = CaptureScope::resolve(&repo.db().await, &repo.repo)
        .await
        .expect("resolve foreign-intent fixture scope");
    let current_scope = foreign_scope.clone();
    foreign_scope.worktree_id = "other-worktree".into();
    let storage = repo.repo.join(".libra");
    let hash_kind = if commit_oid.len() == 40 {
        "sha1"
    } else {
        "sha256"
    };
    libra::internal::ai::commit_journal::append(
        &storage,
        &libra::internal::ai::commit_journal::CommitJournalRecord::prepared(
            foreign_scope,
            hash_kind,
            &commit_oid,
            &["codex__recovery".into()],
        ),
    )
    .expect("append foreign intent");
    libra::internal::ai::commit_journal::append(
        &storage,
        &libra::internal::ai::commit_journal::CommitJournalRecord::prepared(
            current_scope.clone(),
            hash_kind,
            &"a".repeat(commit_oid.len()),
            &["codex__recovery".into()],
        ),
    )
    .expect("append unreachable intent");
    let report = repo.doctor_json(false);
    assert_eq!(report["commit_links"]["foreign_scope_intents"], 1);
    assert_eq!(report["commit_links"]["missing_links"], 0);

    let trailer_commit = repo.run(
        &[
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "trailer-recovery",
        ],
        None,
    );
    assert!(
        trailer_commit.status.success(),
        "trailer commit: {}",
        describe(&trailer_commit)
    );
    let head = repo.run(&["rev-parse", "HEAD"], None);
    assert!(
        head.status.success(),
        "resolve trailer HEAD: {}",
        describe(&head)
    );
    let trailer_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    repo.exec_sql(
        "DELETE FROM agent_session_commit WHERE session_id = 'codex__recovery' AND commit_oid = ?",
        vec![trailer_oid.clone().into()],
    )
    .await;
    assert_eq!(repo.doctor_json(false)["commit_links"]["missing_links"], 1);
    assert_eq!(repo.doctor_json(true)["commit_links"]["repaired_links"], 1);

    let mut damaged = std::fs::OpenOptions::new()
        .append(true)
        .open(&journal_path)
        .expect("open journal for torn-tail fixture");
    damaged.write_all(b"LJ1 120 ").expect("append torn tail");
    let torn_bytes = std::fs::read(&journal_path).expect("read torn journal");
    assert_eq!(
        repo.doctor_json(false)["commit_links"]["journal_bad_tail"],
        true
    );
    assert_eq!(
        std::fs::read(&journal_path).expect("read-only tail"),
        torn_bytes
    );
    let _ = repo.doctor_json(true);
    assert!(
        !libra::internal::ai::commit_journal::read(&storage)
            .expect("read repaired journal")
            .1
    );

    libra::internal::ai::commit_journal::append(
        &storage,
        &libra::internal::ai::commit_journal::CommitJournalRecord::prepared(
            current_scope,
            hash_kind,
            &commit_oid,
            &["codex__recovery".into()],
        ),
    )
    .expect("append old reachable intent before tombstone");

    repo.exec_sql(
        "INSERT INTO agent_import_tombstone
         (tombstone_id, agent_kind, provider_session_id, erased_session_id,
          source_fingerprint, erased_at)
         VALUES ('tombstone-recovery', 'codex', 'provider-recovery',
                 'codex__recovery', NULL, 3)",
        vec![],
    )
    .await;
    repo.exec_sql(
        "DELETE FROM agent_session_commit WHERE session_id = 'codex__recovery'",
        vec![],
    )
    .await;
    let blocked = repo.doctor_json(true);
    assert_eq!(blocked["commit_links"]["repaired_links"], 0);
    assert!(
        blocked["commit_links"]["rejected_links"]
            .as_u64()
            .is_some_and(|count| count >= 2),
        "tombstone must reject journal and trailer replay: {blocked}"
    );
    std::fs::write(&journal_path, b"unparseable old journal\n")
        .expect("inject corrupt journal for explicit reset");
    assert_eq!(
        repo.doctor_json(false)["commit_links"]["journal_unavailable"],
        true
    );
    let reset = repo.run(
        &[
            "agent",
            "doctor",
            "--repair",
            "--reset-commit-link-journal",
            "--json",
        ],
        None,
    );
    assert!(
        reset.status.success(),
        "explicit reset: {}",
        describe(&reset)
    );
    let reset_json: Value = serde_json::from_slice(&reset.stdout).expect("decode reset report");
    assert_eq!(reset_json["data"]["commit_links"]["journal_reset"], true);
    assert_eq!(
        std::fs::read(&journal_path).expect("read reset journal"),
        b""
    );
    let ack_without_reset = repo.run(&["agent", "doctor", "--acknowledge-commit-link-loss"], None);
    assert!(!ack_without_reset.status.success(), "ack requires reset");

    // A full shared journal can retain an unreachable intent from another
    // worktree. Ordinary reset must refuse it; the separate acknowledgment
    // allows the operator to discard that evidence after inspection.
    use sha2::{Digest, Sha256};
    let mut foreign = CaptureScope::resolve(&repo.db().await, &repo.repo)
        .await
        .expect("resolve foreign reset fixture");
    foreign.worktree_id = "old-pruned-worktree".into();
    let record = libra::internal::ai::commit_journal::CommitJournalRecord::prepared(
        foreign,
        hash_kind,
        &commit_oid,
        &["codex__recovery".into()],
    );
    let payload = serde_json::to_vec(&record).expect("encode full-journal record");
    let mut frame = format!(
        "LJ1 {} {}\n",
        payload.len(),
        hex::encode(Sha256::digest(&payload))
    )
    .into_bytes();
    frame.extend_from_slice(&payload);
    frame.push(b'\n');
    let cap = 10 * 1024 * 1024;
    let mut near_full = Vec::with_capacity(cap);
    while near_full.len() < cap - 32 * 1024 - 128 {
        near_full.extend_from_slice(&frame);
    }
    assert!(near_full.len() <= cap, "fixture must fit the journal cap");
    std::fs::write(&journal_path, &near_full).expect("write full foreign journal");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o600))
        .expect("secure full journal fixture");
    let ordinary_reset = repo.run(
        &["agent", "doctor", "--repair", "--reset-commit-link-journal"],
        None,
    );
    assert!(
        !ordinary_reset.status.success(),
        "foreign evidence must block ordinary reset: {}",
        describe(&ordinary_reset)
    );
    assert_eq!(
        std::fs::read(&journal_path).expect("preserve full foreign journal"),
        near_full
    );
    let acknowledged_reset = repo.run(
        &[
            "agent",
            "doctor",
            "--repair",
            "--reset-commit-link-journal",
            "--acknowledge-commit-link-loss",
            "--json",
        ],
        None,
    );
    assert!(
        acknowledged_reset.status.success(),
        "acknowledged reset: {}",
        describe(&acknowledged_reset)
    );
    let acknowledged: Value =
        serde_json::from_slice(&acknowledged_reset.stdout).expect("decode acknowledged reset");
    assert_eq!(acknowledged["data"]["commit_links"]["journal_reset"], true);
    assert_eq!(
        std::fs::read(&journal_path).expect("read reset journal"),
        b""
    );

    let current = CaptureScope::resolve(&repo.db().await, &repo.repo)
        .await
        .expect("resolve current-scope page fixture");
    let record = libra::internal::ai::commit_journal::CommitJournalRecord::prepared(
        current,
        hash_kind,
        &commit_oid,
        &["codex__recovery".into()],
    );
    let payload = serde_json::to_vec(&record).expect("encode off-page record");
    let mut frame = format!(
        "LJ1 {} {}\n",
        payload.len(),
        hex::encode(Sha256::digest(&payload))
    )
    .into_bytes();
    frame.extend_from_slice(&payload);
    frame.push(b'\n');
    let mut near_full = Vec::with_capacity(cap);
    while near_full.len() < cap - 32 * 1024 - 128 {
        near_full.extend_from_slice(&frame);
    }
    std::fs::write(&journal_path, &near_full).expect("write full off-page journal");
    std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o600))
        .expect("secure off-page journal fixture");
    let off_page = repo.run(
        &[
            "agent",
            "doctor",
            "--repair",
            "--commit-link-page",
            "2",
            "--json",
        ],
        None,
    );
    assert!(
        off_page.status.success(),
        "inspect page 2: {}",
        describe(&off_page)
    );
    let off_page_json: Value = serde_json::from_slice(&off_page.stdout).expect("decode page 2");
    assert!(
        off_page_json["data"]["commit_links"]["unmatched_scope_intents"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "off-page current-scope records must be visible: {off_page_json}"
    );
    let off_page_reset = repo.run(
        &[
            "agent",
            "doctor",
            "--repair",
            "--commit-link-page",
            "2",
            "--reset-commit-link-journal",
        ],
        None,
    );
    assert!(
        !off_page_reset.status.success(),
        "off-page evidence must require acknowledgment: {}",
        describe(&off_page_reset)
    );
    assert!(
        String::from_utf8_lossy(&off_page_reset.stderr).contains("outside this page or worktree"),
        "off-page refusal must identify the recovery evidence: {}",
        describe(&off_page_reset)
    );
    assert_eq!(
        std::fs::read(&journal_path).expect("preserve off-page evidence"),
        near_full
    );
    let off_page_ack = repo.run(
        &[
            "agent",
            "doctor",
            "--repair",
            "--commit-link-page",
            "2",
            "--reset-commit-link-journal",
            "--acknowledge-commit-link-loss",
        ],
        None,
    );
    assert!(
        off_page_ack.status.success(),
        "acknowledged off-page reset: {}",
        describe(&off_page_ack)
    );
}

#[cfg(feature = "test-live-agent")]
#[tokio::test]
#[ignore = "local-only Codex linked-worktree journal scope; never run in CI"]
async fn agent_commit_recovery_linked_worktree_uses_common_journal() {
    use libra::internal::ai::capture_scope::CaptureScope;

    let repo = DoctorRepo::init();
    let baseline = repo.run(
        &["commit", "--allow-empty", "--no-gpg-sign", "-m", "baseline"],
        None,
    );
    assert!(
        baseline.status.success(),
        "baseline: {}",
        describe(&baseline)
    );
    let head = repo.run(&["rev-parse", "HEAD"], None);
    assert!(head.status.success(), "resolve HEAD: {}", describe(&head));
    let parent = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let linked = repo._tempdir.path().join("linked");
    let added = repo.run(
        &[
            "worktree",
            "add",
            "linked",
            "--path",
            linked.to_str().expect("UTF-8 linked path"),
        ],
        None,
    );
    assert!(
        added.status.success(),
        "add linked worktree: {}",
        describe(&added)
    );
    let linked = linked.canonicalize().expect("canonical linked worktree");
    let run_linked = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(&linked)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &repo.home)
            .env("LIBRA_TEST_HOME", &repo.home)
            .env("LIBRA_COMMITTER_NAME", "Doctor Test")
            .env("LIBRA_COMMITTER_EMAIL", "doctor@test.libra")
            .output()
            .expect("run linked-worktree libra")
    };
    let conn = repo.db().await;
    let scope = CaptureScope::resolve(&conn, &linked)
        .await
        .expect("resolve linked scope");
    assert!(!scope.worktree_id.is_empty(), "fixture must be linked");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
             state, working_dir, parent_commit, started_at, last_event_at,
             repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
         VALUES ('codex__linked_worktree', 'codex', 'provider-linked-worktree',
                 'active', ?, ?, 1, 2, ?, ?, ?, ?, 'scoped')",
        [
            linked.to_string_lossy().to_string().into(),
            parent.clone().into(),
            scope.repo_id.into(),
            scope.worktree_id.into(),
            scope.workspace_id.into(),
            scope.workspace_fence.into(),
        ],
    ))
    .await
    .expect("insert linked Codex session");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
             parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
         VALUES ('checkpoint-linked-worktree', 'codex__linked_worktree',
                 'committed', ?, ?, ?, ?, 2)",
        [
            parent.clone().into(),
            parent.clone().into(),
            parent.clone().into(),
            parent.into(),
        ],
    ))
    .await
    .expect("insert linked checkpoint");
    drop(conn);
    let enabled = run_linked(&["config", "agent.commit_trailer", "true"]);
    assert!(
        enabled.status.success(),
        "enable links: {}",
        describe(&enabled)
    );
    let commit = run_linked(&[
        "commit",
        "--allow-empty",
        "--no-gpg-sign",
        "--no-agent-trailer",
        "-m",
        "linked-journal",
    ]);
    assert!(
        commit.status.success(),
        "linked commit: {}",
        describe(&commit)
    );
    let common_journal = repo.repo.join(".libra/agent-commit-links.v1");
    assert!(common_journal.exists(), "journal must use common storage");
    assert!(
        !linked.join(".libra/agent-commit-links.v1").exists(),
        "linked gitdir must not receive a separate journal"
    );
    repo.exec_sql(
        "DELETE FROM agent_session_commit WHERE session_id = 'codex__linked_worktree'",
        vec![],
    )
    .await;
    let doctor = run_linked(&["agent", "doctor", "--repair", "--json"]);
    assert!(
        doctor.status.success(),
        "linked doctor: {}",
        describe(&doctor)
    );
    let parsed: Value = serde_json::from_slice(&doctor.stdout).expect("linked doctor JSON");
    assert_eq!(parsed["data"]["commit_links"]["repaired_links"], 1);
}
#[cfg(feature = "storage-sqlite")]
use ring::{digest, hmac};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde_json::{Value, json};
#[cfg(feature = "storage-sqlite")]
use serial_test::serial;
#[cfg(feature = "storage-sqlite")]
use uuid::Uuid;

#[cfg(feature = "storage-sqlite")]
async fn ingest_agent_traces_payload(
    payload: &[u8],
    command: ProviderHookCommand,
    expected_kind: LifecycleEventKind,
    provider: &dyn libra::internal::ai::hooks::HookProvider,
    conn: &DatabaseConnection,
    repo_path: Option<&Path>,
) -> anyhow::Result<()> {
    let outcome = lower_in_process_capture_frame_for_test(
        payload,
        command,
        expected_kind,
        provider,
        repo_path,
    );
    ingest_agent_traces_ingress_outcome_for_test(outcome, command, provider, conn, repo_path).await
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// One isolated libra repository plus a fake `$HOME` for the Claude Code
/// transcript root (`~/.claude`). Mirrors `tests/agent_lifecycle_event_test.rs`.
struct DoctorRepo {
    _tempdir: tempfile::TempDir,
    repo: PathBuf,
    home: PathBuf,
}

/// The in-process fixture must use the same provider root as the child hook
/// process. This is a test-only environment adaptation, kept RAII-scoped so
/// a failed assertion cannot leak it into an unrelated test.
#[cfg(feature = "storage-sqlite")]
struct ClaudeHomeGuard(Option<OsString>);

#[cfg(feature = "storage-sqlite")]
impl ClaudeHomeGuard {
    fn install(home: &Path) -> Self {
        let prior = std::env::var_os("LIBRA_TEST_HOME");
        // SAFETY: the sole caller is serialised on the process-wide env lane
        // and `Drop` restores the prior value before the test returns.
        unsafe {
            std::env::set_var("LIBRA_TEST_HOME", home);
        }
        Self(prior)
    }
}

#[cfg(feature = "storage-sqlite")]
impl Drop for ClaudeHomeGuard {
    fn drop(&mut self) {
        // SAFETY: restores the variable installed by `ClaudeHomeGuard`.
        unsafe {
            match self.0.take() {
                Some(value) => std::env::set_var("LIBRA_TEST_HOME", value),
                None => std::env::remove_var("LIBRA_TEST_HOME"),
            }
        }
    }
}

impl DoctorRepo {
    fn init() -> Self {
        let tempdir = tempfile::tempdir().expect("create tempdir");
        let home = tempdir.path().join("home");
        let repo = tempdir.path().join("repo");
        std::fs::create_dir_all(&home).expect("create fake home");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        let this = Self {
            _tempdir: tempdir,
            // Hook ingress canonicalizes its current working directory
            // before resolving provider sources. Keep the test's repository
            // and fake home canonical too: on macOS `/var` and `/private/var`
            // otherwise produce different Claude project identities.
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

    /// Run the built `libra` binary inside the repo with a clean
    /// environment (plus optional extra env vars, e.g. LIBRA_LOG*).
    fn run_env(&self, args: &[&str], stdin: Option<&str>, envs: &[(&str, &str)]) -> Output {
        let out = self.run_env_no_drain(args, stdin, envs);
        if args.iter().take(3).any(|arg| *arg == "hooks") && out.status.success() {
            self.drain_spool(envs);
        }
        out
    }

    /// A realtime hook only queues its event; store the queue the way an
    /// operator would (`libra __capture-spool-drain`), retrying while the
    /// detached consumer the hook started still holds the consumer lock.
    fn drain_spool(&self, envs: &[(&str, &str)]) {
        let ready = self.repo.join(".libra/private/capture-spool/ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            let pending = std::fs::read_dir(&ready)
                .map(|entries| entries.count())
                .unwrap_or(0);
            if pending == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "capture spool still holds {pending} ready file(s) after 90s"
            );
            let _ = self.run_env_no_drain(&["__capture-spool-drain"], None, envs);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Under the Redb dual-lane queue backend, realtime hooks enqueue into
        // `.libra/private/capture-queue/` and spawn a detached
        // `libra __capture-queue-drain` worker instead of writing to
        // `capture-spool/ready`. Wait for that worker to finish and run a
        // synchronous pass so read-only `doctor` commands observe the event.
        #[cfg(all(feature = "storage-redb", feature = "storage-queue"))]
        {
            let storage = self.repo.join(".libra");
            let queue_dir = storage.join("private/capture-queue");
            if queue_dir.is_dir() {
                let drain_pending = queue_dir.join("drain.pending");
                let mut saw_busy = false;
                loop {
                    let busy_before =
                        libra::storage::queue::is_writer_active(&storage).unwrap_or(false);
                    let out = self.run_env_no_drain(&["__capture-queue-drain"], None, envs);
                    let busy_after =
                        libra::storage::queue::is_writer_active(&storage).unwrap_or(false);
                    let busy = busy_before || busy_after;
                    if busy {
                        saw_busy = true;
                    }
                    if out.status.success() && !drain_pending.exists() && !busy {
                        if saw_busy {
                            // One uncontended final pass closes the race where
                            // the detached consumer dropped `writer.lock` just
                            // after our previous call exited on lock contention.
                            saw_busy = false;
                            continue;
                        }
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "capture queue did not finish draining after 90s (status={}, pending={}, busy={}): {}",
                        out.status,
                        drain_pending.exists(),
                        busy,
                        describe(&out)
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }

    fn run_env_no_drain(
        &self,
        args: &[&str],
        stdin: Option<&str>,
        envs: &[(&str, &str)],
    ) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(&self.repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("LIBRA_TEST_HOME", &self.home)
            .env("LIBRA_COMMITTER_NAME", "Doctor Test")
            .env("LIBRA_COMMITTER_EMAIL", "doctor@test.libra")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().expect("spawn libra binary");
        if let Some(payload) = stdin {
            child
                .stdin
                .take()
                .expect("stdin piped")
                .write_all(payload.as_bytes())
                .expect("write hook envelope to stdin");
        }
        child.wait_with_output().expect("wait for libra binary")
    }

    fn run(&self, args: &[&str], stdin: Option<&str>) -> Output {
        self.run_env(args, stdin, &[])
    }

    /// `libra agent hooks <agent> <verb>` with `envelope` piped via stdin.
    fn hook(&self, agent: &str, verb: &str, envelope: &str) -> Output {
        self.run(&["agent", "hooks", agent, verb], Some(envelope))
    }

    fn envelope(&self, hook_event_name: &str, session_id: &str, transcript: &Path) -> String {
        json!({
            "hook_event_name": hook_event_name,
            "session_id": session_id,
            "cwd": self.repo.to_string_lossy(),
            "transcript_path": transcript.to_string_lossy(),
        })
        .to_string()
    }

    /// Write a Claude Code transcript under the fake home so the writer's
    /// provider-root trust gate accepts it.
    fn write_claude_transcript(&self, content: &str) -> PathBuf {
        let dir = self.home.join(".claude").join("projects").join("x");
        std::fs::create_dir_all(&dir).expect("create ~/.claude transcript dir");
        let path = dir.join("transcript.jsonl");
        std::fs::write(&path, content).expect("write transcript fixture");
        path
    }

    /// Create the provider-discoverable Claude source selected from the
    /// verified repository cwd and provider session id. The hook deliberately
    /// ignores the envelope's transcript pointer, so source-fence tests must
    /// use this canonical layout rather than the generic fixture above.
    #[cfg(feature = "storage-sqlite")]
    fn write_claude_session_transcript(&self, session_id: &str, content: &str) -> PathBuf {
        let slug: String = self
            .repo
            .to_string_lossy()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        let dir = self.home.join(".claude").join("projects").join(slug);
        std::fs::create_dir_all(&dir).expect("create discovered Claude transcript dir");
        let path = dir.join(format!("{session_id}.jsonl"));
        std::fs::write(&path, content).expect("write discovered Claude transcript fixture");
        path
    }

    /// SessionStart + Stop for one provider session id — ingests exactly
    /// one committed checkpoint through the real writer.
    #[cfg(feature = "storage-sqlite")]
    fn ingest_checkpoint(&self, session: &str, transcript_content: &str) {
        let transcript = self.write_claude_transcript(transcript_content);
        let out = self.hook(
            "claude-code",
            "session-start",
            &self.envelope("SessionStart", session, &transcript),
        );
        assert!(out.status.success(), "session-start: {}", describe(&out));
        let out = self.hook(
            "claude-code",
            "stop",
            &self.envelope("Stop", session, &transcript),
        );
        assert!(out.status.success(), "stop: {}", describe(&out));
    }

    /// Fresh sea-orm connection to the repo database. Callers drop it
    /// before the next CLI invocation (sequential access only).
    #[cfg(feature = "storage-sqlite")]
    async fn db(&self) -> DatabaseConnection {
        Self::connect_sqlite(&self.repo.join(".libra").join("libra.db")).await
    }

    /// Catalog rows live in `capture.db` after the capture store opens.
    /// Before that file exists they are still in `libra.db`.
    #[cfg(feature = "storage-sqlite")]
    async fn catalog_db(&self) -> DatabaseConnection {
        let capture = self.repo.join(".libra").join("private").join("capture.db");
        if capture.is_file() {
            Self::connect_sqlite(&capture).await
        } else {
            self.db().await
        }
    }

    #[cfg(feature = "storage-sqlite")]
    async fn connect_sqlite(path: &Path) -> DatabaseConnection {
        let db_url = format!("sqlite://{}", path.display());
        let mut opts = sea_orm::ConnectOptions::new(db_url);
        opts.sqlx_logging(false);
        sea_orm::Database::connect(opts)
            .await
            .expect("open sqlite database")
    }

    #[cfg(feature = "storage-sqlite")]
    async fn exec_sql(&self, sql: &str, values: Vec<sea_orm::Value>) {
        let conn = if sql.contains("agent_") {
            self.catalog_db().await
        } else {
            self.db().await
        };
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(backend, sql, values))
            .await
            .expect("execute test SQL");
    }

    /// All `agent_checkpoint` rows, oldest first.
    #[cfg(feature = "storage-sqlite")]
    async fn checkpoint_rows(&self) -> Vec<RowSnapshot> {
        let conn = self.catalog_db().await;
        let backend = conn.get_database_backend();
        let rows = conn
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                "SELECT checkpoint_id, session_id, scope, parent_commit, tree_oid, \
                        metadata_blob_oid, traces_commit, created_at \
                 FROM agent_checkpoint ORDER BY created_at ASC, checkpoint_id ASC",
                [],
            ))
            .await
            .expect("query agent_checkpoint");
        rows.into_iter()
            .map(|row| RowSnapshot {
                checkpoint_id: row.try_get_by("checkpoint_id").unwrap(),
                session_id: row.try_get_by("session_id").unwrap(),
                scope: row.try_get_by("scope").unwrap(),
                parent_commit: row.try_get_by("parent_commit").ok().flatten(),
                tree_oid: row.try_get_by("tree_oid").unwrap(),
                metadata_blob_oid: row.try_get_by("metadata_blob_oid").unwrap(),
                traces_commit: row.try_get_by("traces_commit").unwrap(),
                created_at: row.try_get_by("created_at").unwrap(),
            })
            .collect()
    }

    /// `object_index` rows for the given OIDs as `(o_id, o_type, o_size,
    /// repo_id)`, ordered by o_id.
    #[cfg(feature = "storage-sqlite")]
    async fn object_index_rows(&self, oids: &[&str]) -> Vec<(String, String, i64, String)> {
        let conn = self.db().await;
        let backend = conn.get_database_backend();
        let placeholders = vec!["?"; oids.len()].join(", ");
        let sql = format!(
            "SELECT o_id, o_type, o_size, repo_id FROM object_index \
             WHERE o_id IN ({placeholders}) ORDER BY o_id ASC"
        );
        let values: Vec<sea_orm::Value> = oids.iter().map(|oid| (*oid).into()).collect();
        let rows = conn
            .query_all_raw(Statement::from_sql_and_values(backend, sql, values))
            .await
            .expect("query object_index");
        rows.into_iter()
            .map(|row| {
                (
                    row.try_get_by("o_id").unwrap(),
                    row.try_get_by("o_type").unwrap(),
                    row.try_get_by("o_size").unwrap(),
                    row.try_get_by("repo_id").unwrap(),
                )
            })
            .collect()
    }

    /// Run `libra agent doctor [--repair] --json` and return the `data`
    /// object of the CLI envelope.
    fn doctor_json(&self, repair: bool) -> Value {
        let mut args = vec!["agent", "doctor"];
        if repair {
            args.push("--repair");
        }
        args.push("--json");
        let out = self.run(&args, None);
        assert!(out.status.success(), "doctor failed: {}", describe(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|err| panic!("doctor stdout is not JSON ({err}): {stdout}"));
        assert_eq!(parsed["ok"], json!(true), "envelope not ok: {parsed}");
        parsed["data"].clone()
    }

    /// Read the durable session state through the public CLI surface, rather
    /// than coupling recovery assertions to the private receipt ledger.
    #[cfg(feature = "storage-sqlite")]
    fn session_show(&self, session: &str) -> Value {
        let out = self.run(&["agent", "session", "show", session, "--json"], None);
        assert!(
            out.status.success(),
            "session show failed: {}",
            describe(&out)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|err| panic!("session show stdout is not JSON ({err}): {stdout}"));
        assert_eq!(
            parsed["ok"],
            json!(true),
            "session show envelope not ok: {parsed}"
        );
        parsed["data"].clone()
    }

    /// Bytes of one loose object file in the repo store.
    #[cfg(feature = "storage-sqlite")]
    fn loose_object_bytes(&self, oid: &str) -> Vec<u8> {
        let path = self
            .repo
            .join(".libra")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read loose object {oid}: {e}"))
    }
}

/// Drive the same typed hook runtime that the CLI uses, but deliberately
/// without a repository checkpoint store. This creates a real durable
/// terminal receipt with no checkpoint, which is the only valid way to
/// exercise doctor’s pending/quarantine recovery path without fabricating the
/// private receipt ledger.
#[cfg(feature = "storage-sqlite")]
async fn persist_no_repository_terminal_receipt(repo: &DoctorRepo, session: &str) {
    persist_no_repository_terminal_receipt_with_transcript(repo, session, TRANSCRIPT).await;
}

/// The variant used by source-fence recovery tests: the initial no-repository
/// receipt has the same authorized fixture bytes whose digest is later bound
/// into its terminal attempt.
#[cfg(feature = "storage-sqlite")]
async fn persist_no_repository_terminal_receipt_with_transcript(
    repo: &DoctorRepo,
    session: &str,
    transcript_content: &str,
) {
    let transcript = repo.write_claude_session_transcript(session, transcript_content);
    let conn = repo.db().await;
    ingest_agent_traces_payload(
        repo.envelope("SessionStart", session, &transcript)
            .as_bytes(),
        ProviderHookCommand::SessionStart,
        LifecycleEventKind::SessionStart,
        claude_provider(),
        &conn,
        None,
    )
    .await
    .expect("no-repository session start succeeds");

    let mut terminal: Value =
        serde_json::from_str(&repo.envelope("SessionEnd", session, &transcript))
            .expect("hook envelope is JSON");
    terminal["event_id"] = json!(format!("{session}-no-repository-terminal-v1"));
    let terminal = terminal.to_string();
    ingest_agent_traces_payload(
        terminal.as_bytes(),
        ProviderHookCommand::SessionEnd,
        LifecycleEventKind::SessionEnd,
        claude_provider(),
        &conn,
        None,
    )
    .await
    .expect("no-repository terminal capture persists a pending finalizer receipt");
}

/// Bind the real pending no-repository terminal receipt to an expired exact
/// marker. This models the narrow crash window after catalog election and
/// marker registration, before the checkpoint writer can publish a ref. The
/// fixture changes only durable, content-free fence metadata; it never
/// fabricates a checkpoint or a source payload.
#[cfg(feature = "storage-sqlite")]
async fn bind_expired_terminal_marker(
    repo: &DoctorRepo,
    provider_session_id: &str,
    event_id: Uuid,
    receipt_key: &str,
    source_digest: &str,
) -> (String, String, String, String) {
    let conn = repo.catalog_db().await;
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT session_id, metadata_json FROM agent_session WHERE provider_session_id = ?",
            [provider_session_id.into()],
        ))
        .await
        .expect("read pending terminal receipt")
        .expect("pending terminal session exists");
    let session_id: String = row
        .try_get_by("session_id")
        .expect("decode pending terminal session id");
    let metadata_json: String = row
        .try_get_by("metadata_json")
        .expect("decode pending terminal metadata");
    let mut metadata: Value =
        serde_json::from_str(&metadata_json).expect("pending terminal metadata is JSON");
    let receipt = metadata["capture_catalog_receipts_v1"]["entries"]
        .as_array_mut()
        .and_then(|entries| {
            entries
                .iter_mut()
                .find(|entry| entry["intent"]["phase"] == json!("stopped"))
        })
        .expect("typed runtime created one deferred terminal receipt");
    receipt["event_id"] = json!(event_id);
    receipt["action_key"] = json!(format!("capture-lifecycle-v1:{event_id}"));
    receipt["receipt_key"] = json!(receipt_key);
    let generation = Uuid::new_v4().to_string();
    let finalizer = receipt["finalizer"]
        .as_object_mut()
        .expect("no-repository terminal receipt has a finalizer");
    assert!(
        source_digest
            .strip_prefix("source/hmac-v2/")
            .is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }),
        "fixture source fence must be a repository-keyed HMAC v2"
    );
    let source_digest = source_digest.to_string();
    finalizer.insert("source_digest".to_string(), json!(&source_digest));
    finalizer.insert("marker_generation".to_string(), json!(generation));
    finalizer.insert(
        "replay_key".to_string(),
        json!(format!("capture-lifecycle-v1:{event_id}")),
    );
    finalizer.insert("stage".to_string(), json!("marker"));
    finalizer.insert("status".to_string(), json!("pending"));
    finalizer.remove("quarantine_reason");

    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "UPDATE agent_session SET metadata_json = ? WHERE provider_session_id = ?",
        [
            serde_json::to_string(&metadata)
                .expect("serialize bound terminal marker receipt")
                .into(),
            provider_session_id.into(),
        ],
    ))
    .await
    .expect("persist bound terminal marker receipt");

    let checkpoint_id = committed_capture_checkpoint_id(event_id);
    let mut marker = TracesInflightMarker::new(&session_id, &checkpoint_id, 0);
    marker.generation = Some(generation.clone());
    marker.ttl_ms = 0;
    // Inflight markers stay in the repository database. The catalog connection
    // has no metadata_kv after the capture tables move to capture.db.
    let marker_conn = repo.db().await;
    write_traces_inflight_marker(&marker_conn, &marker)
        .await
        .expect("persist expired terminal marker");
    (session_id, checkpoint_id, generation, source_digest)
}

/// The no-repository fixture deliberately cannot access a repository-private
/// key, so its real pending receipt has no source fence. Model the narrow
/// post-election crash window with the same scoped snapshot-content HMAC the
/// normal runtime would have written before the checkpoint backend vanished.
/// Runtime source-binding itself is covered by the source-fence hook tests;
/// this helper keeps the doctor test focused on recovery of valid durable
/// evidence.
#[cfg(feature = "storage-sqlite")]
fn fixture_snapshot_source_commitment(repo: &DoctorRepo, source: &str) -> String {
    let secret = std::fs::read(
        repo.repo
            .join(".libra")
            .join("private")
            .join("agent-capture-dedup-v1.key"),
    )
    .expect("read repository-private capture dedup key");
    let secret: [u8; 32] = secret
        .try_into()
        .expect("capture dedup key has fixed 32-byte length");
    let redacted = libra::internal::ai::observed_agents::Redactor::new_default()
        .redact(source.as_bytes())
        .0;
    let preimage = digest::digest(&digest::SHA256, redacted.bytes());
    let mut commitment = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, &secret));
    commitment.update(b"libra-agent-snapshot-content-hmac-v2\0");
    commitment.update(preimage.as_ref());
    format!("source/hmac-v2/{}", hex::encode(commitment.sign().as_ref()))
}

/// Reconstruct the external hook's opaque native-event identity from the
/// repository-private key so the in-process crash fixture and the later CLI
/// replay address the *same* receipt. This copies the documented current
/// ingress HMAC shape, not any transcript content.
#[cfg(feature = "storage-sqlite")]
fn cli_claude_terminal_identity(
    repo: &DoctorRepo,
    provider_session_id: &str,
    native_event_id: &str,
) -> (Uuid, String) {
    let secret = std::fs::read(
        repo.repo
            .join(".libra")
            .join("private")
            .join("agent-capture-dedup-v1.key"),
    )
    .expect("read repository-private capture dedup key");
    let secret: [u8; 32] = secret
        .try_into()
        .expect("capture dedup key has fixed 32-byte length");
    let mut preimage = digest::Context::new(&digest::SHA256);
    preimage.update(b"libra-capture-ingress-native-preimage-v1\0");
    let native_component = format!("string:{native_event_id}");
    for value in [
        "claude",
        "SessionEnd",
        provider_session_id,
        "event_id",
        native_component.as_str(),
    ] {
        preimage.update(&(value.len() as u64).to_be_bytes());
        preimage.update(value.as_bytes());
    }
    let preimage = preimage.finish();
    let mut hmac = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, &secret));
    hmac.update(b"libra-capture-ingress-dedup-v2\0");
    hmac.update(preimage.as_ref());
    let mac = hmac.sign();
    let mac_bytes = mac.as_ref();
    let mut event_bytes = [0u8; 16];
    event_bytes.copy_from_slice(&mac_bytes[..16]);
    event_bytes[6] = (event_bytes[6] & 0x0f) | 0x50;
    event_bytes[8] = (event_bytes[8] & 0x3f) | 0x80;
    (
        Uuid::from_bytes(event_bytes),
        format!("capture-dedup-v2:{}", hex::encode(mac_bytes)),
    )
}

/// `capture::test_support` intentionally uses the connection's main scope,
/// while the external CLI resolves the repository's verified worktree scope.
/// Make the fixture receipt belong to that real CLI scope before replaying it,
/// so this test exercises terminal source fencing rather than a deliberate
/// cross-scope rejection.
#[cfg(feature = "storage-sqlite")]
async fn align_pending_session_with_cli_scope(
    repo: &DoctorRepo,
    provider_session_id: &str,
    transcript_content: &str,
) {
    let probe_session = format!("{provider_session_id}-scope-probe");
    let transcript = repo.write_claude_session_transcript(&probe_session, transcript_content);
    let output = repo.hook(
        "claude-code",
        "session-start",
        &repo.envelope("SessionStart", &probe_session, &transcript),
    );
    assert!(
        output.status.success(),
        "create real CLI scope probe: {}",
        describe(&output)
    );
    let conn = repo.catalog_db().await;
    let scope = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT repo_id, worktree_id, workspace_id, workspace_fence
             FROM agent_session WHERE provider_session_id = ?",
            [probe_session.into()],
        ))
        .await
        .expect("read CLI capture scope probe")
        .expect("CLI scope probe row exists");
    let repo_id: String = scope.try_get_by("repo_id").expect("decode CLI repo id");
    let worktree_id: String = scope
        .try_get_by("worktree_id")
        .expect("decode CLI worktree id");
    let workspace_id: Option<String> = scope
        .try_get_by("workspace_id")
        .expect("decode CLI workspace id");
    let workspace_fence: Option<i64> = scope
        .try_get_by("workspace_fence")
        .expect("decode CLI workspace fence");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "UPDATE agent_session
         SET working_dir = ?, scope_state = 'scoped', repo_id = ?, worktree_id = ?,
             workspace_id = ?, workspace_fence = ?
         WHERE provider_session_id = ?",
        [
            repo.repo.to_string_lossy().to_string().into(),
            repo_id.into(),
            worktree_id.into(),
            workspace_id.into(),
            workspace_fence.into(),
            provider_session_id.into(),
        ],
    ))
    .await
    .expect("align pending terminal receipt with CLI capture scope");
}

/// Keep the integration fixture aligned with the capture boundary's stable
/// committed-checkpoint name without making its crate-private helper public.
#[cfg(feature = "storage-sqlite")]
fn committed_capture_checkpoint_id(event_id: Uuid) -> String {
    const NAMESPACE: Uuid = Uuid::from_bytes([
        0x46, 0x10, 0x71, 0x1d, 0x6e, 0x76, 0x49, 0x2f, 0xa1, 0x24, 0x11, 0x98, 0x52, 0x4d, 0x2c,
        0x87,
    ]);
    let mut name = Vec::with_capacity(48);
    name.extend_from_slice(b"libra-capture-checkpoint-v1\0committed\0");
    name.extend_from_slice(event_id.as_bytes());
    Uuid::new_v5(&NAMESPACE, &name).to_string()
}

/// Age the timestamp on a receipt that was first created by the real typed
/// runtime. This is a fixture-level database inconsistency, not a hook-host
/// clock override: the test preserves every identity/fence field and changes
/// only the historical fact doctor must classify.
#[cfg(feature = "storage-sqlite")]
async fn age_existing_pending_finalizer_receipt(
    repo: &DoctorRepo,
    session: &str,
    first_attempt_millis: i64,
) {
    let conn = repo.db().await;
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT metadata_json FROM agent_session WHERE provider_session_id = ?",
            [session.into()],
        ))
        .await
        .expect("read terminal receipt metadata")
        .expect("terminal session exists");
    let metadata_json: String = row
        .try_get_by("metadata_json")
        .expect("decode terminal receipt metadata");
    let mut metadata: Value =
        serde_json::from_str(&metadata_json).expect("terminal receipt metadata is JSON");
    let finalizer = metadata["capture_catalog_receipts_v1"]["entries"]
        .as_array_mut()
        .and_then(|entries| entries.first_mut())
        .and_then(|entry| entry.get_mut("finalizer"))
        .and_then(Value::as_object_mut)
        .expect("typed no-repository terminal created one pending finalizer");
    finalizer.insert(
        "first_attempt_millis".to_string(),
        json!(first_attempt_millis),
    );
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "UPDATE agent_session SET metadata_json = ? WHERE provider_session_id = ?",
        [
            serde_json::to_string(&metadata)
                .expect("serialize aged terminal receipt metadata")
                .into(),
            session.into(),
        ],
    ))
    .await
    .expect("persist aged terminal receipt metadata");
}

#[cfg(feature = "storage-sqlite")]
#[derive(Debug, Clone, PartialEq)]
struct RowSnapshot {
    checkpoint_id: String,
    session_id: String,
    scope: String,
    parent_commit: Option<String>,
    tree_oid: String,
    metadata_blob_oid: String,
    traces_commit: String,
    created_at: i64,
}

fn describe(out: &Output) -> String {
    format!(
        "status: {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    )
}

fn findings(report: &Value) -> Vec<Value> {
    report["checkpoint_store"]["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("checkpoint_store.findings missing: {report}"))
        .clone()
}

fn assert_store_clean(report: &Value) {
    assert_eq!(
        findings(report).len(),
        0,
        "expected a clean checkpoint store: {report}"
    );
    assert_eq!(report["checkpoint_store"]["repaired"], json!(0));
    assert_eq!(report["checkpoint_store"]["manual_required"], json!(0));
}

const TRANSCRIPT: &str =
    "{\"type\":\"user\",\"text\":\"hello doctor\"}\n{\"type\":\"assistant\",\"text\":\"done\"}\n";

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn doctor_reports_and_repairs_expired_empty_inflight_marker() {
    let repo = DoctorRepo::init();
    repo.exec_sql(
        "INSERT INTO metadata_kv (
            scope, target, `key`, value, value_type, created_at, updated_at
         ) VALUES ('agent_traces_inflight', ?, ?, ?, 'text', '0', '0')",
        vec![
            "doctor-session".into(),
            "doctor-expired-attempt".into(),
            json!({
                "schema_version": 1,
                "session_id": "doctor-session",
                "attempt_id": "doctor-expired-attempt",
                "started_at_ms": 0,
                "ttl_ms": 0
            })
            .to_string()
            .into(),
        ],
    )
    .await;

    let detected = repo.doctor_json(false);
    let finding = findings(&detected)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("expired marker finding");
    assert_eq!(finding["manual_required"], json!(false));
    assert_eq!(finding["repaired"], json!(false));

    let repaired = repo.doctor_json(true);
    let finding = findings(&repaired)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("expired marker repair finding");
    assert_eq!(finding["repaired"], json!(true));
    assert_store_clean(&repo.doctor_json(false));
}

/// An expired marker repair can be blocked by another live writer. Its
/// session and attempt are private writer identities, so neither doctor
/// output format may render the guard error that carries them.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn expired_marker_repair_redacts_live_writer_identity_in_human_and_json_output() {
    const LIVE_SESSION: &str = "live-provider-session-secret-doctor-output";
    const LIVE_ATTEMPT: &str = "live-attempt-secret-doctor-output";
    const RETRY_GUIDANCE: &str =
        "reachability repair failed closed; retry after active writers finish or rerun doctor";

    let repo = DoctorRepo::init();
    let conn = repo.db().await;
    let expired = TracesInflightMarker::new("expired-doctor-session", "expired-attempt", 0);
    let live = TracesInflightMarker::new(
        LIVE_SESSION,
        LIVE_ATTEMPT,
        chrono::Utc::now().timestamp_millis(),
    );
    write_traces_inflight_marker(&conn, &expired)
        .await
        .expect("write expired marker");
    write_traces_inflight_marker(&conn, &live)
        .await
        .expect("write live marker");
    drop(conn);

    let human = repo.run(&["agent", "doctor", "--repair"], None);
    assert!(human.status.success(), "doctor: {}", describe(&human));
    let human_output = format!(
        "{}{}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(
        human_output.contains(RETRY_GUIDANCE),
        "human report must give safe retry guidance: {human_output}"
    );
    for private_identity in [LIVE_SESSION, LIVE_ATTEMPT] {
        assert!(
            !human_output.contains(private_identity),
            "human report leaked live writer identity: {human_output}"
        );
    }

    let json = repo.run(&["agent", "doctor", "--repair", "--json"], None);
    assert!(json.status.success(), "doctor JSON: {}", describe(&json));
    let json_output = format!(
        "{}{}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    assert!(
        json_output.contains(RETRY_GUIDANCE),
        "JSON report must give safe retry guidance: {json_output}"
    );
    for private_identity in [LIVE_SESSION, LIVE_ATTEMPT] {
        assert!(
            !json_output.contains(private_identity),
            "JSON report leaked live writer identity: {json_output}"
        );
    }
    let report: Value = serde_json::from_str(String::from_utf8_lossy(&json.stdout).trim())
        .expect("doctor JSON output parses");
    let finding = report["data"]["checkpoint_store"]["findings"]
        .as_array()
        .and_then(|findings| {
            findings
                .iter()
                .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        })
        .expect("expired marker finding present");
    assert_eq!(finding["manual_required"], json!(true));
    assert_eq!(finding["repaired"], json!(false));
    assert!(
        finding["detail"]
            .as_str()
            .is_some_and(|detail| detail.ends_with(RETRY_GUIDANCE)),
        "serialized finding must retain safe retry guidance: {finding}"
    );
}

/// An expired terminal marker is recovery evidence, not authority to bind a
/// later transcript to the earlier receipt. Doctor may retire the stale
/// marker, but a replay whose source differs from the elected source must
/// remain repair-required: it must not publish a mixed checkpoint/ref or a
/// false terminal state.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(env)]
async fn doctor_repair_never_rebinds_an_expired_terminal_marker_to_changed_source() {
    let repo = DoctorRepo::init();
    let _claude_home = ClaudeHomeGuard::install(&repo.home);
    let session = "sess-doctor-expired-terminal-source-fence";
    let native_event_id = format!("{session}-no-repository-terminal-v1");
    let source_x = concat!(
        r#"{"type":"user","text":"terminal source x"}"#,
        "\n",
        r#"{"type":"assistant","text":"first durable source"}"#,
        "\n"
    );
    let source_y = concat!(
        r#"{"type":"user","text":"terminal source y"}"#,
        "\n",
        r#"{"type":"assistant","text":"later incompatible source"}"#,
        "\n"
    );
    assert_ne!(source_x, source_y, "fixture must exercise distinct sources");

    // The receipt comes from the real hook runtime. The fixture then records
    // an exact, already-expired marker as if the elected X writer crashed
    // immediately after registration and before object/ref publication.
    persist_no_repository_terminal_receipt_with_transcript(&repo, session, source_x).await;
    align_pending_session_with_cli_scope(&repo, session, source_x).await;
    let (event_id, receipt_key) = cli_claude_terminal_identity(&repo, session, &native_event_id);
    let source_x_digest = fixture_snapshot_source_commitment(&repo, source_x);
    let (session_id, checkpoint_id, generation, source_x_digest) =
        bind_expired_terminal_marker(&repo, session, event_id, &receipt_key, &source_x_digest)
            .await;

    let detected = repo.doctor_json(false);
    let finding = findings(&detected)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("expired terminal marker finding");
    assert_eq!(finding["repaired"], json!(false));
    assert_eq!(finding["manual_required"], json!(false));

    let repaired = repo.doctor_json(true);
    let finding = findings(&repaired)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("expired terminal marker repair finding");
    assert_eq!(finding["repaired"], json!(true));
    assert_eq!(finding["manual_required"], json!(false));
    let conn = repo.db().await;
    let marker_count = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS count FROM metadata_kv
             WHERE scope = 'agent_traces_inflight' AND target = ? AND `key` = ?",
            [session_id.clone().into(), checkpoint_id.clone().into()],
        ))
        .await
        .expect("read retired terminal marker")
        .expect("marker count row");
    assert_eq!(
        marker_count
            .try_get_by::<i64, _>("count")
            .expect("decode retired marker count"),
        0,
        "doctor repair must retire the exact stale marker rather than replace it"
    );
    drop(conn);

    // A later native replay has the same event identity but a different
    // authorized source. It must quarantine explicitly instead of using the
    // repaired marker slot to rebind Y under X's receipt/fence.
    let transcript = repo.write_claude_session_transcript(session, source_y);
    let mut terminal: Value =
        serde_json::from_str(&repo.envelope("SessionEnd", session, &transcript))
            .expect("terminal hook envelope is JSON");
    terminal["event_id"] = json!(native_event_id);
    let output = repo.hook("claude-code", "session-end", &terminal.to_string());
    assert!(
        output.status.success(),
        "Claude hook must acknowledge a durable repair-required result: {}",
        describe(&output)
    );

    let conn = repo.catalog_db().await;
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT state, stopped_at, metadata_json, session_id,
                    (SELECT COUNT(*) FROM agent_checkpoint
                     WHERE session_id = agent_session.session_id) AS checkpoints
             FROM agent_session WHERE provider_session_id = ?",
            [session.into()],
        ))
        .await
        .expect("read source-conflict terminal result")
        .expect("terminal session remains durable");
    let conflict_session_id: String = row
        .try_get_by("session_id")
        .expect("decode source-conflict session id");
    let repo_conn = repo.db().await;
    let marker_count: i64 = repo_conn
        .query_one_raw(Statement::from_sql_and_values(
            repo_conn.get_database_backend(),
            "SELECT COUNT(*) AS count FROM metadata_kv
             WHERE scope = 'agent_traces_inflight' AND target = ?",
            [conflict_session_id.into()],
        ))
        .await
        .expect("read source-conflict markers")
        .expect("marker count row")
        .try_get_by("count")
        .expect("decode source-conflict marker count");
    let trace_heads: i64 = repo_conn
        .query_one_raw(Statement::from_sql_and_values(
            repo_conn.get_database_backend(),
            "SELECT COUNT(*) AS count FROM reference
             WHERE name = ? AND kind = 'Branch' AND remote IS NULL
               AND \"commit\" IS NOT NULL",
            [libra::internal::branch::TRACES_BRANCH.into()],
        ))
        .await
        .expect("read source-conflict trace head")
        .expect("trace head row")
        .try_get_by("count")
        .expect("decode source-conflict trace-head count");
    drop(repo_conn);
    let metadata: Value = serde_json::from_str(
        &row.try_get_by::<String, _>("metadata_json")
            .expect("decode source-conflict metadata"),
    )
    .expect("source-conflict metadata is JSON");
    assert_eq!(
        row.try_get_by::<String, _>("state")
            .expect("decode source-conflict state"),
        "quarantined",
        "changed-source replay must quarantine the retired exact attempt: {metadata}\n{}",
        describe(&output)
    );
    assert!(
        row.try_get_by::<Option<i64>, _>("stopped_at")
            .expect("decode source-conflict stopped_at")
            .is_none(),
        "a changed-source replay must not publish terminal success"
    );
    assert_eq!(
        row.try_get_by::<i64, _>("checkpoints")
            .expect("decode source-conflict checkpoint count"),
        0,
        "repair must not publish a checkpoint with a mixed source fence"
    );
    assert_eq!(
        marker_count, 0,
        "changed-source replay must not recreate/rebind the retired marker"
    );
    assert_eq!(
        trace_heads, 0,
        "changed-source replay must not advance refs/libra/traces"
    );
    let finalizer = &metadata["capture_catalog_receipts_v1"]["entries"]
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry["intent"]["phase"] == json!("stopped"))
        })
        .expect("terminal receipt remains present")["finalizer"];
    assert_eq!(finalizer["marker_generation"], json!(generation));
    assert_eq!(finalizer["source_digest"], json!(source_x_digest));
    assert_eq!(finalizer["status"], json!("quarantined"));
    assert_eq!(
        finalizer["quarantine_reason"],
        json!("source_digest_conflict"),
        "the changed source is explicit manual recovery evidence"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn foreign_scoped_pending_session_does_not_abort_current_repo_diagnosis() {
    let repo = DoctorRepo::init();
    let foreign_session = "sess-doctor-foreign-repo-pending-finalizer";
    let current_session = "sess-doctor-current-repo-pending-finalizer";
    persist_no_repository_terminal_receipt(&repo, foreign_session).await;
    persist_no_repository_terminal_receipt(&repo, current_session).await;

    let conn = repo.db().await;
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "UPDATE agent_session SET repo_id = ? WHERE provider_session_id = ?",
        [
            "foreign-repository-identity".into(),
            format!("claude__{foreign_session}").into(),
        ],
    ))
    .await
    .expect("mark one scoped legacy session as belonging to a different repo identity");
    drop(conn);

    let report = repo.doctor_json(false);
    let finalizer_findings = findings(&report)
        .into_iter()
        .filter(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .count();
    assert_eq!(
        finalizer_findings, 2,
        "a foreign scoped receipt must not hide current-repository pending finalizers: {report}"
    );
}

/// Doctor leaves a fresh no-checkpoint terminal receipt as manual pending
/// evidence, then quarantines it only after its persisted finalizer window
/// expires. Both fixtures first drive the typed runtime, then the expired
/// fixture ages only its existing finalizer timestamp. Durable-checkpoint replay is covered by the
/// in-process coordinator fault matrix, where the test-only typed failure
/// seam is available without shipping a CLI environment switch.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn pending_finalize_is_classified_and_repairable() {
    // A no-repository terminal path has no checkpoint to prove. A fresh
    // receipt therefore remains explicit manual/replayable evidence even on
    // `--repair`; doctor must neither mark it stopped nor spend its retry
    // budget merely by inspecting it.
    let fresh_repo = DoctorRepo::init();
    let fresh_session = "sess-doctor-fresh-no-checkpoint-finalizer";
    persist_no_repository_terminal_receipt(&fresh_repo, fresh_session).await;
    let fresh_session_id = format!("claude__{fresh_session}");
    assert!(
        fresh_repo.checkpoint_rows().await.is_empty(),
        "a no-repository terminal receipt must not fabricate a checkpoint"
    );
    let fresh_detected = fresh_repo.doctor_json(false);
    let fresh_finding = findings(&fresh_detected)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("fresh no-checkpoint finalizer finding");
    assert_eq!(fresh_finding["repaired"], json!(false));
    assert_eq!(fresh_finding["manual_required"], json!(true));
    let fresh_repaired = fresh_repo.doctor_json(true);
    let fresh_repair_finding = findings(&fresh_repaired)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("fresh no-checkpoint repair finding");
    assert_eq!(fresh_repair_finding["repaired"], json!(false));
    assert_eq!(fresh_repair_finding["manual_required"], json!(true));
    let fresh_state = fresh_repo.session_show(&fresh_session_id);
    assert_ne!(
        fresh_state["state"],
        json!("stopped"),
        "fresh no-checkpoint repair must not publish a false terminal state: {fresh_state}"
    );
    assert_ne!(
        fresh_state["state"],
        json!("quarantined"),
        "doctor inspection must not prematurely quarantine a fresh replayable receipt: {fresh_state}"
    );

    // Drive the real public lifecycle writers rather than replacing the old
    // receipt with a hand-seeded generation. Its evidence must remain visible
    // after stop/resume, while doctor leaves the newer active state untouched.
    for verb in ["stop", "resume"] {
        let out = fresh_repo.run(&["agent", "session", verb, &fresh_session_id], None);
        assert!(out.status.success(), "{verb} failed: {}", describe(&out));
    }
    let database = fresh_repo.repo.join(".libra/libra.db");
    let resumed_bytes = std::fs::read(&database).unwrap();
    for repair in [false, true] {
        let report = fresh_repo.doctor_json(repair);
        let finding = findings(&report)
            .into_iter()
            .find(|f| f["inconsistency_type"] == "expired_inflight_marker")
            .expect("superseded pending_source remains visible");
        assert_eq!(finding["repaired"], json!(false));
        assert_eq!(finding["manual_required"], json!(true));
        assert!(finding["detail"].as_str().unwrap().contains("superseded"));
        assert_eq!(std::fs::read(&database).unwrap(), resumed_bytes);
        assert_eq!(
            fresh_repo.session_show(&fresh_session_id)["state"],
            json!("active")
        );
        assert!(fresh_repo.checkpoint_rows().await.is_empty());
    }

    // The same no-checkpoint receipt becomes repair-required after the
    // persisted 30-minute finalizer window. Age the real typed receipt's
    // timestamp in the fixture database rather than exposing a runtime clock
    // switch; doctor must make the *persisted* quarantine transition rather
    // than silently succeeding or publishing `stopped`.
    let exhausted_repo = DoctorRepo::init();
    let exhausted_session = "sess-doctor-expired-no-checkpoint-finalizer";
    let expired_first_attempt = chrono::Utc::now()
        .timestamp_millis()
        .saturating_sub(1_800_001);
    persist_no_repository_terminal_receipt(&exhausted_repo, exhausted_session).await;
    age_existing_pending_finalizer_receipt(
        &exhausted_repo,
        exhausted_session,
        expired_first_attempt,
    )
    .await;
    let exhausted_session_id = format!("claude__{exhausted_session}");
    assert!(
        exhausted_repo.checkpoint_rows().await.is_empty(),
        "an exhausted no-checkpoint finalizer must still have no durable checkpoint"
    );
    let exhausted_detected = exhausted_repo.doctor_json(false);
    let exhausted_finding = findings(&exhausted_detected)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("exhausted no-checkpoint finalizer finding");
    assert_eq!(exhausted_finding["repaired"], json!(false));
    assert_eq!(exhausted_finding["manual_required"], json!(true));
    let exhausted_repaired = exhausted_repo.doctor_json(true);
    let exhausted_repair_finding = findings(&exhausted_repaired)
        .into_iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .expect("exhausted no-checkpoint repair finding");
    assert_eq!(
        exhausted_repair_finding["repaired"],
        json!(false),
        "quarantine retains evidence but is not a completed checkpoint+receipt repair"
    );
    assert_eq!(exhausted_repair_finding["manual_required"], json!(true));
    let exhausted_state = exhausted_repo.session_show(&exhausted_session_id);
    assert_eq!(
        exhausted_state["state"],
        json!("quarantined"),
        "an expired no-checkpoint receipt must become visibly repair-required: {exhausted_state}"
    );
    assert_ne!(
        exhausted_state["state"],
        json!("stopped"),
        "quarantine must never claim a checkpoint-less terminal capture completed: {exhausted_state}"
    );
    assert!(
        exhausted_repo.checkpoint_rows().await.is_empty(),
        "doctor quarantine must not fabricate a checkpoint"
    );
    // Quarantine is evidence, not a clean/complete terminal capture. Repeat
    // repair must still expose it, without advancing the receipt again.
    let quarantined_bytes = std::fs::read(exhausted_repo.repo.join(".libra/libra.db")).unwrap();
    for repair in [false, true] {
        let report = exhausted_repo.doctor_json(repair);
        let finding = findings(&report)
            .into_iter()
            .find(|f| f["inconsistency_type"] == "expired_inflight_marker")
            .expect("quarantined finalizer stays manual-required");
        assert_eq!(finding["repaired"], json!(false));
        assert_eq!(finding["manual_required"], json!(true));
        assert_eq!(
            std::fs::read(exhausted_repo.repo.join(".libra/libra.db")).unwrap(),
            quarantined_bytes
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn doctor_surfaces_malformed_inflight_marker_as_manual_required() {
    let repo = DoctorRepo::init();
    repo.exec_sql(
        "INSERT INTO metadata_kv (
            scope, target, `key`, value, value_type, created_at, updated_at
         ) VALUES ('agent_traces_inflight', ?, ?, ?, 'text', '0', '0')",
        vec![
            "doctor-damaged-session".into(),
            "doctor-damaged-attempt".into(),
            "{not-json".into(),
        ],
    )
    .await;

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let finding = findings(&report)
            .into_iter()
            .find(|finding| finding["inconsistency_type"] == "invalid_inflight_marker")
            .expect("invalid marker finding");
        assert_eq!(finding["manual_required"], json!(true));
        assert_eq!(finding["repaired"], json!(false));
        assert!(
            finding["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("automatic removal is unsafe"))
        );
        // A non-canonical key is never echoed; it gets the opaque label.
        assert!(
            finding["checkpoint_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("inflight-marker-")),
            "non-canonical marker key must use the per-report label: {finding}"
        );
    }
}

/// Marker findings must stay actionable: a canonical writer attempt id (a
/// checkpoint UUID) is reported as-is for both expired and malformed
/// markers, while a non-canonical stored key falls back to the opaque
/// per-report label and never reaches either output format.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn doctor_marker_findings_report_canonical_checkpoint_ids() {
    const HOSTILE_KEY: &str = "hostile-attempt-key";

    let repo = DoctorRepo::init();
    let expired_attempt = Uuid::new_v4().to_string();
    let malformed_attempt = Uuid::new_v4().to_string();
    let conn = repo.db().await;
    write_traces_inflight_marker(
        &conn,
        &TracesInflightMarker::new("doctor-marker-session", &expired_attempt, 0),
    )
    .await
    .expect("write expired marker");
    drop(conn);
    for key in [malformed_attempt.as_str(), HOSTILE_KEY] {
        repo.exec_sql(
            "INSERT INTO metadata_kv (
                scope, target, `key`, value, value_type, created_at, updated_at
             ) VALUES ('agent_traces_inflight', ?, ?, ?, 'text', '0', '0')",
            vec![
                "doctor-marker-damaged-session".into(),
                key.into(),
                "{not-json".into(),
            ],
        )
        .await;
    }

    let report = repo.doctor_json(false);
    let all = findings(&report);
    let expired = all
        .iter()
        .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
        .unwrap_or_else(|| panic!("expired marker finding: {report}"));
    assert_eq!(
        expired["checkpoint_id"],
        json!(expired_attempt),
        "expired marker must report its canonical attempt checkpoint id: {report}"
    );
    let invalid: Vec<&Value> = all
        .iter()
        .filter(|finding| finding["inconsistency_type"] == "invalid_inflight_marker")
        .collect();
    assert_eq!(invalid.len(), 2, "two malformed markers: {report}");
    assert!(
        invalid
            .iter()
            .any(|finding| finding["checkpoint_id"] == json!(malformed_attempt)),
        "canonical malformed marker key must be reported as-is: {report}"
    );
    assert!(
        invalid.iter().any(|finding| finding["checkpoint_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("inflight-marker-"))),
        "non-canonical malformed marker key must use the per-report label: {report}"
    );

    let human = repo.run(&["agent", "doctor"], None);
    assert!(human.status.success(), "doctor: {}", describe(&human));
    let human_output = format!(
        "{}{}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(
        human_output.contains(&expired_attempt) && human_output.contains(&malformed_attempt),
        "human report must name canonical marker checkpoint ids: {human_output}"
    );
    assert!(
        !human_output.contains(HOSTILE_KEY) && !report.to_string().contains(HOSTILE_KEY),
        "non-canonical marker key must never be echoed: {human_output} / {report}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn doctor_surfaces_conflicted_coverage_claim_without_raw_identity() {
    let repo = DoctorRepo::init();
    let session = "conflict-doctor-sensitive-session";
    let raw_content = "DOCTOR_RAW_REASONING_CONTENT_CANARY";
    repo.ingest_checkpoint(session, TRANSCRIPT);
    for schema_version in [1_i64, 2] {
        repo.exec_sql(
            "INSERT INTO agent_coverage_claim (
                session_id, logical_turn_key, coverage_schema_version,
                coverage_digest, completeness, revision, state, source_channel,
                created_at, updated_at
             )
             SELECT session_id, 'doctor-conflict-turn', ?, ?, 'complete', 1,
                    'conflicted', 'import', 1, 1
             FROM agent_session WHERE provider_session_id = ?",
            vec![schema_version.into(), "a".repeat(64).into(), session.into()],
        )
        .await;
        repo.exec_sql(
            "INSERT INTO agent_coverage_conflict (
                session_id, logical_turn_key, coverage_schema_version,
                incumbent_revision, incumbent_digest, incumbent_checkpoint_id,
                incoming_digest, incoming_source_channel, incoming_observed_at,
                incoming_canonical_json, incoming_redaction_report_json
             )
             SELECT session_id, 'doctor-conflict-turn', ?, 1, ?, NULL, ?,
                    'import', ?, ?, ?
             FROM agent_session WHERE provider_session_id = ?",
            vec![
                schema_version.into(),
                "a".repeat(64).into(),
                if schema_version == 1 {
                    "b".repeat(64).into()
                } else {
                    "c".repeat(64).into()
                },
                schema_version.into(),
                json!([{"role":"reasoning","text":raw_content}])
                    .to_string()
                    .into(),
                json!({"matches":[],"bytes_scanned":0,"bytes_redacted":0,
                       "private_identity":"DOCTOR_RAW_IDENTITY_CANARY"})
                .to_string()
                .into(),
                session.into(),
            ],
        )
        .await;
    }

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let args = if repair {
            vec!["agent", "doctor", "--repair"]
        } else {
            vec!["agent", "doctor"]
        };
        let human = repo.run(&args, None);
        assert!(human.status.success(), "{}", describe(&human));
        let rendered = format!(
            "{report} {} {}",
            String::from_utf8_lossy(&human.stdout),
            String::from_utf8_lossy(&human.stderr)
        );
        for private in [
            session,
            "doctor-conflict-turn",
            raw_content,
            "DOCTOR_RAW_IDENTITY_CANARY",
        ] {
            assert!(
                !rendered.contains(private),
                "private doctor content: {rendered}"
            );
        }
        let conflict_findings = findings(&report)
            .into_iter()
            .filter(|finding| finding["inconsistency_type"] == "conflicted_coverage_claim")
            .collect::<Vec<_>>();
        assert_eq!(conflict_findings.len(), 2);
        assert_ne!(
            conflict_findings[0]["checkpoint_id"], conflict_findings[1]["checkpoint_id"],
            "schema versions need distinct sanitized finding identities"
        );
        for (index, finding) in conflict_findings.iter().enumerate() {
            assert_eq!(finding["manual_required"], json!(true));
            assert_eq!(finding["repaired"], json!(false));
            let rendered = finding.to_string();
            assert!(
                !rendered.contains(session),
                "raw session identity leaked: {rendered}"
            );
            assert!(rendered.contains(&format!("coverage schema {}", index + 1)));
            assert!(rendered.contains("incumbent revision 1"));
            assert!(
                !rendered.contains("incoming digest="),
                "doctor must not render an incoming durable digest: {rendered}"
            );
            assert!(
                rendered.contains("incoming redacted evidence and its redaction report"),
                "doctor should retain a content-free recovery direction: {rendered}"
            );
            assert!(rendered.contains("are stored in agent_coverage_conflict"));
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn reasoning_identity_conflict_has_payload_free_doctor_reason() {
    let repo = DoctorRepo::init();
    let session = "identity-conflict-private-session";
    repo.ingest_checkpoint(session, TRANSCRIPT);
    repo.exec_sql(
        "INSERT INTO agent_coverage_claim (
            session_id, logical_turn_key, coverage_schema_version,
            coverage_digest, completeness, revision, state, source_channel, created_at, updated_at
         ) SELECT session_id, 'private-turn-coordinate', 1, ?, 'complete', 1,
                  'conflicted', 'live', 1, 1 FROM agent_session WHERE provider_session_id = ?",
        vec!["a".repeat(64).into(), session.into()],
    )
    .await;
    let report = json!({
        "matches": [], "bytes_scanned": 0, "bytes_redacted": 0,
        "reason": "reasoning_identity_changed",
        "descriptor_mac": "IDENTITY_PRIVATE_MAC_CANARY",
        "source_coordinates": "IDENTITY_PRIVATE_COORDINATE_CANARY",
        "preimage": "IDENTITY_PRIVATE_PAYLOAD_CANARY"
    })
    .to_string();
    repo.exec_sql(
        "INSERT INTO agent_coverage_conflict (
            session_id, logical_turn_key, coverage_schema_version,
            incumbent_revision, incumbent_digest, incumbent_checkpoint_id,
            incoming_digest, incoming_source_channel, incoming_observed_at,
            incoming_canonical_json, incoming_redaction_report_json
         ) SELECT session_id, 'private-turn-coordinate', 1, 1, ?, NULL, ?, 'live', 1, '[]', ?
           FROM agent_session WHERE provider_session_id = ?",
        vec![
            "a".repeat(64).into(),
            "a".repeat(64).into(),
            report.into(),
            session.into(),
        ],
    )
    .await;
    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let identity_findings = findings(&report)
            .into_iter()
            .filter(|finding| finding["inconsistency_type"] == "conflicted_coverage_claim")
            .collect::<Vec<_>>();
        assert_eq!(identity_findings.len(), 1);
        assert_eq!(identity_findings[0]["manual_required"], json!(true));
        assert_eq!(identity_findings[0]["repaired"], json!(false));
        assert!(
            identity_findings[0]["detail"]
                .as_str()
                .unwrap()
                .contains("reasoning_identity_changed")
        );
        let human = repo.run(&["agent", "doctor"], None);
        assert!(human.status.success(), "{}", describe(&human));
        let outputs = format!(
            "{report} {} {}",
            String::from_utf8_lossy(&human.stdout),
            String::from_utf8_lossy(&human.stderr)
        );
        assert!(outputs.contains("reasoning_identity_changed"));
        for private in [
            session,
            "private-turn-coordinate",
            "IDENTITY_PRIVATE_MAC_CANARY",
            "IDENTITY_PRIVATE_COORDINATE_CANARY",
            "IDENTITY_PRIVATE_PAYLOAD_CANARY",
        ] {
            assert!(
                !outputs.contains(private),
                "private identity evidence leaked: {private}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Loose-object reading helpers (E4 tree navigation for sidecar tests)
// ---------------------------------------------------------------------------

/// Read + zlib-decode one loose object, returning `(type, body)`.
#[cfg(feature = "storage-sqlite")]
fn read_loose(repo: &DoctorRepo, oid: &str) -> (String, Vec<u8>) {
    let raw = repo.loose_object_bytes(oid);
    let mut decoder = flate2::read::ZlibDecoder::new(&raw[..]);
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).expect("zlib decode");
    let header_end = decoded
        .iter()
        .position(|&b| b == 0)
        .expect("object header terminator");
    let header = std::str::from_utf8(&decoded[..header_end]).expect("utf8 header");
    let object_type = header
        .split(' ')
        .next()
        .expect("object type in header")
        .to_string();
    (object_type, decoded[header_end + 1..].to_vec())
}

/// Parse a (SHA-1) tree object's entries as `(mode, name, oid)`.
#[cfg(feature = "storage-sqlite")]
fn tree_entries(repo: &DoctorRepo, oid: &str) -> Vec<(String, String, String)> {
    let (object_type, body) = read_loose(repo, oid);
    assert_eq!(object_type, "tree", "object {oid} must be a tree");
    let mut entries = Vec::new();
    let mut cursor = 0;
    while cursor < body.len() {
        let space = cursor
            + body[cursor..]
                .iter()
                .position(|&b| b == b' ')
                .expect("mode terminator");
        let mode = std::str::from_utf8(&body[cursor..space])
            .expect("utf8 mode")
            .to_string();
        let name_start = space + 1;
        let null = name_start
            + body[name_start..]
                .iter()
                .position(|&b| b == 0)
                .expect("name terminator");
        let name = std::str::from_utf8(&body[name_start..null])
            .expect("utf8 name")
            .to_string();
        let hash_start = null + 1;
        let entry_oid = hex::encode(&body[hash_start..hash_start + 20]);
        entries.push((mode, name, entry_oid));
        cursor = hash_start + 20;
    }
    entries
}

#[cfg(feature = "storage-sqlite")]
fn subtree_oid(repo: &DoctorRepo, tree: &str, name: &str) -> String {
    tree_entries(repo, tree)
        .into_iter()
        .find(|(mode, entry_name, _)| entry_name == name && mode == "40000")
        .unwrap_or_else(|| panic!("tree entry '{name}' missing from tree {tree}"))
        .2
}

/// All blob entries of the checkpoint's inner E4 tree as
/// `path → oid` pairs (top-level sidecars plus `events/…` and
/// `transcript/…` leaves).
#[cfg(feature = "storage-sqlite")]
fn checkpoint_sidecars(repo: &DoctorRepo, row: &RowSnapshot) -> Vec<(String, String)> {
    let checkpoint = subtree_oid(repo, &row.tree_oid, "checkpoint");
    let prefix = subtree_oid(repo, &checkpoint, &row.checkpoint_id[..2]);
    let inner = subtree_oid(repo, &prefix, &row.checkpoint_id[2..]);
    let mut out = Vec::new();
    for (mode, name, oid) in tree_entries(repo, &inner) {
        if mode == "40000" {
            for (_, leaf_name, leaf_oid) in tree_entries(repo, &oid) {
                out.push((format!("{name}/{leaf_name}"), leaf_oid));
            }
        } else {
            out.push((name, oid));
        }
    }
    out
}

#[cfg(feature = "storage-sqlite")]
fn sidecar_oid(repo: &DoctorRepo, row: &RowSnapshot, path: &str) -> String {
    checkpoint_sidecars(repo, row)
        .into_iter()
        .find(|(entry_path, _)| entry_path == path)
        .unwrap_or_else(|| panic!("sidecar '{path}' missing from checkpoint tree"))
        .1
}

#[cfg(feature = "storage-sqlite")]
fn delete_loose_object(repo: &DoctorRepo, oid: &str) -> Vec<u8> {
    let path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read loose object {oid}: {e}"));
    std::fs::remove_file(&path).unwrap_or_else(|e| panic!("delete loose object {oid}: {e}"));
    bytes
}

#[cfg(feature = "storage-sqlite")]
fn restore_loose_object(repo: &DoctorRepo, oid: &str, bytes: &[u8]) {
    let path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    std::fs::write(&path, bytes).unwrap_or_else(|e| panic!("restore loose object {oid}: {e}"));
}

// ---------------------------------------------------------------------------
// Class 2 — ref-reachable commit without catalog row (crash window B)
// ---------------------------------------------------------------------------

/// Ingest a checkpoint, DELETE its `agent_checkpoint` row: doctor detects
/// `missing_catalog_row`; `--repair` re-INSERTs the row with the original
/// key fields (including `parent_commit`, reconstructed from the
/// `Libra-Parent-Commit` trailer); a second run of either mode is clean.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class2_missing_catalog_row_detected_and_repaired() {
    let repo = DoctorRepo::init();

    // A user commit first, so the checkpoint's parent_commit is Some(head)
    // and the class-2 trailer reconstruction path is exercised end-to-end.
    std::fs::write(repo.repo.join("seed.txt"), "seed\n").expect("write seed file");
    let out = repo.run(&["add", "seed.txt"], None);
    assert!(out.status.success(), "libra add: {}", describe(&out));
    let out = repo.run(&["commit", "-m", "seed"], None);
    assert!(out.status.success(), "libra commit: {}", describe(&out));

    repo.ingest_checkpoint("sess-class2", TRANSCRIPT);
    let rows = repo.checkpoint_rows().await;
    assert_eq!(rows.len(), 1, "expected exactly one checkpoint: {rows:?}");
    let original = rows[0].clone();
    assert!(
        original.parent_commit.is_some(),
        "with a user commit the checkpoint must record a parent_commit"
    );

    // Baseline: healthy store.
    assert_store_clean(&repo.doctor_json(false));

    // Fabricate window B: ref advanced, catalog row missing.
    repo.exec_sql(
        "DELETE FROM agent_checkpoint WHERE checkpoint_id = ?",
        vec![original.checkpoint_id.clone().into()],
    )
    .await;

    // Detection-only: reported, not repaired, nothing written back.
    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(found[0]["inconsistency_type"], json!("missing_catalog_row"));
    assert_eq!(found[0]["checkpoint_id"], json!(original.checkpoint_id));
    assert_eq!(found[0]["repaired"], json!(false));
    assert_eq!(found[0]["manual_required"], json!(false));
    assert_eq!(report["checkpoint_store"]["repair_applied"], json!(false));
    assert!(
        repo.checkpoint_rows().await.is_empty(),
        "detection-only must not write the row back"
    );

    // Repair: the row comes back, equal on every key field.
    let report = repo.doctor_json(true);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(found[0]["repaired"], json!(true));
    assert_eq!(report["checkpoint_store"]["repaired"], json!(1));
    let rows = repo.checkpoint_rows().await;
    assert_eq!(rows.len(), 1, "repair must reinsert exactly one row");
    assert_eq!(
        rows[0], original,
        "repaired row must match the original on all key fields"
    );

    // Idempotency: both modes are now clean no-ops.
    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
    assert_eq!(repo.checkpoint_rows().await, vec![original]);
}

/// A checkpoint tree entry is not a trusted catalog key. A malformed name can
/// still point at otherwise valid metadata/session state, so class 2 must keep
/// it out of both the reachable map and the repair INSERT path.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class2_noncanonical_checkpoint_identity_is_manual_and_never_inserted() {
    const MALFORMED_CHECKPOINT_ID: &str = "zznot-a-canonical-uuid";
    const MANUAL_DETAIL: &str = "invalid checkpoint identity in refs/libra/traces; manual repair required because automatic catalog reconstruction is unsafe";

    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-class2-noncanonical", TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);
    assert_store_clean(&repo.doctor_json(false));

    // Reuse the real checkpoint's valid inner tree and metadata, but publish
    // it under an attacker-shaped `checkpoint/<prefix>/<rest>` tree entry.
    // Before the identity gate, this made class 2 reconstruct and INSERT a
    // second catalog row whose primary key was the malformed entry name.
    let libra_dir = repo.repo.join(".libra");
    let read_tree = |oid: &ObjectHash| -> Tree {
        let bytes = libra::utils::object::read_git_object(&libra_dir, oid)
            .unwrap_or_else(|error| panic!("read test tree {oid}: {error}"));
        Tree::from_bytes(&bytes, *oid)
            .unwrap_or_else(|error| panic!("parse test tree {oid}: {error}"))
    };
    let root_oid: ObjectHash = original
        .tree_oid
        .parse()
        .expect("parse original checkpoint root tree OID");
    let root = read_tree(&root_oid);
    let checkpoint_tree_oid = root
        .tree_items
        .iter()
        .find(|item| item.name == "checkpoint" && item.mode == TreeItemMode::Tree)
        .expect("checkpoint root entry")
        .id;
    let checkpoint_tree = read_tree(&checkpoint_tree_oid);
    let prefix_tree_oid = checkpoint_tree
        .tree_items
        .iter()
        .find(|item| item.name == original.checkpoint_id[..2] && item.mode == TreeItemMode::Tree)
        .expect("checkpoint prefix entry")
        .id;
    let prefix_tree = read_tree(&prefix_tree_oid);
    let inner_tree_oid = prefix_tree
        .tree_items
        .iter()
        .find(|item| item.name == original.checkpoint_id[2..] && item.mode == TreeItemMode::Tree)
        .expect("checkpoint inner tree entry")
        .id;

    let write_tree = |items: Vec<TreeItem>| -> ObjectHash {
        let tree = Tree::from_tree_items(items).expect("build malformed checkpoint tree");
        let data = tree.to_data().expect("serialize malformed checkpoint tree");
        libra::utils::object::write_git_object(&libra_dir, "tree", &data)
            .expect("write malformed checkpoint tree")
    };
    let malformed_prefix_tree = write_tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        inner_tree_oid,
        MALFORMED_CHECKPOINT_ID[2..].to_string(),
    )]);
    let malformed_checkpoint_tree = write_tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        malformed_prefix_tree,
        MALFORMED_CHECKPOINT_ID[..2].to_string(),
    )]);
    let malformed_root_tree = write_tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        malformed_checkpoint_tree,
        "checkpoint".to_string(),
    )]);
    let parent_commit: ObjectHash = original
        .traces_commit
        .parse()
        .expect("parse original traces commit OID");
    let author = Signature::new(
        SignatureType::Author,
        "Libra".to_string(),
        "traces@libra".to_string(),
    );
    let committer = Signature::new(
        SignatureType::Committer,
        "Libra".to_string(),
        "traces@libra".to_string(),
    );
    let commit = Commit::new(
        author,
        committer,
        malformed_root_tree,
        vec![parent_commit],
        "traces: malformed checkpoint identity\n\nLibra-Scope: committed\n",
    );
    let commit_data = commit.to_data().expect("serialize malformed traces commit");
    let commit_oid = libra::utils::object::write_git_object(&libra_dir, "commit", &commit_data)
        .expect("write malformed traces commit");
    repo.exec_sql(
        "UPDATE reference SET \"commit\" = ? \
         WHERE name = 'traces' AND kind = 'Branch' AND remote IS NULL",
        vec![commit_oid.to_string().into()],
    )
    .await;

    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one manual finding expected: {report}");
    assert_eq!(found[0]["inconsistency_type"], json!("missing_catalog_row"));
    assert_eq!(found[0]["checkpoint_id"], json!("checkpoint-id-redacted"));
    assert_eq!(found[0]["detail"], json!(MANUAL_DETAIL));
    assert_eq!(found[0]["repaired"], json!(false));
    assert_eq!(found[0]["manual_required"], json!(true));
    assert_eq!(
        report["checkpoint_store"]["ref_reachable_checkpoints"],
        json!(1),
        "only the valid parent checkpoint may enter the reachability map: {report}"
    );
    assert!(
        !report.to_string().contains(MALFORMED_CHECKPOINT_ID),
        "doctor JSON must not reflect the malformed tree entry: {report}"
    );
    assert_eq!(
        repo.checkpoint_rows().await,
        vec![original.clone()],
        "detection-only must not persist the malformed identity"
    );
    let human = repo.run(&["agent", "doctor"], None);
    assert!(human.status.success(), "doctor: {}", describe(&human));
    let human_output = format!(
        "{}{}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(
        human_output.contains(MANUAL_DETAIL),
        "human report must retain the fixed manual guidance: {human_output}"
    );
    assert!(
        !human_output.contains(MALFORMED_CHECKPOINT_ID),
        "human report must not reflect the malformed tree entry: {human_output}"
    );

    let report = repo.doctor_json(true);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one manual finding expected: {report}");
    assert_eq!(found[0]["repaired"], json!(false));
    assert_eq!(found[0]["manual_required"], json!(true));
    assert_eq!(report["checkpoint_store"]["repaired"], json!(0));
    assert_eq!(report["checkpoint_store"]["manual_required"], json!(1));
    assert!(
        !report.to_string().contains(MALFORMED_CHECKPOINT_ID),
        "repair report must not reflect the malformed tree entry: {report}"
    );
    assert_eq!(
        repo.checkpoint_rows().await,
        vec![original],
        "--repair must never persist a catalog row for the malformed identity"
    );
}

/// A failed scoped catalog repair must not relay an underlying error chain to
/// either presentation format. In particular, provider session identifiers
/// can occur in SQLite/ownership failures, but are never safe to expose from
/// doctor output.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn scoped_catalog_repair_failure_redacts_provider_identity_in_human_and_json_output() {
    const PROVIDER_SESSION_ID: &str = "provider-session-secret-doctor-output";
    const RETRY_GUIDANCE: &str = "scoped catalog repair failed closed; rerun doctor from the current workspace after resolving the ownership record";

    let repo = DoctorRepo::init();
    repo.ingest_checkpoint(PROVIDER_SESSION_ID, TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);
    repo.exec_sql(
        "DELETE FROM agent_checkpoint WHERE checkpoint_id = ?",
        vec![original.checkpoint_id.clone().into()],
    )
    .await;
    // Force the repair's INSERT to fail with the actual provider identity in
    // the lower error. The public doctor report must use its fixed guidance
    // instead of rendering that error chain.
    repo.exec_sql(
        "CREATE TRIGGER doctor_repair_provider_identity_failure
         BEFORE INSERT ON agent_checkpoint
         BEGIN
             SELECT RAISE(FAIL, 'provider-session-secret-doctor-output');
         END",
        vec![],
    )
    .await;

    let human = repo.run(&["agent", "doctor", "--repair"], None);
    assert!(human.status.success(), "doctor: {}", describe(&human));
    let human_output = format!(
        "{}{}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(
        human_output.contains(RETRY_GUIDANCE),
        "human report must give safe retry guidance: {human_output}"
    );
    assert!(
        !human_output.contains(PROVIDER_SESSION_ID),
        "human report leaked provider identity: {human_output}"
    );

    let json = repo.run(&["agent", "doctor", "--repair", "--json"], None);
    assert!(json.status.success(), "doctor JSON: {}", describe(&json));
    let json_output = format!(
        "{}{}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    assert!(
        json_output.contains(RETRY_GUIDANCE),
        "JSON report must give safe retry guidance: {json_output}"
    );
    assert!(
        !json_output.contains(PROVIDER_SESSION_ID),
        "JSON report leaked provider identity: {json_output}"
    );
    let report: Value = serde_json::from_str(String::from_utf8_lossy(&json.stdout).trim())
        .expect("doctor JSON output parses");
    let finding = report["data"]["checkpoint_store"]["findings"]
        .as_array()
        .and_then(|findings| findings.first())
        .expect("failed repair finding present");
    assert_eq!(finding["manual_required"], json!(true));
    assert_eq!(finding["repaired"], json!(false));
    let detail = finding["detail"].as_str().expect("finding detail string");
    assert!(
        detail.ends_with(RETRY_GUIDANCE) && !detail.contains(PROVIDER_SESSION_ID),
        "serialized finding must retain only safe retry guidance: {detail}"
    );
}

// ---------------------------------------------------------------------------
// Class 1 — DB row vs object store / ref truth
// ---------------------------------------------------------------------------

/// Corrupt all three OID columns of a ref-reachable row: doctor reports
/// `stale_catalog_row`; `--repair` rebuilds the columns from
/// `refs/libra/traces`; second run clean.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class1_stale_row_repaired_from_ref() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-class1", TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);

    repo.exec_sql(
        "UPDATE agent_checkpoint SET tree_oid = ?, metadata_blob_oid = ?, traces_commit = ? \
         WHERE checkpoint_id = ?",
        vec![
            "a".repeat(40).into(),
            "b".repeat(40).into(),
            "c".repeat(40).into(),
            original.checkpoint_id.clone().into(),
        ],
    )
    .await;

    // Detection-only: reported as auto-repairable, row left corrupt.
    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(found[0]["inconsistency_type"], json!("stale_catalog_row"));
    assert_eq!(found[0]["checkpoint_id"], json!(original.checkpoint_id));
    assert_eq!(found[0]["manual_required"], json!(false));
    assert_eq!(found[0]["repaired"], json!(false));
    let still_corrupt = repo.checkpoint_rows().await.remove(0);
    assert_eq!(still_corrupt.tree_oid, "a".repeat(40));

    // Repair restores every OID column from the ref-reachable commit.
    let report = repo.doctor_json(true);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(found[0]["repaired"], json!(true));
    let repaired = repo.checkpoint_rows().await.remove(0);
    assert_eq!(
        repaired, original,
        "repair must restore tree_oid/metadata_blob_oid/traces_commit from the ref"
    );
    let conn = repo.catalog_db().await;
    let generation = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT sync_revision FROM agent_checkpoint WHERE checkpoint_id = ?",
            [repaired.checkpoint_id.clone().into()],
        ))
        .await
        .expect("query repaired checkpoint generation")
        .expect("repaired checkpoint row")
        .try_get_by::<i64, _>("sync_revision")
        .expect("decode repaired checkpoint generation");
    assert_eq!(
        generation, 2,
        "verified doctor repair must advance the cloud checkpoint generation"
    );
    drop(conn);

    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
}

/// A checkpoint suffering BOTH a stale catalog row (class 1,
/// auto-repairable) and missing `object_index` rows (class 3) must be
/// fully fixed by a SINGLE `doctor --repair` run — an auto-repairable
/// stale finding must not suppress the ref-side class-3 check, or
/// cloud-sync visibility would stay broken until a second invocation.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn stale_row_and_missing_object_index_fixed_in_single_repair() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-stale-and-index", TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);
    let oids = [
        original.traces_commit.as_str(),
        original.tree_oid.as_str(),
        original.metadata_blob_oid.as_str(),
    ];
    let index_before = repo.object_index_rows(&oids).await;
    assert_eq!(index_before.len(), 3, "writer baseline: {index_before:?}");

    // Fabricate both inconsistencies on the same checkpoint: corrupt the
    // row's OID columns AND drop the object_index rows of the real
    // (ref-side) objects.
    repo.exec_sql(
        "UPDATE agent_checkpoint SET tree_oid = ?, metadata_blob_oid = ?, traces_commit = ? \
         WHERE checkpoint_id = ?",
        vec![
            "a".repeat(40).into(),
            "b".repeat(40).into(),
            "c".repeat(40).into(),
            original.checkpoint_id.clone().into(),
        ],
    )
    .await;
    repo.exec_sql(
        "DELETE FROM object_index WHERE o_id IN (?, ?, ?)",
        oids.iter().map(|oid| (*oid).into()).collect(),
    )
    .await;

    // Detection sees both findings, both auto-repairable, and the class-3
    // finding names the REF-side (real) OIDs, not the corrupt columns.
    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 2, "both findings expected: {report}");
    let stale = found
        .iter()
        .find(|f| f["inconsistency_type"] == json!("stale_catalog_row"))
        .unwrap_or_else(|| panic!("stale finding missing: {report}"));
    let index = found
        .iter()
        .find(|f| f["inconsistency_type"] == json!("missing_object_index"))
        .unwrap_or_else(|| panic!("class-3 finding missing: {report}"));
    assert_eq!(stale["checkpoint_id"], json!(original.checkpoint_id));
    assert_eq!(index["checkpoint_id"], json!(original.checkpoint_id));
    assert_eq!(report["checkpoint_store"]["manual_required"], json!(0));
    let detail = index["detail"].as_str().unwrap_or_default();
    for oid in &oids {
        assert!(
            detail.contains(*oid),
            "class-3 detail must name the ref-side OID {oid}: {detail}"
        );
    }
    assert!(
        !detail.contains(&"a".repeat(40)),
        "class-3 must not target the corrupt column values: {detail}"
    );

    // ONE --repair run fixes both.
    let report = repo.doctor_json(true);
    let found = findings(&report);
    assert_eq!(found.len(), 2, "both findings expected: {report}");
    assert!(
        found.iter().all(|f| f["repaired"] == json!(true)),
        "a single --repair must fix the stale row AND the index rows: {report}"
    );
    assert_eq!(report["checkpoint_store"]["repaired"], json!(2));
    assert_eq!(
        repo.checkpoint_rows().await,
        vec![original.clone()],
        "row restored from the ref"
    );
    let mut index_after = repo.object_index_rows(&oids).await;
    index_after.sort();
    let mut expected = index_before.clone();
    expected.sort();
    assert_eq!(
        index_after, expected,
        "object_index rows restored to the writer baseline in the same run"
    );

    // Second runs are clean no-ops.
    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
}

/// Genuinely missing objects (and no ref to rebuild from) are reported as
/// `missing_objects`, require manual action, and are never "repaired" by
/// destructive means — the row survives `--repair` untouched.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class1_missing_objects_reported_manual_only() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-missing", TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);

    // Drop the traces ref (nothing ref-reachable any more) and delete the
    // metadata blob object from the store.
    repo.exec_sql(
        "DELETE FROM reference WHERE name = ? AND kind = 'Branch'",
        vec!["traces".into()],
    )
    .await;
    let blob_path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&original.metadata_blob_oid[..2])
        .join(&original.metadata_blob_oid[2..]);
    std::fs::remove_file(&blob_path).expect("delete metadata blob object");

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let found = findings(&report);
        assert_eq!(found.len(), 1, "one finding expected: {report}");
        assert_eq!(found[0]["inconsistency_type"], json!("missing_objects"));
        assert_eq!(found[0]["checkpoint_id"], json!(original.checkpoint_id));
        assert_eq!(found[0]["manual_required"], json!(true));
        assert_eq!(found[0]["repaired"], json!(false));
        assert!(
            found[0]["detail"]
                .as_str()
                .unwrap_or_default()
                .contains(&original.metadata_blob_oid),
            "detail must name the missing object: {report}"
        );
        assert_eq!(report["checkpoint_store"]["manual_required"], json!(1));
        // No destructive action: the row is still exactly as written.
        assert_eq!(repo.checkpoint_rows().await, vec![original.clone()]);
    }
}

// ---------------------------------------------------------------------------
// Class 3 — object_index rows missing for catalog-known OIDs
// ---------------------------------------------------------------------------

/// DELETE the `object_index` rows of a checkpoint's three OIDs: doctor
/// detects `missing_object_index`; `--repair` re-inserts rows equivalent
/// to the writer's enqueue (same o_type/o_size/repo_id); second run clean.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class3_missing_object_index_reinserted() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-class3", TRANSCRIPT);
    let row = repo.checkpoint_rows().await.remove(0);
    let oids = [
        row.traces_commit.as_str(),
        row.tree_oid.as_str(),
        row.metadata_blob_oid.as_str(),
    ];

    // Baseline: the writer's background indexer catalogued all three
    // (the CLI drains its index queue before exiting).
    let before = repo.object_index_rows(&oids).await;
    assert_eq!(
        before.len(),
        3,
        "expected object_index rows for commit/tree/metadata: {before:?}"
    );

    repo.exec_sql(
        "DELETE FROM object_index WHERE o_id IN (?, ?, ?)",
        oids.iter().map(|oid| (*oid).into()).collect(),
    )
    .await;

    // Detection-only.
    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(
        found[0]["inconsistency_type"],
        json!("missing_object_index")
    );
    assert_eq!(found[0]["checkpoint_id"], json!(row.checkpoint_id));
    assert_eq!(found[0]["manual_required"], json!(false));
    let detail = found[0]["detail"].as_str().unwrap_or_default();
    for oid in &oids {
        assert!(detail.contains(*oid), "detail must list {oid}: {detail}");
    }
    assert!(
        repo.object_index_rows(&oids).await.is_empty(),
        "detection-only must not reinsert object_index rows"
    );

    // Repair: rows come back with the writer's semantics.
    let report = repo.doctor_json(true);
    assert_eq!(findings(&report)[0]["repaired"], json!(true));
    let mut after = repo.object_index_rows(&oids).await;
    after.sort();
    let mut expected = before.clone();
    expected.sort();
    assert_eq!(
        after, expected,
        "repaired rows must match the writer-enqueued rows on o_id/o_type/o_size/repo_id"
    );

    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
    assert_eq!(
        repo.object_index_rows(&oids).await.len(),
        3,
        "second repair run must not duplicate rows"
    );
}

/// A readable loose-object pathname is not enough evidence to repair its
/// cloud index. If a later transcript object fails descriptor-pinned zlib/hash
/// validation, doctor must mark the whole checkpoint manual and leave even
/// earlier missing rows untouched rather than publishing a partial capture.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class3_corrupt_object_requires_manual_without_partial_index_repair() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-class3-corrupt", TRANSCRIPT);
    let row = repo.checkpoint_rows().await.remove(0);
    let manifest_oid = sidecar_oid(&repo, &row, "manifest.json");
    let transcript_oid = sidecar_oid(&repo, &row, "transcript/claude_code.jsonl");
    let missing_oids = [row.traces_commit.as_str(), manifest_oid.as_str()];

    assert_eq!(
        repo.object_index_rows(&missing_oids).await.len(),
        2,
        "fixture needs writer-created rows to prove no partial repair"
    );
    repo.exec_sql(
        "DELETE FROM object_index WHERE o_id IN (?, ?)",
        missing_oids.iter().map(|oid| (*oid).into()).collect(),
    )
    .await;

    // Keep the named loose object in place so the class-1 existence sweep
    // succeeds; its malformed compressed content is discovered only by the
    // class-3 descriptor-pinned integrity validation.
    let transcript_path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&transcript_oid[..2])
        .join(&transcript_oid[2..]);
    std::fs::write(&transcript_path, b"not a zlib stream")
        .expect("corrupt transcript loose object");

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let found = findings(&report);
        assert_eq!(found.len(), 1, "one manual finding expected: {report}");
        assert_eq!(
            found[0]["inconsistency_type"],
            json!("missing_object_index")
        );
        assert_eq!(found[0]["checkpoint_id"], json!(row.checkpoint_id));
        assert_eq!(found[0]["manual_required"], json!(true));
        assert_eq!(found[0]["repaired"], json!(false));
        assert!(
            found[0]["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("no object-index rows were changed"),
            "the fail-closed reason must be explicit: {report}"
        );
        assert!(
            repo.object_index_rows(&missing_oids).await.is_empty(),
            "a corrupt later object must not restore an earlier index row"
        );
    }
}

/// A single missing E4 sidecar blob (`redaction_report.json`) — the row
/// columns are all intact — is a class-1 `missing_objects` finding naming
/// the sidecar; `--repair` cannot resurrect a lost blob (manual only, no
/// destructive action), and the store reports healthy again only once the
/// object returns.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class1_missing_sidecar_blob_detected_manual_only() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-sidecar", TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);
    let report_oid = sidecar_oid(&repo, &original, "redaction_report.json");
    let saved = delete_loose_object(&repo, &report_oid);

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let found = findings(&report);
        assert_eq!(found.len(), 1, "one finding expected: {report}");
        assert_eq!(found[0]["inconsistency_type"], json!("missing_objects"));
        assert_eq!(found[0]["checkpoint_id"], json!(original.checkpoint_id));
        assert_eq!(found[0]["manual_required"], json!(true));
        assert_eq!(found[0]["repaired"], json!(false));
        let detail = found[0]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("redaction_report.json") && detail.contains(&report_oid),
            "detail must name the missing sidecar and its OID: {detail}"
        );
        // Not a legacy misclassification, and no destructive action.
        assert_eq!(
            report["checkpoint_store"]["legacy_v1_checkpoints"],
            json!(0)
        );
        assert_eq!(repo.checkpoint_rows().await, vec![original.clone()]);
    }

    // Healthy again only after the object is restored.
    restore_loose_object(&repo, &report_oid, &saved);
    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
}

/// A missing `manifest.json` blob is class-1 `missing_objects` — NOT
/// legacy-v1 (the tree entry still exists; legacy means the entry is
/// absent) — and one missing manifest must not hide other missing
/// sidecars: a simultaneously deleted `content_hash.txt` is named too.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class1_missing_manifest_is_not_legacy_and_other_sidecars_still_checked() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-manifest", TRANSCRIPT);
    let original = repo.checkpoint_rows().await.remove(0);
    let manifest_oid = sidecar_oid(&repo, &original, "manifest.json");
    let hash_oid = sidecar_oid(&repo, &original, "content_hash.txt");
    delete_loose_object(&repo, &manifest_oid);
    delete_loose_object(&repo, &hash_oid);

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        assert_eq!(
            report["checkpoint_store"]["legacy_v1_checkpoints"],
            json!(0),
            "a missing manifest blob must never classify as legacy-v1: {report}"
        );
        let found = findings(&report);
        assert_eq!(found.len(), 1, "one finding expected: {report}");
        assert_eq!(found[0]["inconsistency_type"], json!("missing_objects"));
        assert_eq!(found[0]["manual_required"], json!(true));
        assert_eq!(found[0]["repaired"], json!(false));
        let detail = found[0]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("manifest.json") && detail.contains(&manifest_oid),
            "detail must name the missing manifest: {detail}"
        );
        assert!(
            detail.contains("content_hash.txt") && detail.contains(&hash_oid),
            "a missing manifest must not hide other missing sidecars: {detail}"
        );
        assert_eq!(repo.checkpoint_rows().await, vec![original.clone()]);
    }
}

/// E5 `[A, A, B]` has three logical positions and only two index rows.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn snapshot_doctor_repairs_shared_transcript_parts_once() {
    let repo = DoctorRepo::init();
    // Construct an E5 tree directly so the fixture works independently of
    // the writer's soft target, including the old 50 MiB layout.
    let seed = seed_doctor_fixture(&repo, true);
    seed_doctor_rows(&repo, &seed).await;
    let row = repo.checkpoint_rows().await.remove(0);
    let first = sidecar_oid(&repo, &row, "transcript/claude_code.jsonl.001");
    let second = sidecar_oid(&repo, &row, "transcript/claude_code.jsonl.002");
    let last = sidecar_oid(&repo, &row, "transcript/claude_code.jsonl.003");
    assert_eq!(first, second);
    assert_ne!(first, last);
    let oids = [first.as_str(), last.as_str()];
    assert!(repo.object_index_rows(&oids).await.is_empty());
    let report = repo.doctor_json(true);
    assert_eq!(findings(&report).len(), 1, "{report}");
    assert_eq!(
        findings(&report)[0]["inconsistency_type"],
        json!("missing_object_index")
    );
    assert_eq!(findings(&report)[0]["repaired"], json!(true));
    let actual = repo.object_index_rows(&oids).await;
    assert_eq!(actual.len(), 2);
    assert!(actual.iter().all(|item| item.1 == "agent_transcript"));
    assert_store_clean(&repo.doctor_json(true));
}

/// DELETE the `object_index` rows of E4 sidecar objects (manifest,
/// lifecycle events, transcript): doctor detects `missing_object_index`
/// and `--repair` re-inserts rows equal to the writer-enqueued baseline —
/// in particular the transcript blob keeps the writer's distinguished
/// `agent_transcript` o_type.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class3_missing_sidecar_object_index_rows_reinserted() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-sidecar-index", TRANSCRIPT);
    let row = repo.checkpoint_rows().await.remove(0);
    let manifest_oid = sidecar_oid(&repo, &row, "manifest.json");
    let events_oid = sidecar_oid(&repo, &row, "events/lifecycle.jsonl");
    let transcript_oid = sidecar_oid(&repo, &row, "transcript/claude_code.jsonl");
    let oids = [
        manifest_oid.as_str(),
        events_oid.as_str(),
        transcript_oid.as_str(),
    ];

    // Writer-enqueued baseline (the CLI drains its index queue on exit).
    let before = repo.object_index_rows(&oids).await;
    assert_eq!(
        before.len(),
        3,
        "expected object_index rows for the sidecar blobs: {before:?}"
    );
    let transcript_row = before
        .iter()
        .find(|(o_id, ..)| *o_id == transcript_oid)
        .expect("transcript object_index row");
    assert_eq!(
        transcript_row.1, "agent_transcript",
        "writer tags the transcript blob as agent_transcript: {before:?}"
    );

    repo.exec_sql(
        "DELETE FROM object_index WHERE o_id IN (?, ?, ?)",
        oids.iter().map(|oid| (*oid).into()).collect(),
    )
    .await;

    // Detection-only names every missing sidecar OID.
    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(
        found[0]["inconsistency_type"],
        json!("missing_object_index")
    );
    assert_eq!(found[0]["checkpoint_id"], json!(row.checkpoint_id));
    let detail = found[0]["detail"].as_str().unwrap_or_default();
    for oid in &oids {
        assert!(detail.contains(*oid), "detail must list {oid}: {detail}");
    }

    // Repair restores the exact writer baseline (o_id/o_type/o_size/repo_id).
    let report = repo.doctor_json(true);
    assert_eq!(findings(&report)[0]["repaired"], json!(true));
    let mut after = repo.object_index_rows(&oids).await;
    after.sort();
    let mut expected = before.clone();
    expected.sort();
    assert_eq!(
        after, expected,
        "repaired sidecar rows must match the writer-enqueued baseline"
    );

    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
    assert_eq!(
        repo.object_index_rows(&oids).await.len(),
        3,
        "second repair run must not duplicate rows"
    );
}

// ---------------------------------------------------------------------------
// Legacy-v1 — exempt from all classes, byte-identical across --repair
// ---------------------------------------------------------------------------

/// Everything seeded for the v1 fixture checkpoint: object OIDs (for the
/// byte-identity check) plus its catalog row.
#[cfg(feature = "storage-sqlite")]
struct DoctorSeed {
    checkpoint_id: String,
    object_oids: Vec<String>,
}

/// Seed the committed v1-layout fixture
/// (`tests/fixtures/agent_checkpoints/v1_claude_code`) into `repo` as a
/// real root commit on `refs/libra/traces`: byte-identical blobs (OIDs
/// re-verified against the fixture README pins), reconstructed v1 trees
/// (`metadata.json` + `transcript/claude_code`, NO manifest.json), a
/// traces commit with `Libra-*` trailers, the `reference` row, and the
/// `agent_session` / `agent_checkpoint` rows the v1 writer would have
/// written. Deliberately does NOT seed `object_index` rows — legacy-v1
/// checkpoints are exempt from class 3 too. With `shared_parts`, replace
/// the v1 transcript tree with an E5 fixture that needs class 3 repair.
#[cfg(feature = "storage-sqlite")]
fn seed_doctor_fixture(repo: &DoctorRepo, shared_parts: bool) -> DoctorSeed {
    let libra_dir = repo.repo.join(".libra");
    let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/agent_checkpoints/v1_claude_code/85/ae75d2-4c53-465a-b890-a9f861a50cc7",
    );
    let checkpoint_id = "85ae75d2-4c53-465a-b890-a9f861a50cc7".to_string();
    let session_id = "claude__fixture-v1-claude";

    let metadata_bytes =
        std::fs::read(fixture_root.join("metadata.json")).expect("fixture metadata");
    let transcript_bytes =
        std::fs::read(fixture_root.join("transcript/claude_code")).expect("fixture transcript");

    let write_blob = |bytes: &[u8]| -> ObjectHash {
        libra::utils::object::write_git_object(&libra_dir, "blob", bytes)
            .expect("write fixture blob")
    };
    let metadata_oid = write_blob(&metadata_bytes);
    assert_eq!(
        metadata_oid.to_string(),
        "b0265e8c5249c53dc588913554cdebdb82b984ec",
        "fixture metadata.json must rehash to the README-pinned OID"
    );
    let transcript_oid = write_blob(&transcript_bytes);
    assert_eq!(
        transcript_oid.to_string(),
        "2c43a69258d78142464f074e4c050bd9c7f0325f",
        "fixture transcript must rehash to the README-pinned OID"
    );

    let write_tree = |items: Vec<TreeItem>| -> ObjectHash {
        let tree = Tree::from_tree_items(items).expect("build tree");
        let data = tree.to_data().expect("serialize tree");
        libra::utils::object::write_git_object(&libra_dir, "tree", &data)
            .expect("write fixture tree")
    };
    let mut inner = vec![TreeItem::new(
        TreeItemMode::Blob,
        metadata_oid,
        "metadata.json".into(),
    )];
    let transcript_tree = if shared_parts {
        let tail = write_blob(b"{}\n");
        let mut parts = Vec::new();
        let mut entries = Vec::new();
        for (index, oid) in [transcript_oid, transcript_oid, tail]
            .into_iter()
            .enumerate()
        {
            let name = format!("claude_code.jsonl.{:03}", index + 1);
            parts.push(
                json!({"path":format!("transcript/{name}"),"oid":oid.to_string(),
                 "byte_len":if oid == tail { 3 } else {transcript_bytes.len()}}),
            );
            entries.push(TreeItem::new(TreeItemMode::Blob, oid, name));
        }
        let manifest = json!({"schema_version":1,"checkpoint_id":checkpoint_id,
            "entries":{"transcript":{"path":"transcript/claude_code.jsonl","byte_len":transcript_bytes.len()*2+3,"chunked":true,"parts":parts}}});
        inner.push(TreeItem::new(
            TreeItemMode::Blob,
            write_blob(&serde_json::to_vec(&manifest).unwrap()),
            "manifest.json".into(),
        ));
        write_tree(entries)
    } else {
        write_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            transcript_oid,
            "claude_code".into(),
        )])
    };
    inner.push(TreeItem::new(
        TreeItemMode::Tree,
        transcript_tree,
        "transcript".into(),
    ));
    let inner_tree = write_tree(inner);
    let prefix_tree = write_tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        inner_tree,
        checkpoint_id[2..].to_string(),
    )]);
    let checkpoint_tree = write_tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        prefix_tree,
        checkpoint_id[..2].to_string(),
    )]);
    let root_tree = write_tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        checkpoint_tree,
        "checkpoint".to_string(),
    )]);

    let message = format!(
        "traces: committed checkpoint {checkpoint_id}\n\n\
         Libra-Session: {session_id}\n\
         Libra-Agent: claude_code\n\
         Libra-Checkpoint-ID: {checkpoint_id}\n\
         Libra-Scope: committed\n"
    );
    let author = Signature::new(
        SignatureType::Author,
        "Libra".to_string(),
        "traces@libra".to_string(),
    );
    let committer = Signature::new(
        SignatureType::Committer,
        "Libra".to_string(),
        "traces@libra".to_string(),
    );
    let commit = Commit::new(author, committer, root_tree, vec![], &message);
    let commit_data = commit.to_data().expect("serialize fixture commit");
    let commit_oid = libra::utils::object::write_git_object(&libra_dir, "commit", &commit_data)
        .expect("write fixture commit");

    DoctorSeed {
        checkpoint_id,
        object_oids: vec![
            metadata_oid.to_string(),
            transcript_oid.to_string(),
            transcript_tree.to_string(),
            inner_tree.to_string(),
            prefix_tree.to_string(),
            checkpoint_tree.to_string(),
            root_tree.to_string(),
            commit_oid.to_string(),
        ],
    }
}

#[cfg(feature = "storage-sqlite")]
async fn seed_doctor_rows(repo: &DoctorRepo, seed: &DoctorSeed) {
    let session_id = "claude__fixture-v1-claude";
    let root_tree = &seed.object_oids[6];
    let commit_oid = &seed.object_oids[7];
    // `libra init` pre-seeds the traces branch row (commit NULL); the
    // unique index on (name, kind) is partial (WHERE remote IS NULL), so
    // update-then-insert instead of ON CONFLICT.
    repo.exec_sql(
        "UPDATE reference SET \"commit\" = ? \
         WHERE name = 'traces' AND kind = 'Branch' AND remote IS NULL",
        vec![commit_oid.clone().into()],
    )
    .await;
    repo.exec_sql(
        "INSERT INTO reference (name, kind, \"commit\") \
         SELECT 'traces', 'Branch', ? \
         WHERE NOT EXISTS (SELECT 1 FROM reference \
                           WHERE name = 'traces' AND kind = 'Branch' AND remote IS NULL)",
        vec![commit_oid.clone().into()],
    )
    .await;
    repo.exec_sql(
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, \
         working_dir, started_at, last_event_at) VALUES (?, 'claude_code', ?, 'stopped', ?, 1, 1)",
        vec![
            session_id.into(),
            "fixture-v1-claude".into(),
            repo.repo.display().to_string().into(),
        ],
    )
    .await;
    repo.exec_sql(
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, \
         tree_oid, metadata_blob_oid, traces_commit, created_at) \
         VALUES (?, ?, 'committed', NULL, ?, ?, ?, 1783206712)",
        vec![
            seed.checkpoint_id.clone().into(),
            session_id.into(),
            root_tree.clone().into(),
            seed.object_oids[0].clone().into(),
            commit_oid.clone().into(),
        ],
    )
    .await;
}

/// The v1 fixture (seeded as a real traces root commit, with a v2
/// checkpoint ingested on top of it) is classified `legacy_v1_checkpoints`,
/// never enters the three classes even though its `object_index` rows are
/// absent, and survives `--repair` byte-identical (objects, catalog row,
/// and ref all unchanged).
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn legacy_v1_fixture_classified_and_never_repaired() {
    let repo = DoctorRepo::init();
    let seed = seed_doctor_fixture(&repo, false);
    seed_doctor_rows(&repo, &seed).await;

    // A real v2 checkpoint on top — the writer splices onto the v1 parent,
    // proving mixed v1/v2 chains classify correctly.
    repo.ingest_checkpoint("sess-v2-on-legacy", TRANSCRIPT);
    let rows = repo.checkpoint_rows().await;
    assert_eq!(rows.len(), 2, "v1 fixture + v2 ingest expected: {rows:?}");
    let v1_row = rows
        .iter()
        .find(|r| r.checkpoint_id == seed.checkpoint_id)
        .expect("v1 row present")
        .clone();

    let object_bytes_before: Vec<Vec<u8>> = seed
        .object_oids
        .iter()
        .map(|oid| repo.loose_object_bytes(oid))
        .collect();

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        assert_eq!(
            report["checkpoint_store"]["legacy_v1_checkpoints"],
            json!(1),
            "v1 fixture must be classified legacy-v1: {report}"
        );
        assert_eq!(
            report["checkpoint_store"]["ref_reachable_checkpoints"],
            json!(2),
            "both checkpoints are ref-reachable: {report}"
        );
        let found = findings(&report);
        assert!(
            found.is_empty(),
            "legacy-v1 must not enter the three classes (and the v2 \
             checkpoint is healthy): {report}"
        );
    }

    // Byte-identity: --repair must not have rewritten anything of the v1
    // checkpoint — objects, catalog row, and its object_index absence.
    for (oid, before) in seed.object_oids.iter().zip(&object_bytes_before) {
        assert_eq!(
            &repo.loose_object_bytes(oid),
            before,
            "fixture object {oid} must be byte-identical after --repair"
        );
    }
    let rows = repo.checkpoint_rows().await;
    let v1_after = rows
        .iter()
        .find(|r| r.checkpoint_id == seed.checkpoint_id)
        .expect("v1 row still present");
    assert_eq!(
        *v1_after, v1_row,
        "the legacy-v1 catalog row must be untouched by --repair"
    );
    let v1_oids: Vec<&str> = seed.object_oids.iter().map(String::as_str).collect();
    assert!(
        repo.object_index_rows(&v1_oids).await.is_empty(),
        "legacy-v1 objects are exempt from class-3 re-enqueue"
    );
}

// ---------------------------------------------------------------------------
// Orphan rule fidelity + gemini hint
// ---------------------------------------------------------------------------

/// A session without any checkpoint is a LEGAL intermediate state (active
/// session before its first Stop/TurnEnd): doctor must not flag it in any
/// category.
#[tokio::test]
async fn session_without_checkpoint_is_never_flagged() {
    let repo = DoctorRepo::init();
    let transcript = repo.write_claude_transcript(TRANSCRIPT);
    let out = repo.hook(
        "claude-code",
        "session-start",
        &repo.envelope("SessionStart", "sess-legal-orphan", &transcript),
    );
    assert!(out.status.success(), "session-start: {}", describe(&out));

    let report = repo.doctor_json(false);
    assert_eq!(report["active_sessions"], json!(1));
    assert_eq!(
        report["orphan_checkpoints"],
        json!(0),
        "session-without-checkpoint must not count as orphan: {report}"
    );
    assert_store_clean(&report);
    assert_eq!(report["gemini_hooks_remnant"], json!(false));
}

/// Replicate the exact settings shape `libra agent enable gemini` used to
/// write (`hooksConfig.enabled` + the seven Libra-managed hook entries
/// pointing at the current binary), so `hooks_are_installed()` reports
/// remnants.
#[cfg(feature = "storage-sqlite")]
fn write_gemini_remnant_settings(repo: &DoctorRepo) {
    let binary =
        std::fs::canonicalize(env!("CARGO_BIN_EXE_libra")).expect("canonicalize libra binary path");
    let binary = binary.display();
    let entry = |matcher: Option<&str>, name: &str, subcommand: &str| -> Value {
        let mut obj = json!({
            "hooks": [{
                "name": name,
                "type": "command",
                "command": format!("{binary} hooks gemini {subcommand}"),
            }],
        });
        if let Some(matcher) = matcher {
            obj["matcher"] = json!(matcher);
        }
        json!([obj])
    };
    let settings = json!({
        "hooksConfig": { "enabled": true },
        "hooks": {
            "SessionStart": entry(None, "libra-session-start", "session-start"),
            "BeforeAgent": entry(None, "libra-before-agent", "prompt"),
            "AfterTool": entry(Some("*"), "libra-after-tool", "tool-use"),
            "AfterAgent": entry(None, "libra-after-agent", "stop"),
            "SessionEnd": entry(None, "libra-session-end", "session-end"),
            "BeforeModel": entry(None, "libra-before-model", "model-update"),
            "PreCompress": entry(None, "libra-pre-compress", "compaction"),
        },
    });
    let gemini_dir = repo.repo.join(".gemini");
    std::fs::create_dir_all(&gemini_dir).expect("create .gemini dir");
    std::fs::write(
        gemini_dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).expect("serialize gemini settings"),
    )
    .expect("write gemini settings remnant");
}

/// Leftover gemini hook configuration triggers the uninstall-channel hint
/// (`libra agent remove gemini`); existing gemini `agent_session` rows are
/// legal read-only data and produce no findings.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn gemini_remnant_hint_and_readonly_rows() {
    let repo = DoctorRepo::init();
    write_gemini_remnant_settings(&repo);
    // Legal read-only capture data from the gemini era.
    repo.exec_sql(
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, \
         working_dir, started_at, last_event_at) VALUES (?, 'gemini', ?, 'stopped', ?, 1, 1)",
        vec![
            "gemini__legacy-1".into(),
            "legacy-1".into(),
            repo.repo.display().to_string().into(),
        ],
    )
    .await;

    let report = repo.doctor_json(false);
    assert_eq!(
        report["gemini_hooks_remnant"],
        json!(true),
        "remnant gemini hooks must be surfaced: {report}"
    );
    let gemini_hook = report["provider_hooks"]
        .as_array()
        .expect("provider_hooks array")
        .iter()
        .find(|ph| ph["name"] == json!("gemini"))
        .expect("gemini provider row")
        .clone();
    assert_eq!(gemini_hook["installed"], json!(true));
    assert_store_clean(&report);
    assert_eq!(
        report["orphan_checkpoints"],
        json!(0),
        "gemini rows are legal read-only data: {report}"
    );

    // Human output carries the actionable uninstall hint.
    let out = repo.run(&["agent", "doctor"], None);
    assert!(out.status.success(), "doctor: {}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("libra agent remove gemini"),
        "human output must hint the gemini uninstall channel:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// Span coverage — agent.doctor.repair (agent.md §6)
// ---------------------------------------------------------------------------

/// `--repair` emits one `agent.doctor.repair` span per repair attempt with
/// the §6 required fields; detection-only runs emit none; transcript
/// content never reaches the sink. Asserted through the CLI's own tracing
/// stack via `LIBRA_LOG` + `LIBRA_LOG_FILE` (span fields render as the
/// event's span scope), so no in-process fake sink is needed.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn repair_span_carries_required_fields_without_transcript() {
    let repo = DoctorRepo::init();
    let marker = "SPAN-FORBIDDEN-TRANSCRIPT-MARKER-42x9";
    let transcript = format!(
        "{{\"type\":\"user\",\"text\":\"{marker}\"}}\n{{\"type\":\"assistant\",\"text\":\"done\"}}\n"
    );
    repo.ingest_checkpoint("sess-span", &transcript);
    let original = repo.checkpoint_rows().await.remove(0);
    repo.exec_sql(
        "DELETE FROM agent_checkpoint WHERE checkpoint_id = ?",
        vec![original.checkpoint_id.clone().into()],
    )
    .await;

    // Detection-only: no repair attempted → no repair span.
    let detect_log = repo.repo.join("doctor-detect.log");
    let out = repo.run_env(
        &["agent", "doctor", "--json"],
        None,
        &[
            ("LIBRA_LOG", "libra=info"),
            ("LIBRA_LOG_FILE", &detect_log.display().to_string()),
        ],
    );
    assert!(out.status.success(), "doctor: {}", describe(&out));
    let detect_captured = std::fs::read_to_string(&detect_log).unwrap_or_default();
    assert!(
        !detect_captured.contains("agent.doctor.repair"),
        "detection-only must not emit repair spans:\n{detect_captured}"
    );

    // Repair: span present with required fields, transcript body absent.
    let repair_log = repo.repo.join("doctor-repair.log");
    let out = repo.run_env(
        &["agent", "doctor", "--repair", "--json"],
        None,
        &[
            ("LIBRA_LOG", "libra=info"),
            ("LIBRA_LOG_FILE", &repair_log.display().to_string()),
        ],
    );
    assert!(out.status.success(), "doctor --repair: {}", describe(&out));
    let captured = std::fs::read_to_string(&repair_log).expect("read doctor span log");
    assert!(
        captured.contains("agent.doctor.repair"),
        "repair span missing:\n{captured}"
    );
    for field in [
        "inconsistency_type=missing_catalog_row",
        "repaired=true",
        "manual_required=false",
    ] {
        assert!(
            captured.contains(field),
            "repair span missing `{field}`:\n{captured}"
        );
    }
    assert!(
        !captured.contains(marker),
        "transcript content must never reach the span sink:\n{captured}"
    );

    // The repair itself worked (row equality on key fields).
    assert_eq!(repo.checkpoint_rows().await, vec![original]);
}

/// Class 3 also repairs rows that EXIST but drifted from the writer's
/// semantics (codex A5 review R5): a transcript blob mis-indexed as a
/// generic `blob` (or with a wrong `o_size`) breaks cloud-sync
/// classification exactly like a missing row. Doctor detects the drift after
/// bounded streaming validation of the descriptor-pinned object (it never
/// trusts a manifest `byte_len` or retains transcript bytes) and `--repair`
/// UPDATEs the row in place back to the writer baseline.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class3_drifted_object_index_row_updated_in_place() {
    let repo = DoctorRepo::init();
    repo.ingest_checkpoint("sess-drift-index", TRANSCRIPT);
    let row = repo.checkpoint_rows().await.remove(0);
    let transcript_oid = sidecar_oid(&repo, &row, "transcript/claude_code.jsonl");
    let oids = [transcript_oid.as_str()];

    let before = repo.object_index_rows(&oids).await;
    assert_eq!(before.len(), 1, "baseline transcript row: {before:?}");
    assert_eq!(before[0].1, "agent_transcript");

    // Drift the row: wrong o_type/size and an already-synced flag that must
    // be reset when repair changes the cloud-visible classification.
    repo.exec_sql(
        "UPDATE object_index SET o_type = 'blob', o_size = 1, is_synced = 1 WHERE o_id = ?",
        vec![transcript_oid.clone().into()],
    )
    .await;

    // Detection reports the drift, naming the old shape.
    let report = repo.doctor_json(false);
    let found = findings(&report);
    assert_eq!(found.len(), 1, "one finding expected: {report}");
    assert_eq!(
        found[0]["inconsistency_type"],
        json!("missing_object_index")
    );
    let detail = found[0]["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("drifted") && detail.contains("was blob/1"),
        "detail must describe the drift: {detail}"
    );

    // Repair restores the writer baseline in place; second runs clean.
    let report = repo.doctor_json(true);
    assert_eq!(findings(&report)[0]["repaired"], json!(true));
    assert_eq!(
        repo.object_index_rows(&oids).await,
        before,
        "drifted row must be updated back to the writer baseline"
    );
    let synced: i64 = repo
        .db()
        .await
        .query_one_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT is_synced FROM object_index WHERE o_id = ?",
            [transcript_oid.clone().into()],
        ))
        .await
        .expect("read repaired sync flag")
        .expect("repaired row exists")
        .try_get_by("is_synced")
        .expect("decode repaired sync flag");
    assert_eq!(
        synced, 0,
        "repaired row must be offered to cloud sync again"
    );
    assert_store_clean(&repo.doctor_json(false));
    assert_store_clean(&repo.doctor_json(true));
}

// ---------------------------------------------------------------------------
// A0-02 — subagent-scope crash-window-B repair parity
// ---------------------------------------------------------------------------

#[cfg(feature = "storage-sqlite")]
async fn subagent_parent_link(repo: &DoctorRepo, checkpoint_id: &str) -> Option<String> {
    let conn = repo.catalog_db().await;
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT parent_checkpoint_id FROM agent_checkpoint WHERE checkpoint_id = ?",
            vec![checkpoint_id.into()],
        ))
        .await
        .expect("query parent_checkpoint_id")
        .expect("subagent row present");
    row.try_get_by::<Option<String>, _>("parent_checkpoint_id")
        .unwrap()
}

/// A subagent-scope orphan (traces commit present, catalog row deleted) is
/// auto-repaired by `doctor --repair`, which rebuilds a first-class
/// `scope='subagent'` row — including its `parent_checkpoint_id` linkage —
/// from the commit's metadata.json, at parity with the committed class-2 path.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn class2_missing_subagent_catalog_row_repaired() {
    let repo = DoctorRepo::init();

    // User commit so the checkpoint's parent_commit is Some(head).
    std::fs::write(repo.repo.join("seed.txt"), "seed\n").expect("write seed file");
    assert!(repo.run(&["add", "seed.txt"], None).status.success());
    assert!(repo.run(&["commit", "-m", "seed"], None).status.success());

    let transcript = repo.write_claude_transcript(TRANSCRIPT);
    let session = "sess-subagent-doctor";
    // codex owns the session; Stop writes a committed parent…
    assert!(
        repo.hook(
            "codex",
            "session-start",
            &repo.envelope("SessionStart", session, &transcript),
        )
        .status
        .success(),
        "codex session-start"
    );
    assert!(
        repo.hook(
            "codex",
            "stop",
            &repo.envelope("Stop", session, &transcript)
        )
        .status
        .success(),
        "codex stop"
    );
    // …and a SubagentStop boundary materialises the subagent checkpoint.
    let out = repo.hook(
        "codex",
        "subagent-end",
        &repo.envelope("SubagentStop", session, &transcript),
    );
    assert!(out.status.success(), "subagent-end: {}", describe(&out));

    let rows = repo.checkpoint_rows().await;
    let subagent = rows
        .iter()
        .find(|r| r.scope == "subagent")
        .cloned()
        .expect("a scope='subagent' checkpoint row");
    let parent_link_before = subagent_parent_link(&repo, &subagent.checkpoint_id).await;
    assert!(
        parent_link_before.is_some(),
        "subagent checkpoint must link back to the committed parent"
    );

    // Fabricate window B for the subagent row.
    repo.exec_sql(
        "DELETE FROM agent_checkpoint WHERE checkpoint_id = ?",
        vec![subagent.checkpoint_id.clone().into()],
    )
    .await;

    // Detection-only: reported, not repaired.
    let report = repo.doctor_json(false);
    assert!(
        findings(&report)
            .iter()
            .any(|f| f["checkpoint_id"] == json!(subagent.checkpoint_id)
                && f["inconsistency_type"] == json!("missing_catalog_row")
                && f["repaired"] == json!(false)),
        "subagent window B must be detected without repair: {report}"
    );

    // Repair: a scope='subagent' row comes back with its linkage intact.
    let report = repo.doctor_json(true);
    assert!(
        findings(&report)
            .iter()
            .any(|f| f["checkpoint_id"] == json!(subagent.checkpoint_id)
                && f["repaired"] == json!(true)),
        "subagent row must be auto-repaired: {report}"
    );
    let rows = repo.checkpoint_rows().await;
    let repaired = rows
        .iter()
        .find(|r| r.checkpoint_id == subagent.checkpoint_id)
        .expect("subagent row reinserted");
    assert_eq!(
        repaired.scope, "subagent",
        "repaired row must keep scope='subagent'"
    );
    assert_eq!(
        subagent_parent_link(&repo, &subagent.checkpoint_id).await,
        parent_link_before,
        "parent_checkpoint_id linkage must survive the repair"
    );

    // Idempotent.
    assert_store_clean(&repo.doctor_json(true));
}

// ---------------------------------------------------------------------------
// A0-02 — subagent checkpoint sidecar must not leak the transcript path
// ---------------------------------------------------------------------------

/// Resolve the OID of a named entry among parsed `(mode, name, oid)` tree rows.
#[cfg(feature = "storage-sqlite")]
fn subagent_entry_oid(entries: &[(String, String, String)], name: &str) -> String {
    entries
        .iter()
        .find(|(_, n, _)| n == name)
        .map(|(_, _, oid)| oid.clone())
        .unwrap_or_else(|| panic!("tree entry '{name}' missing"))
}

/// A0-02 (Codex re-review): a `SubagentStop` whose envelope carries a
/// transcript path must NOT persist that local path in the subagent
/// checkpoint's syncable `events/lifecycle.jsonl` blob — the writer clears
/// `session_ref` on the sidecar event before serialization.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn subagent_checkpoint_sidecar_omits_transcript_path() {
    let repo = DoctorRepo::init();
    let transcript = repo.write_claude_transcript(TRANSCRIPT);
    let transcript_str = transcript.to_string_lossy().to_string();
    let session = "sess-subagent-sidecar";

    assert!(
        repo.hook(
            "codex",
            "session-start",
            &repo.envelope("SessionStart", session, &transcript),
        )
        .status
        .success(),
        "codex session-start"
    );
    let out = repo.hook(
        "codex",
        "subagent-end",
        &repo.envelope("SubagentStop", session, &transcript),
    );
    assert!(out.status.success(), "subagent-end: {}", describe(&out));

    let subagent = repo
        .checkpoint_rows()
        .await
        .into_iter()
        .find(|r| r.scope == "subagent")
        .expect("a scope='subagent' checkpoint row");

    // Walk root → checkpoint/<id[:2]>/<id[2:]> → events → lifecycle.jsonl.
    let id = &subagent.checkpoint_id;
    let root = tree_entries(&repo, &subagent.tree_oid);
    let checkpoint = tree_entries(&repo, &subagent_entry_oid(&root, "checkpoint"));
    let prefix = tree_entries(&repo, &subagent_entry_oid(&checkpoint, &id[..2]));
    let inner = tree_entries(&repo, &subagent_entry_oid(&prefix, &id[2..]));
    let events = tree_entries(&repo, &subagent_entry_oid(&inner, "events"));
    let blob_oid = subagent_entry_oid(&events, "lifecycle.jsonl");
    let (blob_type, blob) = read_loose(&repo, &blob_oid);
    assert_eq!(blob_type, "blob");
    let content = String::from_utf8_lossy(&blob);

    assert!(
        !content.contains(&transcript_str),
        "events/lifecycle.jsonl must not leak the transcript path '{transcript_str}':\n{content}"
    );
    assert!(
        !content.contains("session_ref"),
        "the subagent sidecar event must not carry session_ref:\n{content}"
    );
}

/// A0-03: a checkpoint operation on an inconsistent store (a catalog row whose
/// `parent_commit` points at an object missing from the store) fails closed
/// with the stable `LBR-AGENT-009` (`AgentCheckpointStoreInconsistent`) code,
/// not a bare fatal.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn checkpoint_store_inconsistent_emits_lbr_agent_009() {
    let repo = DoctorRepo::init();

    // A user commit so the checkpoint records a real parent_commit.
    std::fs::write(repo.repo.join("seed.txt"), "seed\n").expect("write seed file");
    assert!(repo.run(&["add", "seed.txt"], None).status.success());
    assert!(repo.run(&["commit", "-m", "seed"], None).status.success());

    repo.ingest_checkpoint("sess-inconsistent", TRANSCRIPT);
    let cp = repo.checkpoint_rows().await.remove(0);

    // Corrupt the catalog: point parent_commit at a non-existent object.
    let bogus = "b".repeat(40);
    repo.exec_sql(
        "UPDATE agent_checkpoint SET parent_commit = ? WHERE checkpoint_id = ?",
        vec![bogus.into(), cp.checkpoint_id.clone().into()],
    )
    .await;

    let out = repo.run(
        &[
            "agent",
            "checkpoint",
            "rewind",
            &cp.checkpoint_id,
            "--dry-run",
        ],
        None,
    );
    assert!(
        !out.status.success(),
        "rewind on a corrupted store must fail: {}",
        describe(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-AGENT-009"),
        "an inconsistent store must carry LBR-AGENT-009: {stderr}"
    );
}

/// A0-03 (Codex re-review): a rewind whose parent tree's ROOT is present but a
/// nested subtree object is missing must fail closed with `LBR-AGENT-009`, not
/// panic through `Tree::load`. Regression for the recursive tree-walk path.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn checkpoint_store_missing_nested_tree_emits_lbr_agent_009() {
    let repo = DoctorRepo::init();

    // A commit whose tree contains a subdirectory (a nested subtree object).
    std::fs::create_dir_all(repo.repo.join("nested")).expect("mkdir nested");
    std::fs::write(repo.repo.join("nested").join("f.txt"), "x\n").expect("write nested file");
    assert!(repo.run(&["add", "nested/f.txt"], None).status.success());
    assert!(repo.run(&["commit", "-m", "nested"], None).status.success());

    repo.ingest_checkpoint("sess-nested", TRANSCRIPT);
    let cp = repo.checkpoint_rows().await.remove(0);
    let parent_commit = cp
        .parent_commit
        .clone()
        .expect("checkpoint records a parent_commit");

    // Resolve the root tree from the commit object, find the "nested" subtree,
    // and delete that object — leaving the root tree readable.
    let (_, commit_body) = read_loose(&repo, &parent_commit);
    let commit_text = String::from_utf8_lossy(&commit_body);
    let root_tree = commit_text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("tree "))
        .expect("commit starts with a tree line")
        .trim()
        .to_string();
    let subtree_oid = subagent_entry_oid(&tree_entries(&repo, &root_tree), "nested");
    let obj = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&subtree_oid[..2])
        .join(&subtree_oid[2..]);
    std::fs::remove_file(&obj).expect("delete nested subtree object");

    let out = repo.run(
        &[
            "agent",
            "checkpoint",
            "rewind",
            &cp.checkpoint_id,
            "--dry-run",
        ],
        None,
    );
    assert!(
        !out.status.success(),
        "rewind with a missing nested tree must fail: {}",
        describe(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-AGENT-009"),
        "a missing nested tree must carry LBR-AGENT-009: {stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "rewind must not panic on a missing subtree: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// A0-06 — findings-object repair (review/investigate objectized findings)
// ---------------------------------------------------------------------------

/// Kills and reaps a helper process on drop, including on an assertion
/// unwind — a leaked holder would keep an exclusive lock (and a 600-second
/// sleep) alive for every later test in the process.
#[cfg(feature = "storage-sqlite")]
struct ChildGuard(std::process::Child);

#[cfg(feature = "storage-sqlite")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// §C.4.3 writer-vs-deleter: `agent doctor --repair` REPUBLISHES a findings
/// blob, so it must hold the repository maintenance lock across the rewrite
/// and the `object_index` insert.
///
/// `agent` is excluded from the command-level shared hold (its runs are
/// long), so this seam is where the exclusion happens for the repair path.
/// The test drives it from the outside: a second PROCESS holds the lock
/// exclusively, and the repair must not get through the publication while
/// that hold lasts.
///
/// The synchronisation is a PROOF, not a sleep: `doctor` writes its marker
/// only after observing that a shared acquisition would block, so the marker
/// existing IS the evidence that it waited. On a loaded machine a sleep would
/// prove nothing — a descheduled process looks exactly like a blocked one —
/// and removing the acquisition would make the marker never appear.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn findings_object_repair_waits_for_the_maintenance_lock() {
    use std::io::{BufRead, BufReader};

    use libra::internal::ai::review::{
        ReviewRunStore, ReviewTerminalState, store::RedactionReportSummary,
    };

    let repo = DoctorRepo::init();
    let store = ReviewRunStore::new(repo.repo.join(".libra").join("sessions"));
    store
        .create_run("lock-run", &["codex".to_string()], "sha", "HEAD~1..HEAD")
        .expect("create run");
    store
        .write_findings("lock-run", "review finding body line\n")
        .expect("write findings");
    store
        .finalize_run(
            "lock-run",
            ReviewTerminalState::Success,
            &[],
            RedactionReportSummary::default(),
        )
        .expect("finalize objectizes findings");
    let findings_oid = store
        .load_manifest("lock-run")
        .expect("load manifest")
        .expect("manifest")
        .findings_oid
        .expect("findings_oid");
    let obj_path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&findings_oid[..2])
        .join(&findings_oid[2..]);
    std::fs::remove_file(&obj_path).expect("delete findings object");

    // A deletion phase, in another process, holding the lock exclusively.
    let lock_path = repo.repo.join(".libra").join("maintenance.lock");
    let script = format!(
        "import fcntl, sys, time\n\
         f = open({path:?}, 'a+')\n\
         fcntl.flock(f, fcntl.LOCK_EX)\n\
         sys.stdout.write('locked\\n')\n\
         sys.stdout.flush()\n\
         time.sleep(600)\n",
        path = lock_path.to_string_lossy().to_string()
    );
    let mut deleter = ChildGuard(
        std::process::Command::new("python3")
            .args(["-c", &script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the deleter holding the lock"),
    );
    let mut ready = String::new();
    BufReader::new(deleter.0.stdout.take().expect("stdout"))
        .read_line(&mut ready)
        .expect("deleter ready");
    assert_eq!(ready.trim(), "locked");

    // The repair must reach its lock attempt and then WAIT there.
    let barrier = repo.repo.join(".libra").join("publication-barrier");
    let mut repair = ChildGuard(
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .env("HOME", &repo.home)
            .args(["agent", "doctor", "--repair", "--json"])
            .current_dir(&repo.repo)
            .env("LIBRA_TEST", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn doctor --repair"),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !barrier.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "doctor never reached the publication barrier"
        );
        assert!(
            repair.0.try_wait().expect("poll").is_none(),
            "doctor exited before reaching the publication"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // The marker is written only AFTER the repair observed that a shared
    // acquisition would block, so its existence already proves the wait —
    // there is no sleep here to be wrong about.
    assert!(
        repair.0.try_wait().expect("poll").is_none(),
        "the repair must wait for the deletion phase to finish, not republish underneath it"
    );
    assert!(
        !obj_path.exists(),
        "and it must not have rewritten the blob while the deleter holds the lock"
    );

    // Released: the repair completes and the blob is back.
    drop(deleter);
    let status = repair
        .0
        .wait()
        .expect("repair finishes once the lock is free");
    assert!(status.success(), "doctor --repair failed after the wait");
    assert!(
        obj_path.exists(),
        "the findings object must be restored once the lock is released"
    );
}

/// The contention marker is created NO-FOLLOW.
///
/// The marker path is fixed and inside `.libra`, but a planted symlink there
/// would redirect a following write anywhere the process can reach. `O_EXCL`
/// refuses a symlink outright; this pins that, because a regression to
/// `fs::write` would follow it and the contention test alone would not
/// notice.
#[cfg(feature = "storage-sqlite")]
#[cfg(unix)]
#[tokio::test]
async fn the_contention_marker_never_follows_a_planted_symlink() {
    use std::io::{BufRead, BufReader};

    use libra::internal::ai::review::{
        ReviewRunStore, ReviewTerminalState, store::RedactionReportSummary,
    };

    let repo = DoctorRepo::init();
    let store = ReviewRunStore::new(repo.repo.join(".libra").join("sessions"));
    store
        .create_run("symlink-run", &["codex".to_string()], "sha", "HEAD~1..HEAD")
        .expect("create run");
    store
        .write_findings("symlink-run", "review finding body line\n")
        .expect("write findings");
    store
        .finalize_run(
            "symlink-run",
            ReviewTerminalState::Success,
            &[],
            RedactionReportSummary::default(),
        )
        .expect("finalize");
    let findings_oid = store
        .load_manifest("symlink-run")
        .expect("load")
        .expect("manifest")
        .findings_oid
        .expect("findings_oid");
    let obj_path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&findings_oid[..2])
        .join(&findings_oid[2..]);
    std::fs::remove_file(&obj_path).expect("delete findings object");

    // A sentinel OUTSIDE the repository, and a symlink at the marker path
    // pointing at it.
    let outside = tempfile::tempdir().expect("outside");
    let sentinel = outside.path().join("sentinel");
    std::fs::write(&sentinel, b"untouched").expect("write sentinel");
    let marker = repo.repo.join(".libra").join("publication-barrier");
    std::os::unix::fs::symlink(&sentinel, &marker).expect("plant the symlink");

    // Force contention so the marker path is exercised.
    let lock_path = repo.repo.join(".libra").join("maintenance.lock");
    let script = format!(
        "import fcntl, sys, time\n\
         f = open({path:?}, 'a+')\n\
         fcntl.flock(f, fcntl.LOCK_EX)\n\
         sys.stdout.write('locked\\n')\n\
         sys.stdout.flush()\n\
         time.sleep(600)\n",
        path = lock_path.to_string_lossy().to_string()
    );
    let mut deleter = ChildGuard(
        std::process::Command::new("python3")
            .args(["-c", &script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the deleter"),
    );
    let mut ready = String::new();
    BufReader::new(deleter.0.stdout.take().expect("stdout"))
        .read_line(&mut ready)
        .expect("deleter ready");
    assert_eq!(ready.trim(), "locked");

    let mut repair = ChildGuard(
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .env("HOME", &repo.home)
            .args(["agent", "doctor", "--repair", "--json"])
            .current_dir(&repo.repo)
            .env("LIBRA_TEST", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn doctor --repair"),
    );
    // Wait for PROOF that the contention branch ran — the `.attempted`
    // signal, which is written on the same path as the marker attempt and
    // has no symlink planted on it. Without this the sentinel could be
    // untouched merely because the child had not got there yet.
    let attempted = repo
        .repo
        .join(".libra")
        .join("publication-barrier.attempted");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !attempted.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "doctor never reached the contention branch"
        );
        assert!(
            repair.0.try_wait().expect("poll").is_none(),
            "doctor exited before reaching the contention branch"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::read(&sentinel).expect("sentinel readable"),
        b"untouched",
        "the marker must never be written through a symlink"
    );
    assert!(
        marker.symlink_metadata().expect("marker path").is_symlink(),
        "the planted symlink itself must be left alone"
    );
    drop(deleter);
    let _ = repair.0.wait();
}

/// A0-06: a review run's objectized findings blob that goes missing while
/// `findings.md` remains is detected as `missing_findings_object` and
/// auto-repaired by `doctor --repair` (content-addressed rewrite from
/// findings.md), idempotently.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn findings_object_repair() {
    use libra::internal::ai::review::{
        ReviewRunStore, ReviewTerminalState, store::RedactionReportSummary,
    };

    let repo = DoctorRepo::init();
    let store = ReviewRunStore::new(repo.repo.join(".libra").join("sessions"));
    store
        .create_run(
            "findings-run",
            &["codex".to_string()],
            "sha",
            "HEAD~1..HEAD",
        )
        .expect("create run");
    store
        .write_findings("findings-run", "review finding body line\n")
        .expect("write findings");
    store
        .finalize_run(
            "findings-run",
            ReviewTerminalState::Success,
            &[],
            RedactionReportSummary::default(),
        )
        .expect("finalize objectizes findings");

    let manifest = store
        .load_manifest("findings-run")
        .expect("load manifest")
        .expect("manifest");
    let findings_oid = manifest
        .findings_oid
        .expect("A0-06 populated findings_oid at finalize");
    let obj_path = repo
        .repo
        .join(".libra")
        .join("objects")
        .join(&findings_oid[..2])
        .join(&findings_oid[2..]);
    assert!(
        obj_path.exists(),
        "findings object must be written at finalize"
    );

    // Fabricate the missing-object case (findings.md stays on disk).
    std::fs::remove_file(&obj_path).expect("delete findings object");

    // Detection-only: reported, auto-repairable, not yet repaired.
    let report = repo.doctor_json(false);
    let found = report["findings_store"]["findings"]
        .as_array()
        .expect("findings_store.findings array");
    assert!(
        found
            .iter()
            .any(|f| f["inconsistency_type"] == "missing_findings_object"
                && f["run_id"] == "findings-run"
                && f["repaired"] == false
                && f["manual_required"] == false),
        "missing findings object must be detected auto-repairable: {report}"
    );
    assert!(
        !obj_path.exists(),
        "detection-only must not rewrite the object"
    );

    // Repair: object rewritten from findings.md.
    let report = repo.doctor_json(true);
    assert!(
        report["findings_store"]["repaired"].as_u64().unwrap_or(0) >= 1,
        "--repair must rewrite the findings object: {report}"
    );
    assert!(
        obj_path.exists(),
        "the findings object must be restored by --repair"
    );

    // Idempotent: a second run finds no missing_findings_object.
    let report = repo.doctor_json(true);
    assert!(
        report["findings_store"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["inconsistency_type"] != "missing_findings_object"),
        "second repair run must be clean: {report}"
    );
}

/// A future run format must never authorize findings repair. Both supported
/// generations retain the same object repair behavior once the format is known.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn findings_repair_gates_unknown_manifest_schema_and_supports_v1_v2() {
    use libra::internal::ai::review::{
        ReviewRunStore, ReviewTerminalState, store::RedactionReportSummary,
    };

    let repo = DoctorRepo::init();
    let store = ReviewRunStore::new(repo.repo.join(".libra/sessions"));
    let run_id = "schema-gated-findings-run";
    store
        .create_run(run_id, &["codex".to_string()], "sha", "HEAD~1..HEAD")
        .expect("create run");
    store
        .write_findings(
            run_id,
            "findings whose manifest version authorizes repair\n",
        )
        .expect("write findings");
    store
        .finalize_run(
            run_id,
            ReviewTerminalState::Success,
            &[],
            RedactionReportSummary::default(),
        )
        .expect("finalize findings");
    let manifest_path = repo
        .repo
        .join(".libra/sessions/agent-runs")
        .join(run_id)
        .join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("read manifest"))
            .expect("parse manifest");
    let oid = manifest["findings_oid"]
        .as_str()
        .expect("findings oid")
        .to_string();
    let object_path = repo
        .repo
        .join(".libra/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    std::fs::remove_file(&object_path).expect("remove findings object");
    manifest["schema_version"] = serde_json::json!(99);
    let unsupported = serde_json::to_vec(&manifest).expect("encode unsupported manifest");
    std::fs::write(&manifest_path, &unsupported).expect("write unsupported manifest");

    let report = repo.doctor_json(true);
    assert!(
        report["findings_store"]["findings"]
            .as_array()
            .expect("findings array")
            .iter()
            .any(|finding| {
                finding["run_id"] == run_id
                    && finding["inconsistency_type"] == "invalid_run_manifest"
                    && finding["manual_required"] == true
                    && finding["repaired"] == false
            }),
        "unknown schema must be reported without repair: {report}"
    );
    assert!(
        !object_path.exists(),
        "unknown schema must not authorize object writes"
    );
    assert_eq!(
        std::fs::read(&manifest_path).expect("manifest remains"),
        unsupported
    );

    for schema_version in [1, 2] {
        manifest["schema_version"] = serde_json::json!(schema_version);
        std::fs::write(
            &manifest_path,
            serde_json::to_vec(&manifest).expect("encode known manifest"),
        )
        .expect("write known manifest");
        let report = repo.doctor_json(true);
        assert!(
            object_path.exists(),
            "schema {schema_version} must retain findings repair: {report}"
        );
        if schema_version == 1 {
            std::fs::remove_file(&object_path).expect("remove object for the v2 repair check");
        }
    }
}

/// Managed task artifacts without verified ownership are reported, including
/// incomplete creation intents. Doctor never turns this diagnosis into deletion.
#[test]
fn managed_task_workspace_doctor_reports_orphans_without_removing_files() {
    use libra::internal::ai::{
        review::ReviewRunStore,
        workspace_isolation::{TaskWorkspaceKind, create_task_workspace},
    };

    let repo = DoctorRepo::init();
    let common = repo
        .repo
        .join(".libra")
        .canonicalize()
        .expect("canonical storage");
    let store = ReviewRunStore::new(common.join("sessions"));
    let owned_run = uuid::Uuid::new_v4();
    store
        .create_run(
            &owned_run.to_string(),
            &["codex".to_string()],
            "sha",
            "scope",
        )
        .expect("create owned run");
    let owned_run_dir = common
        .join("sessions/agent-runs")
        .join(owned_run.to_string());
    let owned = create_task_workspace(
        &common,
        &owned_run_dir,
        owned_run,
        TaskWorkspaceKind::Workspace,
    )
    .expect("create owned workspace");
    let owned_sentinel = owned.canonical_path.join("owned.txt");
    std::fs::write(&owned_sentinel, b"owned content remains").expect("write owned sentinel");

    let orphan_run = uuid::Uuid::new_v4();
    let orphan_attempt = uuid::Uuid::new_v4();
    let orphan_root = common
        .join("worktree/tasks")
        .join(orphan_run.to_string())
        .join(orphan_attempt.to_string());
    std::fs::create_dir_all(orphan_root.join("workspace")).expect("create unowned workspace");
    let orphan_sentinel = orphan_root.join("workspace/unowned.txt");
    std::fs::write(&orphan_sentinel, b"unowned content remains").expect("write orphan sentinel");
    let orphan_metadata = common
        .join("sessions/agent-runs")
        .join(orphan_run.to_string());
    let intent_dir = orphan_metadata.join("workspace-intents");
    std::fs::create_dir_all(&intent_dir).expect("create incomplete intent directory");
    let intent_path = intent_dir.join(format!("{orphan_attempt}.intent.json"));
    let unknown_intent = br#"{"layout_version":99}"#;
    std::fs::write(&intent_path, unknown_intent).expect("write unknown intent");
    let private_marker = "PRIVATE_UNRECOGNIZED_TASK_ENTRY";
    std::fs::create_dir_all(common.join("worktree/tasks").join(private_marker))
        .expect("create unrecognized task entry");

    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        let tasks = &report["task_workspaces"];
        assert_eq!(tasks["validated_attempts"], 1, "{report}");
        let findings = tasks["findings"].as_array().expect("task findings");
        assert!(
            findings.iter().any(|finding| {
                finding["inconsistency_type"] == "unverified_task_intent"
                    && finding["run_id"] == orphan_run.to_string()
            }),
            "incomplete intent must be visible: {report}"
        );
        assert!(
            findings.iter().any(|finding| {
                finding["inconsistency_type"] == "unowned_task_workspace"
                    && finding["attempt_id"] == orphan_attempt.to_string()
            }),
            "unowned workspace must be visible: {report}"
        );
        assert!(findings.iter().all(|finding| finding["repaired"] == false));
        assert!(
            !report.to_string().contains(private_marker),
            "unrecognized names must not leak into diagnostics"
        );
        assert_eq!(
            std::fs::read(&owned_sentinel).expect("owned sentinel remains"),
            b"owned content remains"
        );
        assert_eq!(
            std::fs::read(&orphan_sentinel).expect("orphan sentinel remains"),
            b"unowned content remains"
        );
        assert_eq!(
            std::fs::read(&intent_path).expect("intent remains"),
            unknown_intent
        );
    }

    // A still-valid attempt directory is insufficient when its active
    // workspace leaf has disappeared or changed identity.
    let displaced = owned.attempt_root().join("retained-original-workspace");
    std::fs::rename(&owned.canonical_path, &displaced).expect("retain original workspace");
    let assert_damaged_workspace_is_reported = || {
        let report = repo.doctor_json(true);
        assert_eq!(
            report["task_workspaces"]["validated_attempts"], 0,
            "{report}"
        );
        assert!(
            report["task_workspaces"]["findings"]
                .as_array()
                .expect("task findings")
                .iter()
                .any(|finding| {
                    finding["inconsistency_type"] == "unverified_task_workspace"
                        && finding["run_id"] == owned_run.to_string()
                        && finding["attempt_id"] == owned.attempt_id.to_string()
                        && finding["repaired"] == false
                }),
            "active workspace leaf damage must not be reported healthy: {report}"
        );
        assert_eq!(
            std::fs::read(displaced.join("owned.txt")).expect("original content remains"),
            b"owned content remains"
        );
    };
    assert_damaged_workspace_is_reported();
    assert!(
        !owned.canonical_path.exists(),
        "doctor must not recreate the missing workspace"
    );
    std::fs::create_dir(&owned.canonical_path).expect("replace workspace leaf");
    assert_damaged_workspace_is_reported();
    assert!(
        owned.canonical_path.is_dir(),
        "doctor must retain the replacement directory"
    );
    #[cfg(unix)]
    {
        std::fs::remove_dir(&owned.canonical_path)
            .expect("remove empty replacement for symlink fixture");
        let outside = tempfile::tempdir().expect("outside workspace");
        std::fs::write(outside.path().join("outside.txt"), b"outside remains")
            .expect("write outside sentinel");
        std::os::unix::fs::symlink(outside.path(), &owned.canonical_path)
            .expect("replace workspace with symlink");
        assert_damaged_workspace_is_reported();
        assert_eq!(
            std::fs::read(outside.path().join("outside.txt")).expect("outside sentinel remains"),
            b"outside remains"
        );
        assert!(
            std::fs::symlink_metadata(&owned.canonical_path)
                .expect("symlink remains")
                .is_symlink()
        );
    }
}

/// A0-06 (codex P1-1): a findings blob already indexed under a different
/// `agent_*` tag (e.g. `agent_transcript`, because identical bytes were first
/// seen as a transcript) with the correct size must NOT be flagged as
/// `missing_findings_object_index` drift — otherwise doctor and the index
/// writer (which refuses to retag an `agent_*` row) fight a tag-war forever.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn findings_object_index_tolerates_agent_transcript_tag() {
    use libra::internal::ai::review::{
        ReviewRunStore, ReviewTerminalState, store::RedactionReportSummary,
    };

    let repo = DoctorRepo::init();
    let store = ReviewRunStore::new(repo.repo.join(".libra").join("sessions"));
    let findings_body = "review finding body line\n";
    store
        .create_run("tag-run", &["codex".to_string()], "sha", "HEAD~1..HEAD")
        .expect("create run");
    store
        .write_findings("tag-run", findings_body)
        .expect("write findings");
    store
        .finalize_run(
            "tag-run",
            ReviewTerminalState::Success,
            &[],
            RedactionReportSummary::default(),
        )
        .expect("finalize objectizes findings");
    let manifest = store
        .load_manifest("tag-run")
        .expect("load manifest")
        .expect("manifest");
    let findings_oid = manifest.findings_oid.expect("findings_oid populated");

    // Resolve doctor's repo_id and pre-index the findings blob under the
    // agent_transcript tag with the correct payload size.
    let repo_id = {
        let conn = repo.db().await;
        let backend = conn.get_database_backend();
        conn.query_one_raw(Statement::from_string(
            backend,
            "SELECT value FROM config_kv WHERE key='libra.repoid'",
        ))
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get_by::<String, _>("value").ok())
        .unwrap_or_else(|| "unknown-repo".to_string())
    };
    repo.exec_sql(
        "INSERT INTO object_index (o_id, o_type, o_size, repo_id, created_at, is_synced) \
         VALUES (?, ?, ?, ?, ?, 0)
         ON CONFLICT(repo_id, o_id) DO UPDATE SET
           o_type = excluded.o_type, o_size = excluded.o_size",
        vec![
            findings_oid.clone().into(),
            "agent_transcript".into(),
            (findings_body.len() as i64).into(),
            repo_id.into(),
            0i64.into(),
        ],
    )
    .await;

    // A --repair run must NOT flag the size-matching agent_transcript row.
    let report = repo.doctor_json(true);
    let findings = report["findings_store"]["findings"]
        .as_array()
        .expect("findings_store.findings array");
    assert!(
        findings
            .iter()
            .all(|f| f["inconsistency_type"] != "missing_findings_object_index"),
        "a size-matching agent_* index row must not be flagged as findings drift: {report}"
    );
    // The tag is preserved — no tag-war rewrite.
    let rows = repo.object_index_rows(&[&findings_oid]).await;
    assert!(
        rows.iter()
            .any(|(_, o_type, _, _)| o_type == "agent_transcript"),
        "the pre-existing agent_transcript tag must be left intact: {rows:?}"
    );
}

// ---------------------------------------------------------------------------
// Repository-resolution and database-open error contract
// ---------------------------------------------------------------------------

/// A clean, isolated working directory that is NOT inside any Libra
/// repository, plus a fake `$HOME`. The environment mirrors
/// [`DoctorRepo::run_env`] so doctor and its sibling commands see identical
/// inputs.
struct OutsideRepo {
    _tempdir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
}

impl OutsideRepo {
    fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("create tempdir");
        let home = tempdir.path().join("home");
        let cwd = tempdir.path().join("work");
        std::fs::create_dir_all(&home).expect("create fake home");
        std::fs::create_dir_all(&cwd).expect("create work dir");
        Self {
            home: home.canonicalize().expect("canonical fake home"),
            cwd: cwd.canonicalize().expect("canonical work dir"),
            _tempdir: tempdir,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("LIBRA_TEST_HOME", &self.home)
            .stdin(Stdio::null())
            .output()
            .expect("spawn libra binary")
    }
}

/// Parse the structured `--json` error envelope (stderr only; stdout empty).
fn json_error_report(out: &Output) -> Value {
    assert!(
        !out.status.success(),
        "expected a failing command: {}",
        describe(out)
    );
    assert!(
        out.stdout.is_empty(),
        "structured JSON errors must not contaminate stdout: {}",
        describe(out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    serde_json::from_str(stderr.trim())
        .unwrap_or_else(|err| panic!("expected a JSON error on stderr ({err}): {stderr}"))
}

/// Doctor must report repository-resolution failures through the same
/// contract as every sibling repository command: the stable code, message
/// and remedies must be identical to `agent session list`'s.
fn assert_doctor_resolution_error_matches_sibling(
    doctor: &Value,
    sibling: &Value,
    expected_code: &str,
) {
    assert_eq!(doctor["ok"], json!(false), "doctor envelope: {doctor}");
    assert_eq!(doctor["error_code"], json!(expected_code), "{doctor}");
    assert_eq!(doctor["exit_code"], json!(128), "{doctor}");
    for field in ["error_code", "category", "exit_code", "message", "hints"] {
        assert_eq!(
            doctor[field], sibling[field],
            "doctor must keep the shared repository-resolution `{field}`:\ndoctor: {doctor}\nsibling: {sibling}"
        );
    }
}

#[test]
fn doctor_outside_repository_matches_repo_not_found_contract() {
    let outside = OutsideRepo::new();

    let human = outside.run(&["agent", "doctor"]);
    assert_eq!(human.status.code(), Some(128), "{}", describe(&human));
    assert!(human.stdout.is_empty(), "{}", describe(&human));
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "{}",
        describe(&human)
    );
    assert!(stderr.contains("LBR-REPO-001"), "{}", describe(&human));
    assert!(stderr.contains("run 'libra init'"), "{}", describe(&human));
    assert!(!stderr.contains("LBR-INTERNAL-001"), "{}", describe(&human));
    assert!(
        !stderr.contains("could not resolve repository storage"),
        "{}",
        describe(&human)
    );

    let doctor = json_error_report(&outside.run(&["agent", "doctor", "--json"]));
    let sibling = json_error_report(&outside.run(&["agent", "session", "list", "--json"]));
    assert_doctor_resolution_error_matches_sibling(&doctor, &sibling, "LBR-REPO-001");
    assert_eq!(
        doctor["message"],
        json!("not a libra repository (or any of the parent directories): .libra")
    );
}

#[test]
fn doctor_in_git_repository_keeps_conversion_hint() {
    let outside = OutsideRepo::new();
    let git = outside.cwd.join(".git");
    std::fs::create_dir_all(git.join("objects")).expect("create .git/objects");
    std::fs::write(git.join("HEAD"), b"ref: refs/heads/main\n").expect("write .git/HEAD");
    std::fs::write(
        git.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n",
    )
    .expect("write .git/config");

    let doctor = json_error_report(&outside.run(&["agent", "doctor", "--json"]));
    let sibling = json_error_report(&outside.run(&["agent", "session", "list", "--json"]));
    assert_doctor_resolution_error_matches_sibling(&doctor, &sibling, "LBR-REPO-001");
    assert_eq!(
        doctor["hints"][0],
        json!("run 'libra init --from-git-repository .' to convert this Git repository to Libra."),
        "{doctor}"
    );
}

#[test]
fn doctor_in_detached_linked_worktree_keeps_repo_state_remedy() {
    let outside = OutsideRepo::new();
    let gitdir = outside.cwd.join(".libra");
    std::fs::create_dir_all(&gitdir).expect("create linked gitdir");
    std::fs::write(gitdir.join("detached_from_registry"), b"").expect("write detached marker");

    let doctor = json_error_report(&outside.run(&["agent", "doctor", "--json"]));
    let sibling = json_error_report(&outside.run(&["agent", "session", "list", "--json"]));
    assert_doctor_resolution_error_matches_sibling(&doctor, &sibling, "LBR-REPO-003");
    let message = doctor["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("removed from the registry (detached)")
            && message.contains("libra worktree add"),
        "doctor must keep the verbatim detached-worktree remedy: {doctor}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn doctor_missing_repository_database_is_repo_corrupt_without_path() {
    let repo = DoctorRepo::init();
    std::fs::remove_file(repo.repo.join(".libra").join("libra.db"))
        .expect("remove repository database");

    let out = repo.run(&["agent", "doctor", "--json"], None);
    let report = json_error_report(&out);
    assert_eq!(report["error_code"], json!("LBR-REPO-002"), "{report}");
    assert_eq!(report["exit_code"], json!(128), "{report}");
    assert!(
        report["message"]
            .as_str()
            .is_some_and(|message| message.contains("repository database not found")),
        "{report}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains(repo.repo.to_str().expect("utf8 repo path")),
        "doctor's database error must not reveal the repository path: {stderr}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn doctor_unsupported_object_format_is_repo_corrupt_without_value() {
    const CANARY: &str = "doctor-object-format-canary";
    let repo = DoctorRepo::init();
    repo.exec_sql(
        "DELETE FROM config_kv WHERE key = 'core.objectformat'",
        vec![],
    )
    .await;
    repo.exec_sql(
        "INSERT INTO config_kv (`key`, `value`, `encrypted`) VALUES ('core.objectformat', ?, 0)",
        vec![CANARY.into()],
    )
    .await;

    let out = repo.run(&["agent", "doctor", "--json"], None);
    let report = json_error_report(&out);
    assert_eq!(report["error_code"], json!("LBR-REPO-002"), "{report}");
    assert_eq!(report["exit_code"], json!(128), "{report}");
    assert!(
        report["message"]
            .as_str()
            .is_some_and(|message| message.contains("unsupported object format")),
        "{report}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains(CANARY),
        "doctor must not echo the stored object-format value: {stderr}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn doctor_unopenable_repository_database_is_io_read_failed_without_path() {
    let repo = DoctorRepo::init();
    repo.exec_sql(
        "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
        vec![
            9_999_999_999i64.into(),
            "future_schema_for_doctor_test".into(),
            "2026-10-03T00:00:00Z".into(),
        ],
    )
    .await;

    let out = repo.run(&["agent", "doctor", "--json"], None);
    let report = json_error_report(&out);
    assert_eq!(report["error_code"], json!("LBR-IO-001"), "{report}");
    assert_eq!(report["exit_code"], json!(128), "{report}");
    assert!(
        report["message"].as_str().is_some_and(|message| {
            message.contains("could not open the repository database")
                && message.contains("install a newer Libra binary")
        }),
        "doctor must keep the actionable newer-schema remedy: {report}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains(repo.repo.to_str().expect("utf8 repo path")),
        "doctor's database error must not reveal the repository path: {stderr}"
    );
}

/// Pure local catalog/template diagnostics: no OpenCode process, exporter,
/// Session capture, account or model is started by this test.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn opencode_legacy_capture_is_visible() {
    let repo = DoctorRepo::init();
    let missing = repo.doctor_json(false);
    let hook = missing["provider_hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hook| hook["name"] == "opencode")
        .unwrap();
    assert_eq!(hook["installed"], false);
    assert!(
        hook["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["installed"] == false)
    );
    let install = repo.run(&["agent", "add", "opencode"], None);
    assert!(install.status.success(), "{}", describe(&install));
    let plugin = repo.repo.join(".opencode/plugin/libra-hooks.js");
    let plugin_before = std::fs::read(&plugin).unwrap();

    let storage = repo.repo.join(".libra");
    let checkpoint_id = Uuid::new_v4().to_string();
    let session_id = "opencode__legacy-doctor-fixture";
    let metadata = serde_json::to_vec(&json!({
        "schema_version": 1, "checkpoint_id": checkpoint_id,
        "session_id": session_id, "agent_kind": "opencode",
        "created_at": 1783206712_i64, "scope": "committed",
        "signature": "DOCTOR_PRIVATE_METADATA_CANARY"
    }))
    .unwrap();
    let mut objects = Vec::new();
    let mut write = |kind, bytes: &[u8]| {
        let oid = libra::utils::object::write_git_object(&storage, kind, bytes).unwrap();
        objects.push(oid.to_string());
        oid
    };
    let metadata_oid = write("blob", &metadata);
    let transcript_oid = write("blob", b"DOCTOR_TRANSCRIPT_MUST_NOT_BE_RENDERED");
    let mut tree = |items| {
        let bytes = Tree::from_tree_items(items).unwrap().to_data().unwrap();
        write("tree", &bytes)
    };
    let transcript = tree(vec![TreeItem::new(
        TreeItemMode::Blob,
        transcript_oid,
        "opencode".to_string(),
    )]);
    let inner = tree(vec![
        TreeItem::new(
            TreeItemMode::Blob,
            metadata_oid,
            "metadata.json".to_string(),
        ),
        TreeItem::new(TreeItemMode::Tree, transcript, "transcript".to_string()),
    ]);
    let prefix = tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        inner,
        checkpoint_id[2..].to_string(),
    )]);
    let checkpoints = tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        prefix,
        checkpoint_id[..2].to_string(),
    )]);
    let root = tree(vec![TreeItem::new(
        TreeItemMode::Tree,
        checkpoints,
        "checkpoint".to_string(),
    )]);
    let commit = Commit::new(
        Signature::new(
            SignatureType::Author,
            "Fixture".to_string(),
            "fixture@test.libra".to_string(),
        ),
        Signature::new(
            SignatureType::Committer,
            "Fixture".to_string(),
            "fixture@test.libra".to_string(),
        ),
        root,
        vec![],
        &format!(
            "fixture\n\nLibra-Session: {session_id}\nLibra-Agent: opencode\nLibra-Checkpoint-ID: {checkpoint_id}\nLibra-Scope: committed\n"
        ),
    );
    let commit_oid = write("commit", &commit.to_data().unwrap());
    repo.exec_sql("UPDATE reference SET \"commit\" = ? WHERE name = 'traces' AND kind = 'Branch' AND remote IS NULL",
        vec![commit_oid.to_string().into()]).await;
    repo.exec_sql("INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, working_dir, started_at, last_event_at) VALUES (?, 'opencode', 'legacy-doctor-fixture', 'stopped', ?, 1, 1)",
        vec![session_id.into(), repo.repo.to_string_lossy().to_string().into()]).await;
    repo.exec_sql("INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES (?, ?, 'committed', NULL, ?, ?, ?, 1783206712)",
        vec![checkpoint_id.clone().into(), session_id.into(), root.to_string().into(), metadata_oid.to_string().into(), commit_oid.to_string().into()]).await;
    let rows_before = repo.checkpoint_rows().await;
    let bytes_before: Vec<_> = objects
        .iter()
        .map(|oid| repo.loose_object_bytes(oid))
        .collect();
    for repair in [false, true] {
        let report = repo.doctor_json(repair);
        assert_eq!(
            report["checkpoint_store"]["opencode_legacy_reasoning_checkpoints"],
            json!([checkpoint_id])
        );
        let hook = report["provider_hooks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hook| hook["name"] == "opencode")
            .unwrap();
        assert_eq!(hook["installed"], true);
        let events = hook["events"].as_array().unwrap();
        for name in [
            "session.created",
            "session.inbox.delivered",
            "session.execution.succeeded",
            "session.execution.failed",
            "session.execution.interrupted",
            "session.deleted",
            "tool.execute.after",
            "session.inbox.enqueued",
            "session.status",
            "message.updated",
            "session.compacted",
            "server.instance.disposed",
        ] {
            assert!(
                events
                    .iter()
                    .any(|event| event["event"] == name && event["installed"] == true),
                "missing {name}"
            );
        }
        assert!(!events.iter().any(|event| event["event"] == "session.error"));
        let text = report.to_string();
        assert!(!text.contains("DOCTOR_PRIVATE_METADATA_CANARY"));
        assert!(!text.contains("DOCTOR_TRANSCRIPT_MUST_NOT_BE_RENDERED"));
        assert_eq!(repo.checkpoint_rows().await, rows_before);
        assert_eq!(std::fs::read(&plugin).unwrap(), plugin_before);
        assert_eq!(
            objects
                .iter()
                .map(|oid| repo.loose_object_bytes(oid))
                .collect::<Vec<_>>(),
            bytes_before
        );
    }
    let human = repo.run(&["agent", "doctor"], None);
    assert!(human.status.success(), "{}", describe(&human));
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains("legacy/unrecorded reasoning state"));
    assert!(human.contains("not evidence of complete capture or native origin"));
    assert!(
        human.contains("session.inbox.delivered: installed (managed template)"),
        "{human}"
    );
    assert!(!human.contains("DOCTOR_PRIVATE_METADATA_CANARY"));
    assert!(!human.contains("DOCTOR_TRANSCRIPT_MUST_NOT_BE_RENDERED"));
    // Bound the new diagnosis independently of the general store scan. These
    // extra catalog-only identities deliberately do not bind the metadata.
    let placeholders = vec!["(?, ?, 'committed', NULL, ?, ?, ?, 1783206713)"; 65].join(",");
    let mut values = Vec::new();
    for _ in 0..65 {
        values.extend([
            Uuid::new_v4().to_string().into(),
            session_id.into(),
            root.to_string().into(),
            metadata_oid.to_string().into(),
            commit_oid.to_string().into(),
        ]);
    }
    repo.exec_sql(&format!("INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES {placeholders}"), values).await;
    let bounded = repo.doctor_json(false);
    assert_eq!(
        bounded["checkpoint_store"]["opencode_legacy_reasoning_checkpoints"],
        json!([checkpoint_id])
    );
    let note = bounded["checkpoint_store"]["note"].as_str().unwrap();
    assert!(note.contains("64-checkpoint limit"));
    assert!(note.contains("unbound metadata"));
    assert!(
        !bounded
            .to_string()
            .contains("DOCTOR_PRIVATE_METADATA_CANARY")
    );
    repo.exec_sql(
        "DELETE FROM agent_checkpoint WHERE created_at = 1783206713",
        vec![],
    )
    .await;
    let saved = delete_loose_object(&repo, &metadata_oid.to_string());
    let missing_metadata = repo.doctor_json(false);
    assert_eq!(
        missing_metadata["checkpoint_store"]["opencode_legacy_reasoning_checkpoints"],
        json!([])
    );
    assert!(
        missing_metadata["checkpoint_store"]["note"]
            .as_str()
            .unwrap()
            .contains("unlisted checkpoints are not certified complete")
    );
    restore_loose_object(&repo, &metadata_oid.to_string(), &saved);
    assert_eq!(
        repo.loose_object_bytes(&metadata_oid.to_string()),
        bytes_before[0]
    );
    assert_eq!(repo.checkpoint_rows().await, rows_before);
}

/// Configuration inspection only, with a deadline even if a regression tries
/// opening a FIFO. It does not run OpenCode or capture a Session.
#[test]
fn opencode_config_path_type_is_visible() {
    use std::{
        os::unix::{ffi::OsStrExt, fs::symlink, net::UnixListener},
        time::{Duration, Instant},
    };
    for (relative, kind) in [
        (".opencode", "symlink"),
        (".opencode", "file"),
        (".opencode/plugin", "symlink"),
        (".opencode/plugin", "file"),
        (".opencode/plugins", "symlink"),
        (".opencode/plugins", "file"),
        (".opencode/plugin/libra-hooks.js", "symlink"),
        (".opencode/plugins/libra-hooks.js", "symlink"),
        (".opencode/plugin/libra-hooks.js", "fifo"),
        (".opencode/plugins/libra-hooks.js", "socket"),
        (".opencode/plugin/libra-hooks.js", "directory"),
        (".opencode/plugin", "fifo"),
        (".opencode/plugins", "socket"),
    ] {
        // sockaddr_un on macOS has a short fixed path limit. Use a fresh,
        // owned short root without changing TMPDIR or the process cwd.
        let tempdir = tempfile::Builder::new()
            .prefix("lbd-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = tempdir.path().join("home");
        let work = tempdir.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let repo = DoctorRepo {
            _tempdir: tempdir,
            repo: work.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
        };
        let init = repo.run(&["init"], None);
        assert!(init.status.success(), "{}", describe(&init));
        let node = repo.repo.join(relative);
        std::fs::create_dir_all(node.parent().unwrap()).unwrap();
        let target = repo._tempdir.path().join("PRIVATE_PATH_TYPE_TARGET");
        std::fs::write(&target, "DOCTOR_PATH_TYPE_SECRET").unwrap();
        let mut listener = None;
        match kind {
            "symlink" => symlink(&target, &node).unwrap(),
            "file" => std::fs::write(&node, "DOCTOR_PATH_TYPE_SECRET").unwrap(),
            "directory" => std::fs::create_dir(&node).unwrap(),
            "socket" => listener = Some(UnixListener::bind(&node).unwrap()),
            "fifo" => {
                let path = std::ffi::CString::new(node.as_os_str().as_bytes()).unwrap();
                // SAFETY: NUL-terminated owned path; mkfifo creates only the fixture node.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            _ => unreachable!("closed fixture kinds"),
        }
        let before = std::fs::symlink_metadata(&node).unwrap();
        for repair in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
            command
                .current_dir(&repo.repo)
                .env("HOME", &repo.home)
                .env("LIBRA_TEST_HOME", &repo.home)
                .args(["agent", "doctor", "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if repair {
                command.arg("--repair");
            }
            let mut child = command.spawn().unwrap();
            // Across the 13 fixture cases (13 `init` + 26 `doctor` subprocess spawns),
            // saturated CI hosts took up to ~264s total and individual spawns exceeded 15s;
            // a genuine FIFO hang still stalls past 90s.
            let deadline = Instant::now() + Duration::from_secs(90);
            loop {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("doctor opened or stalled on {relative} {kind}");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", describe(&output));
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            let hooks = report["data"]["provider_hooks"].as_array().unwrap();
            let hook = hooks
                .iter()
                .find(|hook| hook["name"] == "opencode")
                .unwrap();
            assert!(hook["installed"].is_null());
            assert!(
                hook["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|event| event["installed"].is_null())
            );
            let reason = hook["error"].as_str().unwrap();
            assert!(reason.contains(relative));
            assert!(reason.contains(match kind {
                "file" => "regular file",
                "fifo" | "socket" => "FIFO/socket/device",
                x => x,
            }));
            let rendered = describe(&output);
            assert!(!rendered.contains("DOCTOR_PATH_TYPE_SECRET"));
            assert!(!rendered.contains("PRIVATE_PATH_TYPE_TARGET"));
            assert_eq!(std::fs::read(&target).unwrap(), b"DOCTOR_PATH_TYPE_SECRET");
            let after = std::fs::symlink_metadata(&node).unwrap();
            assert_eq!(before.file_type(), after.file_type());
            assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        }
        drop(listener);
    }
}

/// plan-20261116 CQ-06: capture-queue doctor tests run locally only. They
/// print `skipped` unless `LIBRA_RUN_CAPTURE_TESTS=1`, which GitHub Actions
/// never sets.
fn capture_doctor_tests_enabled(name: &str) -> bool {
    if std::env::var_os("LIBRA_RUN_CAPTURE_TESTS").is_some_and(|value| value == "1") {
        return true;
    }
    eprintln!("skipped ({name}: set LIBRA_RUN_CAPTURE_TESTS=1 to run local capture tests)");
    false
}

/// The queue directories as the realtime hook creates them (mode 0700).
fn capture_spool_dirs(repo: &DoctorRepo) -> (PathBuf, PathBuf) {
    let spool = repo.repo.join(".libra/private/capture-spool");
    let ready = spool.join("ready");
    let quarantine = spool.join("quarantine");
    for dir in [&ready, &quarantine] {
        std::fs::create_dir_all(dir).expect("create capture queue directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for dir in [
            repo.repo.join(".libra/private"),
            spool.clone(),
            ready.clone(),
            quarantine.clone(),
        ] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("make capture queue directory private");
        }
    }
    (ready, quarantine)
}

/// CQ-06: doctor reports the ready and quarantine backlog in both outputs.
/// An empty queue is `0`, not an omitted field. Doctor only stats entries: the
/// files stay in place, and neither output carries a path or envelope bytes.
#[test]
fn capture_spool_doctor_reports_queue_counts_in_text_and_json() {
    if !capture_doctor_tests_enabled("capture_spool_doctor_reports_queue_counts_in_text_and_json") {
        return;
    }
    let repo = DoctorRepo::init();
    let empty = repo.doctor_json(false);
    for dir in ["ready", "quarantine"] {
        for field in ["files", "bytes"] {
            assert_eq!(
                empty["capture_queue"][dir][field],
                json!(0),
                "an empty {dir} queue reports 0 {field}: {empty}"
            );
        }
        assert_eq!(empty["capture_queue"][dir]["at_least"], json!(false));
    }

    let (ready, quarantine) = capture_spool_dirs(&repo);
    std::fs::write(ready.join("0-a~k1"), b"CQ6").expect("ready file");
    std::fs::write(ready.join("1-b~k2"), b"CQ6-C").expect("ready file");
    std::fs::write(quarantine.join("1-c~k3"), b"CQ6-ENV").expect("quarantine file");

    let report = repo.doctor_json(false);
    let queue = &report["capture_queue"];
    assert_eq!(queue["ready"]["files"], json!(2), "{queue}");
    assert_eq!(queue["ready"]["bytes"], json!(8), "{queue}");
    assert_eq!(queue["quarantine"]["files"], json!(1), "{queue}");
    assert_eq!(queue["quarantine"]["bytes"], json!(7), "{queue}");
    let json_text = report.to_string();
    assert!(
        !json_text.contains("CQ6"),
        "envelope bytes leaked: {json_text}"
    );
    assert!(
        !{
            let needle = repo.repo.display().to_string();
            json_text.contains(&needle)
        },
        "doctor JSON must not carry an absolute queue path: {json_text}"
    );

    let human = repo.run(&["agent", "doctor"], None);
    assert!(human.status.success(), "{}", describe(&human));
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("Capture queue        : ready 2 files, 8 bytes; quarantine 1 files, 7 bytes"),
        "{text}"
    );
    assert!(!text.contains("CQ6"), "{text}");
    assert_eq!(
        std::fs::read_dir(&ready).unwrap().count(),
        2,
        "doctor must not consume ready/"
    );
    assert_eq!(std::fs::read_dir(&quarantine).unwrap().count(), 1);
}

/// CQ-06: doctor neither waits for nor disturbs a consumer that holds the
/// queue lock.
#[cfg(unix)]
#[test]
fn capture_spool_doctor_does_not_wait_for_the_consumer_lock() {
    use std::os::unix::fs::OpenOptionsExt as _;

    if !capture_doctor_tests_enabled("capture_spool_doctor_does_not_wait_for_the_consumer_lock") {
        return;
    }
    let repo = DoctorRepo::init();
    let (ready, _) = capture_spool_dirs(&repo);
    std::fs::write(ready.join("1-a~held"), b"held").expect("ready file");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(repo.repo.join(".libra/private/capture-spool-consumer.lock"))
        .expect("open consumer lock");
    lock.try_lock().expect("hold the consumer lock");

    let started = std::time::Instant::now();
    let report = repo.doctor_json(false);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "doctor must not wait for the consumer lock"
    );
    assert_eq!(report["capture_queue"]["ready"]["files"], json!(1));
    assert_eq!(
        std::fs::read_dir(&ready).unwrap().count(),
        1,
        "doctor must not store or move a queued event"
    );
    // The consumer still owns its lock after doctor ran.
    let contender = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(repo.repo.join(".libra/private/capture-spool-consumer.lock"))
        .expect("reopen consumer lock");
    assert!(
        contender.try_lock().is_err(),
        "doctor must not have released or taken over the consumer lock"
    );
    drop(lock);
}

/// CQ-06: a capture database that doctor cannot open is named as the capture
/// database. A schema written by a newer Libra and a damaged file get
/// different remedies and stable codes; neither blames the repository database.
#[test]
fn capture_spool_doctor_names_the_capture_database_when_it_cannot_open_it() {
    if !capture_doctor_tests_enabled(
        "capture_spool_doctor_names_the_capture_database_when_it_cannot_open_it",
    ) {
        return;
    }
    let repo = DoctorRepo::init();
    // The first doctor run creates `capture.db`.
    let _ = repo.doctor_json(false);
    let capture = repo.repo.join(".libra/private/capture.db");
    assert!(capture.is_file(), "doctor must have created capture.db");

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        use sea_orm::{ConnectionTrait, Database};
        let conn = Database::connect(format!("sqlite://{}", capture.display()))
            .await
            .expect("open capture.db");
        conn.execute_unprepared(
            "INSERT INTO schema_versions (version, name, applied_at) VALUES (2099010101, 'future_capture_schema', 0)",
        )
        .await
        .expect("record a future capture schema version");
        conn.close().await.expect("close capture.db");
    });
    let newer = repo.run(&["agent", "doctor"], None);
    assert!(!newer.status.success(), "{}", describe(&newer));
    let newer_text = String::from_utf8_lossy(&newer.stderr).into_owned();
    assert!(newer_text.contains("LBR-AGENT-048"), "{newer_text}");
    assert!(newer_text.contains("capture database"), "{newer_text}");
    assert!(newer_text.contains("newer Libra"), "{newer_text}");
    assert!(
        !newer_text.contains("could not open the repository database"),
        "{newer_text}"
    );

    std::fs::write(
        &capture,
        b"this is not a SQLite database at all, only bytes",
    )
    .expect("damage capture.db");
    let damaged = repo.run(&["agent", "doctor"], None);
    assert!(!damaged.status.success(), "{}", describe(&damaged));
    let damaged_text = String::from_utf8_lossy(&damaged.stderr).into_owned();
    assert!(damaged_text.contains("LBR-IO-001"), "{damaged_text}");
    assert!(damaged_text.contains("capture database"), "{damaged_text}");
    assert!(damaged_text.contains("damaged"), "{damaged_text}");
    assert!(!damaged_text.contains("newer Libra"), "{damaged_text}");
    assert!(
        !{
            let needle = repo.repo.display().to_string();
            damaged_text.contains(&needle)
        },
        "{damaged_text}"
    );
}
