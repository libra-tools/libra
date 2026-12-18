//! Storage backend abstraction, dual-store implementations, capture queue, and migration engine.

pub use libra_core::storage::*;
#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
pub use libra_migrate::storage::migrate;
#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
pub use migrate::{
    BoundedSpoolJson, BoundedSpoolText, CAPTURE_SPOOL_CONSUMER_LOCK_FILE,
    CAPTURE_SPOOL_TMP_MAX_AGE, ConfigMigrationDirection, ConfigMigrationReport,
    CrossStoreIntentReplayReport, FORWARD_MIGRATION_EXTRA_HEAP_BUDGET_BYTES,
    FORWARD_MIGRATION_MAX_SINGLE_ROW_BYTES, FORWARD_MIGRATION_QUEUE_INGEST_BATCH_ITEMS,
    FORWARD_MIGRATION_REDB_CACHE_BYTES, FORWARD_MIGRATION_STREAM_BATCH_MAX_BYTES,
    FORWARD_MIGRATION_STREAM_BATCH_ROWS, ForwardPhase1BackupReport, ForwardPhase1ExportReport,
    ForwardPhase1Locks, ForwardPhase1Prepared, ForwardPhase1QuiesceGuard,
    ForwardPhase1QuiesceStage, ForwardPhase1VerificationReport, ForwardPhase2FencedState,
    ForwardPhase2FinalizedReport, ForwardPhase2ResumeReport, ForwardPhase2SpoolFenceReceipt,
    ForwardSourceRecoveryState, LEGACY_CAPTURE_SQLITE_REL_PATH, LEGACY_INLINE_CAPTURE_TABLES,
    LegacyRepositoryLayout, MAX_SPOOL_RETAINED_JSON_BYTES, MAX_SPOOL_RETAINED_META_STR_BYTES,
    MAX_SPOOL_RETAINED_TEXT_BYTES, MIGRATED_SPOOL_ENVELOPE_CHUNKS_TABLE,
    MIGRATED_SPOOL_RECEIPTS_TABLE, MIGRATION_LOCK_FILE, MigrationDryRunReport,
    MigrationDryRunTableStat, Phase1DurabilityOp, Phase1DurabilityOpKind, Phase1DurabilityReceipt,
    Phase1PendingCleanup, Phase2DurabilityOp, Phase2DurabilityOpKind, Phase2DurabilityReceipt,
    QueueBackupFileReceipt, QueueBackupReport, QueueDirectIngestReport,
    QuiescedRepositoryRedbSources, QuiescedRepositorySqliteSources, QuiescedSqliteConnection,
    REDB_BACKUP_SUBDIR, ReconstructedSpoolEnvelope, RedbFileBackupReceipt,
    ReversePhase1BackupReport, ReversePhase1ExportReport, ReversePhase1Locks,
    ReversePhase1Prepared, ReversePhase1QuiesceGuard, ReversePhase1QuiesceStage,
    ReversePhase1VerificationReport, ReversePhase2FencedState, ReversePhase2FinalizedReport,
    ReversePhase2ResumeReport, ReversePhase2TombstoneReceipt, ReverseRecoveryRedbState,
    SQLITE_BACKUP_SUBDIR, SpoolBackupFileReceipt, SpoolBackupReport, SpoolChildHintsReceipt,
    SpoolDirectIngestEventReceipt, SpoolDirectIngestReport, SpoolToolLinkReceipt,
    SqliteFenceReceipt, SqliteQuiesceStage, SqliteVacuumBackupReceipt,
    backup_capture_spool_inplace, canonical_redb_backup_rel_dir, canonical_sqlite_backup_rel_dir,
    capture_queue_append_lock_path, capture_queue_dir_path, capture_queue_writer_lock_path,
    capture_redb_path, capture_redb_tmp_path, capture_spool_capacity_lock_path,
    capture_spool_consumer_lock_path, capture_spool_dir_path, capture_spool_tmp_dir_path,
    capture_sqlite_db_path, capture_sqlite_tmp_path,
    compute_capture_queue_manifest_sha256_readonly, compute_sqlite_source_logical_sha256,
    create_forward_phase1_lock_safe_backups, create_reverse_phase1_backups,
    dry_run_config_scope_migration, dry_run_repository_migration, execute_forward_migration,
    execute_forward_migration_for_role, execute_forward_phase2_fence_and_unlink,
    execute_reverse_migration, execute_reverse_migration_for_role,
    execute_reverse_phase2_fence_and_unlink, export_forward_phase1_to_redb_tmp,
    export_reverse_phase1_to_sqlite_tmp, finalize_forward_phase2_spool_tombstones_and_manifest,
    finalize_reverse_phase2_publish_and_unfence, git_redb_path, git_redb_tmp_path,
    git_sqlite_db_path, git_sqlite_tmp_path, inspect_legacy_repository_layout,
    install_reverse_phase2_queue_and_spool_tombstones, list_pending_checkpoint_spool_receipts,
    migrate_config_scope, migrate_global_config, migrate_system_config, migration_lock_path,
    prepare_forward_phase1, prepare_forward_phase1_for_role,
    prepare_forward_phase1_for_role_with_recovery, prepare_reverse_phase1,
    prepare_reverse_phase1_for_role, quiesce_forward_repository_phase1,
    quiesce_forward_repository_sqlite_sources, quiesce_reverse_repository_phase1,
    quiesce_reverse_repository_phase1_for_role, quiesce_sqlite_source,
    read_migrated_spool_receipts_for_session, reconstruct_spool_replay_envelope,
    reconstruct_spool_replay_envelope_lossless, redb_backup_capture_queue_dir_path,
    redb_backup_capture_redb_path, redb_backup_dir_path, redb_backup_git_redb_path,
    resume_config_scope_migration, resume_forward_migration, resume_forward_migration_for_role,
    resume_forward_phase2, resume_reverse_migration, resume_reverse_migration_for_role,
    sqlite_backup_capture_db_path, sqlite_backup_capture_spool_dir_path, sqlite_backup_dir_path,
    sqlite_backup_git_db_path, stream_migrated_spool_envelope_to_writer,
    vacuum_into_lock_safe_backup, validate_any_migration_role, validate_forward_migration_role,
    verify_forward_phase1_redb_tmp, verify_reverse_phase1_sqlite_tmp,
};

#[cfg(all(test, feature = "storage-queue"))]
mod queue_legacy_spool_tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{
        CAPTURE_SPOOL_TOMBSTONE_SENTINEL, SpoolTombstoneOutcome, init_redb_capture_spool_tombstones,
    };

    #[test]
    fn redb_capture_spool_tombstones_block_legacy_sqlite_spool_publish() {
        let repo = tempdir().expect("create repo for spool tombstone AC5 test");
        let report =
            init_redb_capture_spool_tombstones(repo.path()).expect("install spool tombstones");
        assert_eq!(report.outcome, SpoolTombstoneOutcome::InstalledFresh);

        let legacy_err = crate::internal::ai::capture::spool::publish(
            repo.path(),
            false,
            "legacy-sqlite-hook-key",
            b"{\"event\":\"SessionEnd\"}",
            None,
        )
        .expect_err("AC5: legacy spool.rs ensure_spool must fail closed against 0400 tombstones");
        assert!(
            legacy_err
                .to_string()
                .contains("capture queue directory is not a private directory"),
            "AC5: unexpected legacy ensure_spool error: {legacy_err:#}"
        );

        for tomb in [
            &report.paths.tmp,
            &report.paths.ready,
            &report.paths.quarantine,
        ] {
            let meta = fs::symlink_metadata(tomb).expect("tombstone still present");
            assert!(meta.is_file() && !meta.is_dir());
            assert_eq!(
                fs::read(tomb).expect("tombstone bytes preserved"),
                CAPTURE_SPOOL_TOMBSTONE_SENTINEL
            );
        }
    }
}
