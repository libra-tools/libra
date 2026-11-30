//! Root-level unit tests relocated from `crates/libra-ai` because they exercise
//! root CLI dispatch (`crate::cli::parse_async`), `command::agent::doctor`, or
//! `command::maintenance`.

#[cfg(unix)]
mod pending_root_tests {
    use std::{collections::HashSet, time::Duration};

    use git_internal::hash::ObjectHash;
    use sea_orm::DatabaseConnection;

    use crate::{
        internal::ai::capture::pending::root_test_drivers::{
            self, DoctorScanDriver, GcReachableDriver,
        },
        utils::client_storage::ClientStorage,
    };

    struct RootDoctorScan;

    #[async_trait::async_trait]
    impl DoctorScanDriver for RootDoctorScan {
        async fn scan(&self, conn: &DatabaseConnection) -> serde_json::Value {
            crate::command::agent::scan_checkpoint_store_with_replay_budget_for_test(
                conn,
                true,
                true,
                Duration::from_secs(30),
            )
            .await
            .unwrap()
        }
    }

    struct RootGcReachable;

    #[async_trait::async_trait]
    impl GcReachableDriver for RootGcReachable {
        async fn collect_reachable(
            &self,
            storage: &ClientStorage,
            conn: &DatabaseConnection,
        ) -> HashSet<ObjectHash> {
            crate::command::maintenance::collect_reachable_objects_with_conn(storage, conn)
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn doctor_replays_expired_authenticated_artifact_once() {
        root_test_drivers::replay_resolves_alias_after_vacuum_and_source_removal_inner(
            true,
            false,
            Some(&RootDoctorScan),
            false,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn reasoning_pending_doctor_retains_unsupported_v2() {
        root_test_drivers::replay_resolves_alias_after_vacuum_and_source_removal_inner(
            true,
            false,
            Some(&RootDoctorScan),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn pending_snapshot_survives_marker_expiry_and_gc() {
        root_test_drivers::run_pending_snapshot_survives_marker_expiry_and_gc(
            "internal::ai_root_tests::pending_root_tests::pending_snapshot_survives_marker_expiry_and_gc",
            &RootGcReachable,
        )
        .await;
    }
}

#[cfg(feature = "storage-redb")]
mod queue_drain_root_tests {
    use serde_json::json;

    use crate::{
        internal::ai::{
            capture::{
                ingress::{CaptureIngressCommand, CaptureIngressOutcome, CaptureRuntimeScope},
                live::new_ingest_span,
                live_pipeline::ingest_agent_traces,
            },
            hooks::{
                lifecycle::LifecycleEventKind, provider::ProviderHookCommand,
                providers::claude_provider,
            },
            observed_agents::live_capture::LiveCaptureBinding,
        },
        storage::{
            CaptureQueueLane, CaptureSessionState,
            queue::{CaptureQueuePaths, read_converged_lane_tail_meta},
            runtime::{init_redb_repository_storage, open_capture_store_read_only},
        },
    };

    struct Rb29CwdGuard(std::path::PathBuf);

    impl Rb29CwdGuard {
        fn enter(path: &std::path::Path) -> Self {
            let prior = std::env::current_dir().expect("read prior cwd");
            std::env::set_current_dir(path).expect("switch cwd into test repo");
            Self(prior)
        }
    }

    impl Drop for Rb29CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    fn rb29_lower_claude_hook_command(
        repo_root: &std::path::Path,
        storage: &std::path::Path,
        event_name: &str,
        session_id: &str,
        verb: ProviderHookCommand,
        kind: LifecycleEventKind,
    ) -> Box<CaptureIngressCommand> {
        let worktree = repo_root
            .to_str()
            .expect("worktree path is utf-8")
            .to_string();
        let payload = serde_json::to_vec(&json!({
            "hook_event_name": event_name,
            "session_id": session_id,
            "cwd": worktree,
        }))
        .expect("serialize hook payload");
        let outcome = CaptureIngressCommand::from_payload_with_test_scope(
            &payload,
            verb,
            kind,
            claude_provider(),
            None,
            worktree.clone(),
            [0xB7; 32],
            CaptureRuntimeScope::new(storage.to_path_buf(), repo_root.to_path_buf()),
        )
        .expect("lower hook payload");
        match outcome {
            CaptureIngressOutcome::Command(command) => command,
            _ => panic!("expected lowered capture command"),
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_only_feature_implies_queue_hook_to_capture_e2e() {
        let repo = tempfile::tempdir().expect("pure-redb repo tempdir");
        let storage = repo.path().join(".libra");
        let paths = init_redb_repository_storage(&storage)
            .await
            .expect("init redb repository storage");
        let queue_paths = CaptureQueuePaths::from_storage_dir(&storage);
        let capture_bytes_before_hooks =
            std::fs::read(&paths.capture_db_path).expect("snapshot capture.redb before hooks");

        // AC2: Realtime hooks write ONLY to `capture-queue/{priority,normal}/`
        // and NEVER open or modify `capture.redb` directly.
        let binding = LiveCaptureBinding::resolve(claude_provider());
        let normal_cmd = rb29_lower_claude_hook_command(
            repo.path(),
            &storage,
            "SessionStart",
            "S-rb29-pure-norm",
            ProviderHookCommand::SessionStart,
            LifecycleEventKind::SessionStart,
        );
        let normal_span = new_ingest_span(normal_cmd.hook_command(), claude_provider());
        ingest_agent_traces(normal_cmd, binding, &normal_span)
            .await
            .expect("pure-redb SessionStart hook queues into normal/");

        let priority_cmd = rb29_lower_claude_hook_command(
            repo.path(),
            &storage,
            "SessionEnd",
            "S-rb29-pure-prio",
            ProviderHookCommand::SessionEnd,
            LifecycleEventKind::SessionEnd,
        );
        let priority_span = new_ingest_span(priority_cmd.hook_command(), claude_provider());
        ingest_agent_traces(priority_cmd, binding, &priority_span)
            .await
            .expect("pure-redb SessionEnd hook queues into priority/");

        assert_eq!(
            std::fs::read(&paths.capture_db_path).expect("re-read capture.redb after hooks"),
            capture_bytes_before_hooks,
            "AC2: realtime hooks must never open or mutate capture.redb directly"
        );
        let prio_meta =
            read_converged_lane_tail_meta(&queue_paths.priority).expect("read priority meta");
        let norm_meta =
            read_converged_lane_tail_meta(&queue_paths.normal).expect("read normal meta");
        assert!(prio_meta.committed_len > 0);
        assert!(norm_meta.committed_len > 0);
        assert!(
            !storage.join("libra.db").exists(),
            "pure-redb hook must never create libra.db"
        );
        assert!(
            !storage.join("private").join("capture.db").exists(),
            "pure-redb hook must never create capture.db"
        );

        // AC3: `libra __capture-queue-drain` drains both channels losslessly into `capture.redb`.
        let _cwd = Rb29CwdGuard::enter(repo.path());
        crate::cli::parse_async(Some(&[
            "libra",
            crate::internal::ai::capture::spool::QUEUE_DRAIN_ARG,
        ]))
        .await
        .expect("AC3: hidden `libra __capture-queue-drain` must succeed under pure storage-redb");

        let capture = open_capture_store_read_only(&storage)
            .await
            .expect("open capture.redb read-only after drain");
        let prio_session = capture
            .get_session("claude_code__S-rb29-pure-prio")
            .await
            .expect("query priority session")
            .expect("priority session must be persisted in capture.redb");
        assert_eq!(prio_session.state, CaptureSessionState::Stopped);
        let norm_session = capture
            .get_session("claude_code__S-rb29-pure-norm")
            .await
            .expect("query normal session")
            .expect("normal session must be persisted in capture.redb");
        assert_eq!(norm_session.state, CaptureSessionState::Active);
        assert_eq!(
            capture
                .get_queue_highwater(CaptureQueueLane::Priority)
                .await
                .expect("read priority highwater")
                .byte_offset,
            prio_meta.committed_len
        );
        assert_eq!(
            capture
                .get_queue_highwater(CaptureQueueLane::Normal)
                .await
                .expect("read normal highwater")
                .byte_offset,
            norm_meta.committed_len
        );
    }
}
