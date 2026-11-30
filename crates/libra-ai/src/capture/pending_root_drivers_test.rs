use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use git_internal::hash::ObjectHash;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::{
    internal::{
        ai::{
            capture::{
                catalog::{CaptureCatalogPort, resolve_pending_session_context},
                key,
                pending_identity::PendingSessionAlias,
                snapshot::CaptureSnapshotService,
            },
            hooks::lifecycle::{
                CanonicalEventContext, LifecycleEvent, LifecycleEventKind, LifecycleIdentityScheme,
                lifecycle_event_canonical_json_with_identity,
            },
            observed_agents::{
                ExportAuthorized, TranscriptSource, coverage::Completeness, redaction::Redactor,
            },
        },
        config::ConfigKv,
        db,
    },
    utils::{client_storage::ClientStorage, json::normalize_json_value},
};

const PK: &str = "claude__native-session";
const NATIVE: &str = "native-session";

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn redact(bytes: &[u8]) -> crate::internal::ai::observed_agents::RedactedBytes {
    Redactor::new_default().redact(bytes).0
}

fn binding(
    alias: &str,
    checkpoint: Uuid,
    event: Uuid,
    scope: &CaptureScope,
    source: String,
) -> PendingBinding {
    PendingBinding {
        scope: scope.clone(),
        session_id: alias.into(),
        checkpoint_id: checkpoint.to_string(),
        event_id: event.to_string(),
        action_key: "action-1".into(),
        receipt_key: "receipt-1".into(),
        marker_generation: "generation-1".into(),
        source_commitment: source,
        reserved_revision: 1,
        original_deadline_millis: Some(1),
        deferrable: true,
        first_attempt_millis: 1,
        parent_commit: Some("b".repeat(40)),
        parent_unborn: false,
    }
}

fn synthetic_reasoning_v2_bytes(artifact: &SealedPendingArtifact) -> Vec<u8> {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
    use sha2::{Digest, Sha256};

    use crate::internal::ai::{
        capture::pending_payload::PendingReasoningIdentityAssociation,
        observed_agents::reasoning::PendingReasoningSourceDto,
    };

    let mut envelope: serde_json::Value = serde_json::from_slice(&artifact.bytes).unwrap();
    let canary = b"OG17_PRIVATE_PENDING_V2_CANARY";
    let digest: [u8; 32] = Sha256::digest(canary).into();
    let source: PendingReasoningSourceDto = serde_json::from_value(serde_json::json!({
        "capture_session": PK,
        "source_session": NATIVE,
        "provider": "claude_code",
        "items": [{
            "locator": "claude_code:msg=0/part=0/metadata=signature",
            "provider": "claude_code",
            "source_kind": "signature",
            "bytes_base64": BASE64_STANDARD.encode(canary),
            "proof": {
                "issuer": "unregistered",
                "provider": "claude_code",
                "source_session": NATIVE,
                "message": 0,
                "part": 0,
                "field": "signature",
                "original_wire_sha256": digest.to_vec(),
                "logical_turn": "synthetic-turn-0",
            }
        }]
    }))
    .unwrap();
    let mac = format!("reasoning-identity/hmac-v1/{}", "a".repeat(64));
    let association: PendingReasoningIdentityAssociation =
        serde_json::from_value(serde_json::json!({
            "logical_turn_key": "synthetic-turn-0",
            "slot": mac,
            "descriptor_mac": format!("reasoning-identity/hmac-v1/{}", "b".repeat(64)),
            "disposition": "verified_nonempty"
        }))
        .unwrap();
    let payload_obj = envelope
        .get_mut("payload")
        .and_then(serde_json::Value::as_object_mut)
        .unwrap();
    payload_obj.insert("version".to_owned(), serde_json::json!(2));
    payload_obj.insert(
        "reasoning_source".to_owned(),
        serde_json::to_value(&source).unwrap(),
    );
    payload_obj.insert(
        "identity_commit_associations".to_owned(),
        serde_json::to_value(vec![association]).unwrap(),
    );
    let parsed: PendingEnvelope = serde_json::from_value(envelope).unwrap();
    encode_envelope(parsed.binding, parsed.payload, parsed.coverage).unwrap()
}

#[async_trait::async_trait]
pub trait DoctorScanDriver: Send + Sync {
    async fn scan(&self, conn: &DatabaseConnection) -> serde_json::Value;
}

#[async_trait::async_trait]
pub trait GcReachableDriver: Send + Sync {
    async fn collect_reachable(
        &self,
        storage: &ClientStorage,
        conn: &DatabaseConnection,
    ) -> HashSet<ObjectHash>;
}

#[cfg(unix)]
pub(crate) struct Fixture {
    pub(crate) root: FixtureRoot,
    pub(crate) storage: PathBuf,
    pub(crate) db: DatabaseConnection,
    pub(crate) scope: CaptureScope,
}

/// A fresh tempdir, except in an isolated child process whose cwd-bound
/// object GC loader needs the repository at the parent-owned child cwd.
#[cfg(unix)]
pub(crate) enum FixtureRoot {
    Temp(TempDir),
    ChildCwd(PathBuf),
}

#[cfg(unix)]
impl FixtureRoot {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Temp(root) => root.path(),
            Self::ChildCwd(root) => root,
        }
    }
}

#[cfg(unix)]
pub(crate) struct TerminalArtifactBinding {
    pub(crate) event_id: Uuid,
    pub(crate) checkpoint_id: String,
    pub(crate) action_key: String,
    pub(crate) receipt_key: String,
    pub(crate) marker_generation: String,
    pub(crate) parent_commit: Option<String>,
    pub(crate) reserved_revision: i64,
}

#[cfg(unix)]
impl Fixture {
    pub(crate) async fn new() -> Self {
        Self::new_at(FixtureRoot::Temp(tempfile::tempdir().unwrap())).await
    }

    pub(crate) async fn new_at(root: FixtureRoot) -> Self {
        let storage = root.path().join(".libra");
        std::fs::create_dir_all(storage.join("objects")).unwrap();
        let db = db::create_database(storage.join("libra.db").to_str().unwrap())
            .await
            .unwrap();
        ConfigKv::set_with_conn(&db, "libra.repoid", "opaque-repository", false)
            .await
            .unwrap();
        key::load_capture_dedup_secret(&storage).unwrap();
        let scope = CaptureScope::resolve(&db, root.path()).await.unwrap();
        db.execute_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
             state, working_dir, metadata_json, started_at, last_event_at,
             sync_revision, repo_id, worktree_id, scope_state)
             VALUES (?, 'claude_code', ?, 'active', ?, '{}', 1, 1, 1, ?, '', 'scoped')",
            [
                PK.into(),
                NATIVE.into(),
                root.path().to_string_lossy().into_owned().into(),
                scope.repo_id.clone().into(),
            ],
        ))
        .await
        .unwrap();
        db.execute_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "INSERT INTO agent_coverage_claim (
             session_id, logical_turn_key, coverage_schema_version, coverage_digest,
             completeness, revision, state, owner, fence_token, source_channel, created_at, updated_at)
             VALUES (?, 'turn-1', 1, ?, 'complete', 0, 'reserved_live', 'owned-live-reservation', 1, 'live', 1, 1)",
            [PK.into(), "d".repeat(64).into()],
        )).await.unwrap();
        Self {
            root,
            storage,
            db,
            scope,
        }
    }

    pub(crate) async fn identity(&self, alias: Option<&str>) -> PreparedPendingAlias {
        let existing = match alias {
            Some(alias) => Some(
                pending_identity::lookup(&self.db, &self.scope.repo_id, alias)
                    .await
                    .unwrap()
                    .unwrap(),
            ),
            None => None,
        };
        let txn = db::begin_write_transaction(&self.db).await.unwrap();
        let context = if let Some(record) = &existing {
            record
                .resolve(
                    &txn,
                    &self.scope,
                    &self.storage,
                    self.root.path(),
                    deadline(),
                )
                .await
                .unwrap()
        } else {
            resolve_pending_session_context(&txn, &self.scope, PK)
                .await
                .unwrap()
        };
        txn.commit().await.unwrap();
        PendingSessionAlias::prepare(
            &self.db,
            &context,
            existing,
            &self.storage,
            self.root.path(),
            deadline(),
        )
        .await
        .unwrap()
    }

    #[allow(dead_code)]
    pub(crate) async fn artifact(
        &self,
        alias: Option<&str>,
    ) -> (SealedPendingArtifact, CheckpointRedactedPayload) {
        self.artifact_with_terminal_binding(alias, None).await
    }

    pub(crate) async fn artifact_with_terminal_binding(
        &self,
        alias: Option<&str>,
        terminal: Option<TerminalArtifactBinding>,
    ) -> (SealedPendingArtifact, CheckpointRedactedPayload) {
        let identity = self.identity(alias).await;
        // Test-only trusted-export producer reads a disposable source
        // before sealing; replay must not retain or reopen this locator.
        let source = self.root.path().join("provider-source.jsonl");
        std::fs::write(&source, b"safe useful transcript AKIAABCDEFGHIJKLMNOP").unwrap();
        let bytes = std::fs::read(source).unwrap();
        let auth = ExportAuthorized::issue("claude_code", NATIVE, &bytes);
        let mut snapshot = CaptureSnapshotService::capture_authorized(
            TranscriptSource::Bytes { bytes, auth },
            "claude_code",
            NATIVE,
            Default::default(),
        );
        let source_mac = key::derive_snapshot_content_commitment_in_scope_until(
            &self.db,
            &self.scope,
            &self.storage,
            self.root.path(),
            &snapshot.redacted_digest_preimage().unwrap(),
            deadline(),
        )
        .await
        .unwrap();
        assert!(snapshot.bind_source_commitment(source_mac.clone()));
        let mut binding = binding(
            identity.alias(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            &self.scope,
            source_mac,
        );
        if let Some(terminal) = terminal {
            binding.event_id = terminal.event_id.to_string();
            binding.checkpoint_id = terminal.checkpoint_id;
            binding.action_key = terminal.action_key;
            binding.receipt_key = terminal.receipt_key;
            binding.marker_generation = terminal.marker_generation;
            binding.parent_commit = terminal.parent_commit;
            binding.parent_unborn = binding.parent_commit.is_none();
            binding.reserved_revision = terminal.reserved_revision;
            // This artifact represents a real catalog finalizer created
            // without a deadline; the generic fixture defaults to an
            // expired deadline for one-shot repair tests.
            binding.original_deadline_millis = None;
        }
        let report = serde_json::to_value(snapshot.redaction_report()).unwrap();
        let metadata = serde_json::json!({
            "schema_version":2, "checkpoint_id":binding.checkpoint_id, "session_id":PK,
            "provider_session_id":NATIVE, "working_dir":identity.context().working_dir(),
            "agent_kind":"claude_code", "scope":"committed", "model":{"name":"test"},
            "created_at":1, "redaction_report":report, "transcript_snapshot":snapshot.safe_projection(),
            "extraction":{"edited_files":["src/test.rs"],"prompt":"useful content"}
        });
        let event = lifecycle_event_canonical_json_with_identity(
            &LifecycleEvent {
                kind: LifecycleEventKind::SessionEnd,
                session_id: NATIVE.into(),
                session_ref: Some("excluded provider source locator".into()),
                prompt: None,
                model: None,
                source: None,
                tool_name: None,
                tool_input: Some(
                    serde_json::json!({"cwd":"nested user data","session_id":"user data"}),
                ),
                tool_response: None,
                assistant_message: None,
                timestamp: chrono::DateTime::from_timestamp(1, 0).unwrap(),
            },
            &CanonicalEventContext {
                agent_kind: "claude_code",
                session_id: PK,
                provider_session_id: NATIVE,
                identity_scheme: LifecycleIdentityScheme::NativeReplayHmacV2,
                provenance: serde_json::json!({"channel":"hook","hook_event_name":"SessionEnd"}),
            },
            Uuid::parse_str(&binding.event_id).unwrap(),
            false,
        );
        let mut events = serde_json::to_vec(&event).unwrap();
        events.push(b'\n');
        let payload = CheckpointRedactedPayload::from_snapshot(
            snapshot,
            redact(&serde_json::to_vec_pretty(&normalize_json_value(metadata)).unwrap()),
            redact(&events),
            redact(&serde_json::to_vec_pretty(&normalize_json_value(report)).unwrap()),
        )
        .unwrap();
        let coverage = LiveClaimCommitPlan {
            source_channel: "live",
            session_id: PK.into(),
            checkpoint_id: binding.checkpoint_id.clone(),
            owner: "owned-live-reservation".into(),
            parent_commit: binding.parent_commit.clone(),
            created_at: 1,
            now_ms: 1,
            claims: vec![ReservedTurnClaim {
                logical_turn_key: "turn-1".into(),
                coverage_digest: "d".repeat(64),
                completeness: Completeness::Complete,
                fence_token: 1,
                next_revision: 1,
            }],
            import_session: None,
            import_identity: None,
            capture_scope: Some(self.scope.clone()),
        };
        let artifact = SealedPendingArtifact::seal(
            &self.db,
            &self.storage,
            self.root.path(),
            PendingSealRequest {
                binding,
                identity,
                payload: &payload,
                coverage: &coverage,
                reasoning: None,
            },
            deadline(),
        )
        .await
        .unwrap();
        (artifact, payload)
    }

    pub(crate) async fn persist(&self, artifact: &SealedPendingArtifact) {
        let txn = db::begin_write_transaction(&self.db).await.unwrap();
        artifact.persist(&txn, deadline()).await.unwrap();
        txn.commit().await.unwrap();
    }

    pub(crate) async fn count(&self, scope: MetadataScope) -> usize {
        MetadataKv::list_bounded_with_conn(
            &self.db,
            &[scope],
            Some(&self.scope.repo_id),
            None,
            129,
            CHUNK_TEXT_BYTES,
        )
        .await
        .unwrap()
        .len()
    }
}

#[cfg(unix)]
pub async fn replay_resolves_alias_after_vacuum_and_source_removal_inner(
    manual: bool,
    exhaust_attempts: bool,
    doctor: Option<&dyn DoctorScanDriver>,
    reasoning_v2: bool,
) {
    let through_doctor = doctor.is_some();
    async fn claim_snapshot(f: &Fixture) -> String {
        f.db.query_one_raw(Statement::from_sql_and_values(
            f.db.get_database_backend(),
            "SELECT json_object('state',state,'revision',revision,'owner',owner,
                'fence_token',fence_token,'lease_expires_at',lease_expires_at,
                'attempt_checkpoint_id',attempt_checkpoint_id,'checkpoint_id',checkpoint_id,
                'traces_commit',traces_commit) AS snapshot
             FROM agent_coverage_claim WHERE session_id = ? AND logical_turn_key = 'turn-1'",
            [PK.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by::<String, _>("snapshot")
        .unwrap()
    }

    let f = Fixture::new().await;
    let event_id = Uuid::new_v4();
    let receipt_key = format!("capture-dedup-v2:{}", "a".repeat(64));
    let action = crate::internal::ai::capture::catalog::CaptureCatalogAction::from_ingress(
        event_id,
        Some(&receipt_key),
        LifecycleEventKind::SessionEnd,
    )
    .unwrap();
    let checkpoint_id = crate::internal::ai::capture::checkpoint::checkpoint_id_for_capture_action(
        event_id,
        crate::internal::ai::capture::state::CheckpointWrite::Committed,
    );
    let marker_generation = Uuid::new_v4().to_string();
    let (mut artifact, _) = f
        .artifact_with_terminal_binding(
            None,
            Some(TerminalArtifactBinding {
                event_id,
                checkpoint_id: checkpoint_id.clone(),
                action_key: action.action_key().to_string(),
                receipt_key: receipt_key.clone(),
                marker_generation: marker_generation.clone(),
                parent_commit: None,
                reserved_revision: 2,
            }),
        )
        .await;
    if reasoning_v2 {
        let bytes = synthetic_reasoning_v2_bytes(&artifact);
        artifact.header.mac = f
            .scope
            .sign_pending_envelope_until(&f.db, &f.storage, f.root.path(), &bytes, deadline())
            .await
            .unwrap();
        artifact.header.envelope_bytes = bytes.len();
        artifact.header.chunks = bytes.len().div_ceil(CHUNK_BYTES);
        artifact.bytes = bytes;
    }
    let binding = artifact.binding().clone();
    let alias = artifact.identity.alias().to_owned();
    f.persist(&artifact).await;
    let expected_v2_bytes = if reasoning_v2 {
        let error = load_verified_payload(
            &f.db,
            &f.storage,
            f.root.path(),
            &artifact.identity,
            &binding,
            &artifact.header,
            deadline(),
        )
        .await
        .err()
        .expect("signed terminal-bound v2 must fail at the current reader");
        assert!(
            error
                .to_string()
                .contains("capture recovery membership authentication failed")
        );
        Some(artifact.bytes.clone())
    } else {
        None
    };

    let active = crate::internal::ai::capture::state::DurableCaptureState {
        phase: crate::internal::ai::capture::state::CapturePhase::Active,
        stopped_at: None,
        sync_revision: 1,
    };
    let action_plan = crate::internal::ai::capture::state::reduce_lifecycle(
        crate::internal::ai::capture::state::LifecycleReducerInput {
            current: Some(active),
            event_kind: LifecycleEventKind::SessionEnd,
            event_id,
            occurred_at: 1_700_000_000,
            deadline: None,
        },
    )
    .unwrap();
    let mutation = crate::internal::ai::capture::catalog::CaptureCatalogMutation::from_reducer(
        Some(active),
        &action_plan,
        1_700_000_000,
    )
    .unwrap();
    let session = crate::internal::ai::capture::catalog::CaptureCatalogSession::new(
        PK,
        "claude_code",
        NATIVE,
        f.root.path().to_string_lossy(),
    )
    .unwrap();
    let apply = crate::internal::ai::capture::catalog::CaptureCatalogApplyRequest::new(
        f.scope.clone(),
        session,
        action.clone(),
        mutation,
    )
    .unwrap();
    let catalog = crate::internal::ai::capture::catalog::CaptureCatalogStore::new(f.db.clone());
    catalog.apply(&apply).await.unwrap();
    let policy = crate::internal::ai::capture::finalizer::CaptureFinalizePolicy::new(
        None,
        crate::internal::ai::capture::finalizer::CaptureFinalizeMode::Deferrable,
        action.action_key(),
    )
    .unwrap();
    let finalizer =
        crate::internal::ai::capture::catalog::CaptureCatalogFinalizeRequest::from_apply(
            &apply,
            policy,
            marker_generation.clone(),
            Some(binding.source_commitment.clone()),
            1,
            crate::internal::ai::capture::finalizer::FinalizeCheckpointProgress::NotStarted,
        )
        .unwrap();
    assert!(matches!(
        catalog.finalize(&finalizer).await.unwrap(),
        crate::internal::ai::capture::catalog::CaptureCatalogFinalizeResult::Pending { .. }
    ));
    if exhaust_attempts {
        for attempt in 2..=crate::internal::ai::capture::finalizer::MAX_FINALIZE_ATTEMPTS + 1 {
            let retry =
                crate::internal::ai::capture::catalog::CaptureCatalogFinalizeRequest::from_apply(
                    &apply,
                    crate::internal::ai::capture::finalizer::CaptureFinalizePolicy::new(
                        None,
                        crate::internal::ai::capture::finalizer::CaptureFinalizeMode::Deferrable,
                        action.action_key(),
                    )
                    .unwrap(),
                    binding.marker_generation.clone(),
                    Some(binding.source_commitment.clone()),
                    i64::from(attempt),
                    crate::internal::ai::capture::finalizer::FinalizeCheckpointProgress::NotStarted,
                )
                .unwrap();
            let result = catalog.finalize(&retry).await.unwrap();
            if attempt == crate::internal::ai::capture::finalizer::MAX_FINALIZE_ATTEMPTS + 1 {
                assert!(matches!(
                    result,
                    crate::internal::ai::capture::catalog::CaptureCatalogFinalizeResult::Quarantined { .. }
                ));
            } else {
                assert!(matches!(
                    result,
                    crate::internal::ai::capture::catalog::CaptureCatalogFinalizeResult::Pending { .. }
                ));
            }
        }
    }

    let now_millis = if exhaust_attempts {
        1 + i64::from(crate::internal::ai::capture::finalizer::MAX_FINALIZE_ATTEMPTS)
    } else if manual {
        1 + crate::internal::ai::capture::finalizer::MAX_FINALIZE_WINDOW_MILLIS + 1
    } else {
        2
    };
    let recovery = catalog
        .pending_finalizer_recoveries_for_doctor(now_millis)
        .await
        .unwrap()
        .recoveries
        .into_iter()
        .find(|recovery| recovery.checkpoint_id() == checkpoint_id)
        .unwrap();
    assert_eq!(recovery.budget_exhausted(), manual);
    assert!(recovery.artifact_present());
    let before_repair =
        f.db.query_one_raw(Statement::from_sql_and_values(
            f.db.get_database_backend(),
            "SELECT metadata_json, sync_revision FROM agent_session WHERE session_id = ?",
            [PK.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    let before_metadata = before_repair
        .try_get_by::<String, _>("metadata_json")
        .unwrap();
    let before_revision = before_repair.try_get_by::<i64, _>("sync_revision").unwrap();
    if manual && !through_doctor {
        assert_eq!(
            catalog
                .quarantine_exhausted_pending_finalizer(&recovery, now_millis)
                .await
                .unwrap(),
            crate::internal::ai::capture::catalog::CaptureCatalogFinalizerRecoveryResult::Quarantined
        );
        let after_quarantine =
            f.db.query_one_raw(Statement::from_sql_and_values(
                f.db.get_database_backend(),
                "SELECT metadata_json, sync_revision FROM agent_session WHERE session_id = ?",
                [PK.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after_quarantine
                .try_get_by::<String, _>("metadata_json")
                .unwrap(),
            before_metadata
        );
        assert_eq!(
            after_quarantine
                .try_get_by::<i64, _>("sync_revision")
                .unwrap(),
            before_revision
        );
        assert_eq!(
            crate::internal::ai::capture::pending::header_for_checkpoint(
                &f.db,
                &f.scope.repo_id,
                &checkpoint_id,
            )
            .await
            .unwrap()
            .unwrap()
            .1,
            MetadataScope::AgentCaptureQuarantine
        );
    }
    drop(artifact);

    std::fs::remove_file(f.root.path().join("provider-source.jsonl")).unwrap();
    f.db.execute_unprepared("VACUUM").await.unwrap();
    let helper = crate::utils::test::real_libra_helper_binary();
    assert!(helper.is_file(), "built Libra helper is unavailable");
    // The proof is that one audited replay completes. The full lib suite
    // can starve the checkpoint write until a 10 s budget elapses before
    // the write begins, so the harness budget is wider than that floor.
    let deadline = crate::internal::ai::capture_scope::CaptureCommitDeadline::from_budget(
        Duration::from_secs(60),
    )
    .unwrap();
    let retained_v2 = if reasoning_v2 {
        let header = header_for_checkpoint(&f.db, &f.scope.repo_id, &checkpoint_id)
            .await
            .unwrap()
            .expect("signed v2 recovery artifact remains indexed");
        assert!(!header.0.manual_attempted);
        let chunks = load_chunks(&f.db, &header.0).await.unwrap();
        assert_eq!(Some(chunks.as_slice()), expected_v2_bytes.as_deref());
        let pending_count = f.count(MetadataScope::AgentCapturePending).await;
        let quarantine_count = f.count(MetadataScope::AgentCaptureQuarantine).await;
        assert_eq!(pending_count, usize::from(!manual || through_doctor));
        assert_eq!(quarantine_count, usize::from(manual && !through_doctor));
        Some((
            chunks,
            header,
            f.count(MetadataScope::AgentCaptureSessionAlias).await,
            claim_snapshot(&f).await,
            pending_count,
            quarantine_count,
        ))
    } else {
        None
    };
    if let Some(doctor_driver) = doctor {
        let _cwd = crate::utils::test::ChangeDirGuard::new(f.root.path());
        let report = crate::internal::ai::authorized_read::with_test_helper_program(
            helper,
            doctor_driver.scan(&f.db),
        )
        .await;
        let expired_finding = report["findings"]
            .as_array()
            .and_then(|findings| {
                findings
                    .iter()
                    .find(|finding| finding["inconsistency_type"] == "expired_inflight_marker")
            })
            .expect("doctor classifies the authenticated expired finalizer");
        if let Some((before_chunks, before_header, before_aliases, before_claim, _, _)) =
            retained_v2.as_ref()
        {
            assert_eq!(expired_finding["repaired"], false);
            assert_eq!(expired_finding["manual_required"], true);
            let detail = expired_finding["detail"]
                .as_str()
                .expect("doctor finding has operator-facing detail");
            assert!(detail.contains(
                "authenticated artifact replay was refused or failed closed; manual recovery is required"
            ));
            assert!(!detail.contains("OG17_PRIVATE_PENDING_V2_CANARY"));
            let after_header = header_for_checkpoint(&f.db, &f.scope.repo_id, &checkpoint_id)
                .await
                .unwrap()
                .expect("doctor must retain signed v2 header");
            assert!(
                after_header.0 == before_header.0,
                "doctor changed signed v2 header"
            );
            assert_eq!(after_header.1, MetadataScope::AgentCaptureQuarantine);
            assert!(!after_header.0.manual_attempted);
            assert_eq!(
                load_chunks(&f.db, &after_header.0).await.unwrap(),
                *before_chunks
            );
            assert_eq!(f.count(MetadataScope::AgentCapturePending).await, 0);
            assert_eq!(f.count(MetadataScope::AgentCaptureQuarantine).await, 1);
            assert_eq!(
                f.count(MetadataScope::AgentCaptureSessionAlias).await,
                *before_aliases
            );
            assert_eq!(&claim_snapshot(&f).await, before_claim);
            let after_session = f
                .db
                .query_one_raw(Statement::from_sql_and_values(
                    f.db.get_database_backend(),
                    "SELECT metadata_json, sync_revision, state FROM agent_session WHERE session_id = ?",
                    [PK.into()],
                ))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                after_session
                    .try_get_by::<String, _>("metadata_json")
                    .unwrap(),
                before_metadata
            );
            assert_eq!(
                after_session.try_get_by::<i64, _>("sync_revision").unwrap(),
                before_revision
            );
            assert_eq!(
                after_session.try_get_by::<String, _>("state").unwrap(),
                "active"
            );
            return;
        }
        assert!(
            expired_finding["repaired"].as_bool().unwrap_or(false),
            "doctor did not repair the expired authenticated finalizer: {expired_finding}"
        );
    } else {
        let result = crate::internal::ai::authorized_read::with_test_helper_program(
            helper,
            crate::internal::ai::capture::recovery::replay_for_doctor(
                crate::internal::ai::capture::recovery::DoctorReplayRequest {
                    conn: &f.db,
                    recovery: &recovery,
                    storage: &f.storage,
                    root: f.root.path(),
                    repo_path: &f.storage,
                    now_millis,
                    deadline,
                    manual,
                },
            ),
        )
        .await
        .unwrap();
        if let Some((
            before_chunks,
            before_header,
            before_aliases,
            before_claim,
            pending_count,
            quarantine_count,
        )) = retained_v2
        {
            assert_eq!(
                result,
                crate::internal::ai::capture::recovery::ArtifactRecoveryOutcome::ManualRequired,
                "inconsistent synthetic v2 membership remains closed"
            );
            let after_header = header_for_checkpoint(&f.db, &f.scope.repo_id, &checkpoint_id)
                .await
                .unwrap()
                .expect("driver must retain signed v2 header");
            assert!(
                after_header == before_header,
                "driver changed signed v2 header"
            );
            assert!(!after_header.0.manual_attempted);
            assert_eq!(
                load_chunks(&f.db, &after_header.0).await.unwrap(),
                before_chunks
            );
            assert_eq!(
                f.count(MetadataScope::AgentCaptureSessionAlias).await,
                before_aliases
            );
            assert_eq!(
                f.count(MetadataScope::AgentCapturePending).await,
                pending_count
            );
            assert_eq!(
                f.count(MetadataScope::AgentCaptureQuarantine).await,
                quarantine_count
            );
            assert_eq!(claim_snapshot(&f).await, before_claim);
            let after_session = f
                .db
                .query_one_raw(Statement::from_sql_and_values(
                    f.db.get_database_backend(),
                    "SELECT metadata_json, sync_revision, state FROM agent_session WHERE session_id = ?",
                    [PK.into()],
                ))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                after_session
                    .try_get_by::<String, _>("metadata_json")
                    .unwrap(),
                before_metadata,
                "driver must retain terminal receipt ledger"
            );
            assert_eq!(
                after_session.try_get_by::<i64, _>("sync_revision").unwrap(),
                before_revision
            );
            assert_eq!(
                after_session.try_get_by::<String, _>("state").unwrap(),
                "active"
            );
            return;
        }
        assert_eq!(
            result,
            crate::internal::ai::capture::recovery::ArtifactRecoveryOutcome::Completed
        );
    }
    let row =
        f.db.query_one_raw(Statement::from_sql_and_values(
            f.db.get_database_backend(),
            "SELECT state, stopped_at, sync_revision FROM agent_session WHERE session_id = ?",
            [PK.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get_by::<String, _>("state").unwrap(), "stopped");
    assert_eq!(
        row.try_get_by::<Option<i64>, _>("stopped_at").unwrap(),
        Some(1_700_000_000)
    );
    assert_eq!(row.try_get_by::<i64, _>("sync_revision").unwrap(), 3);
    assert!(
        crate::internal::ai::capture::pending::header_for_checkpoint(
            &f.db,
            &f.scope.repo_id,
            &checkpoint_id,
        )
        .await
        .unwrap()
        .is_none(),
        "successful strict completion removes the owned recovery artifact"
    );
    assert_ne!(alias, PK);
}

pub async fn run_pending_snapshot_survives_marker_expiry_and_gc(
    exact_test_name: &str,
    gc: &dyn GcReachableDriver,
) {
    use std::{collections::HashSet, sync::Arc};

    use git_internal::{
        hash::HashKind,
        internal::object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            signature::Signature,
            tree::{Tree, TreeItem, TreeItemMode},
        },
    };

    use crate::{
        internal::ai::{
            history::{
                HistoryManager, list_all_traces_inflight_markers, list_live_traces_inflight_markers,
            },
            traces::{TracesInflightMarker, write_traces_inflight_marker},
        },
        utils::{client_storage::ClientStorage, storage::local::LocalStorage},
    };

    const CHILD: &str = "LIBRA_ACF10_MARKER_GC_FIXTURE_CHILD";
    const COMPLETE: &str = "ACF10_MARKER_GC_CHILD_ASSERTIONS_COMPLETE";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        // Object GC loads commits/trees from the process cwd. Run this
        // fixture in an isolated child instead of moving the shared test
        // process's cwd, environment, or hash-kind state.
        let root = tempfile::Builder::new()
            .prefix("libra-acf10-marker-gc-")
            .tempdir()
            .unwrap();
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .args(["--exact", exact_test_name, "--nocapture"])
            .current_dir(root.path())
            .env(CHILD, "1")
            .env("LIBRA_TEST", "1")
            .env("TMPDIR", root.path())
            .env("TMP", root.path())
            .env("TEMP", root.path())
            .env(
                "LIBRA_CONFIG_GLOBAL_DB",
                root.path().join("global-config.db"),
            )
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                root.path().join("system-config.db"),
            )
            .kill_on_drop(true);
        // Keep cargo's enlarged test stack; debug async fixtures need it.
        if let Some(stack) = std::env::var_os("RUST_MIN_STACK") {
            command.env("RUST_MIN_STACK", stack);
        }
        let output = tokio::time::timeout(Duration::from_secs(120), command.output())
            .await
            .expect("isolated marker/GC fixture must finish within its test timeout")
            .unwrap();
        assert!(
            output.status.success(),
            "isolated marker/GC fixture failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line == COMPLETE),
            "a successful child exit without the final assertion receipt is not GC evidence"
        );
        return;
    }

    let root = std::env::current_dir().unwrap();
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("libra-acf10-marker-gc-")
    );
    let f = Fixture::new_at(FixtureRoot::ChildCwd(root)).await;
    let objects = f.storage.join("objects");
    let storage = ClientStorage::try_init(objects.clone()).expect("storage");
    let blob =
        Blob::from_content_with_kind(HashKind::Sha1, "parent graph held by recovery").unwrap();
    let canary =
        Blob::from_content_with_kind(HashKind::Sha1, "unrooted object stays collectable").unwrap();
    let tree = Tree::from_tree_items_with_kind(
        HashKind::Sha1,
        vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "parent.txt".into(),
        )],
    )
    .unwrap();
    let author =
        Signature::from_data(b"author t <t@example.com> 1000000000 +0000".to_vec()).unwrap();
    let committer =
        Signature::from_data(b"committer t <t@example.com> 1000000000 +0000".to_vec()).unwrap();
    let parent = Commit::new_with_kind(
        HashKind::Sha1,
        author,
        committer,
        tree.id,
        vec![],
        "recovery parent",
    )
    .unwrap();
    for blob in [&blob, &canary] {
        storage
            .put(&blob.id, &blob.to_data().unwrap(), blob.get_type())
            .unwrap();
    }
    storage
        .put(&tree.id, &tree.to_data().unwrap(), tree.get_type())
        .unwrap();
    storage
        .put(&parent.id, &parent.to_data().unwrap(), parent.get_type())
        .unwrap();

    // A real writer marker for this exact artifact checkpoint, already
    // past its TTL, with the generation the artifact binding retains.
    let checkpoint_id = Uuid::new_v4().to_string();
    let marker = TracesInflightMarker::new(PK, &checkpoint_id, 1);
    let (artifact, _) = f
        .artifact_with_terminal_binding(
            None,
            Some(TerminalArtifactBinding {
                event_id: Uuid::new_v4(),
                checkpoint_id: checkpoint_id.clone(),
                action_key: "action-1".into(),
                receipt_key: "receipt-1".into(),
                marker_generation: marker.generation.clone().unwrap(),
                parent_commit: Some(parent.id.to_string()),
                reserved_revision: 1,
            }),
        )
        .await;
    f.persist(&artifact).await;
    async fn private_rows(f: &Fixture) -> Vec<Vec<String>> {
        f.db.query_all_raw(Statement::from_string(
            f.db.get_database_backend(),
            "SELECT scope, target, key, hex(CAST(value AS BLOB)) AS v, value_type,
               created_at, updated_at FROM metadata_kv WHERE scope IN (
               'agent_capture_pending', 'agent_capture_quarantine',
               'agent_capture_pending_chunk', 'agent_capture_session_alias')
             ORDER BY scope, key"
                .to_owned(),
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            [
                "scope",
                "target",
                "key",
                "v",
                "value_type",
                "created_at",
                "updated_at",
            ]
            .into_iter()
            .map(|field| row.try_get_by::<String, _>(field).unwrap())
            .collect()
        })
        .collect()
    }
    let before = private_rows(&f).await;
    assert_eq!(
        before.len(),
        2 + artifact.header.chunks,
        "header, its chunks and the alias"
    );
    write_traces_inflight_marker(&f.db, &marker).await.unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    assert!(
        list_live_traces_inflight_markers(&f.db, now)
            .await
            .unwrap()
            .is_empty(),
        "the marker is expired, so it no longer protects the attempt"
    );
    assert_eq!(
        list_all_traces_inflight_markers(&f.db).await.unwrap().len(),
        1
    );

    // Production doctor expired-marker retirement.
    let history = HistoryManager::new_with_ref(
        Arc::new(ClientStorage::from_test_storage(
            Arc::new(LocalStorage::try_new(objects.clone()).expect("storage")),
            objects,
        )),
        f.storage.clone(),
        Arc::new(f.db.clone()),
        "libra/traces",
    );
    assert!(
        history
            .repair_expired_traces_inflight_marker_for_test(PK, &checkpoint_id, now)
            .await
            .unwrap(),
        "doctor must retire the expired marker"
    );
    assert!(
        list_all_traces_inflight_markers(&f.db)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(private_rows(&f).await, before);

    // Production object-GC root collection: with no refs, the artifact's
    // parent proof alone keeps that graph alive; the canary is collectable.
    let reachable = gc.collect_reachable(&storage, &f.db).await;
    assert_eq!(reachable, HashSet::from([parent.id, tree.id, blob.id]));
    assert!(!reachable.contains(&canary.id));
    assert_eq!(private_rows(&f).await, before);
    assert_eq!(
        gc_parent_roots(&f.db).await.unwrap(),
        vec![parent.id.to_string()]
    );
    assert_eq!(
        load_chunks(&f.db, &artifact.header).await.unwrap(),
        artifact.bytes
    );
    println!("\n{COMPLETE}");
}
