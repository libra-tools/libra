//! Storage backend abstraction, dual-store implementations, and capture queue.
//!
//! Track A modules live exclusively under `src/storage/` so storage work stays
//! isolated from business commands until Track B atomic integration.

#[cfg(not(any(feature = "storage-sqlite", feature = "storage-redb")))]
compile_error!(
    "At least one storage backend feature (`storage-sqlite` or `storage-redb`) must be enabled."
);

#[cfg(feature = "storage-redb")]
const _: () = assert!(
    cfg!(feature = "storage-queue"),
    "Enabling `storage-redb` must implicitly enable `storage-queue`."
);

#[cfg(all(feature = "redb-default", not(feature = "storage-redb")))]
compile_error!("redb-default requires storage-redb");

pub mod backend;
pub mod capture_origin;
pub mod capture_store;
#[cfg(any(feature = "storage-redb", feature = "storage-queue"))]
pub mod codec;
pub mod config_store;
#[cfg(feature = "storage-redb")]
pub mod cross_store;
pub mod error;
pub mod git_state_store;
pub mod git_store;
pub mod manifest;
#[cfg(feature = "storage-redb")]
pub mod meta;
#[cfg(feature = "storage-redb")]
pub mod opener;
#[cfg(feature = "storage-queue")]
pub mod queue;
#[cfg(feature = "storage-redb")]
pub mod redb;
pub mod role;
pub mod runtime;
#[cfg(feature = "storage-sqlite")]
pub mod sqlite;

pub use backend::{
    LIBRA_STORAGE_BACKEND_ENV, REDB_RUNTIME_UNLOCKED, StorageBackendKind,
    assert_redb_runtime_unlocked,
};
#[cfg(feature = "storage-redb")]
pub use capture_store::RedbCaptureStore;
#[cfg(feature = "storage-sqlite")]
pub use capture_store::SqliteCaptureStore;
pub use capture_store::{
    AgentAuditLogRecord, AgentBridgeCheckpointRecord, AgentBridgeEventRecord,
    AgentBridgeLinkRecord, AgentBridgeOperationRecord, AgentBridgeSessionRecord, AgentBridgeStore,
    AgentCaptureCloudBaseRecord, AgentCaptureIncarnationRecord, AgentCheckpointMemoryRecord,
    AgentCheckpointPruneTombstoneRecord, AgentCheckpointRecord, AgentCoverageClaimRecord,
    AgentCoverageConflictRecord, AgentCoverageRevisionRecord, AgentExportJobRecord,
    AgentImportIdentityRecord, AgentImportTombstoneRecord, AgentSessionCommitRecord,
    AgentSessionMemoryRecord, AgentSessionRecord, AgentSubagentContentClaimRecord,
    AgentSubagentContentRevisionRecord, AgentSubagentLinkRecord, AgentUsageStatsRecord,
    AgentWorkspaceScopeAuditRecord, BRIDGE_SOURCE_DEEPSEEK_HARNESS, BridgeEventAppendInput,
    BridgeEventAppendOutcome, BridgeEventStatus, BridgeLinkSourceType, BridgeLinkWrite,
    BridgeOperationStatus, BridgeSessionOpenInput, BridgeSessionState,
    CAPTURE_APPEND_ONLY_ERROR_PREFIX, CAPTURE_INTERNAL_META_AND_QUEUE_TABLES,
    CAPTURE_SECONDARY_INDEX_TABLES, CAPTURE_SECURITY_OWNER_ERROR_PREFIX,
    CAPTURE_SECURITY_SYMLINK_ERROR_PREFIX, CAPTURE_SOURCE_NAMESPACE_LEN, CAPTURE_SOURCE_TABLES,
    CAPTURE_SOURCE_TABLES_COUNT, CAPTURE_TOMBSTONE_ERROR_PREFIX, CaptureAgentKind,
    CaptureBatchItem, CaptureBatchOutcome, CaptureBatchPayload, CaptureCatalogCopyReceiptRecord,
    CaptureCheckpointScope, CaptureCompleteness, CaptureCoverageClaimState, CaptureExportJobState,
    CaptureHashKind, CaptureImportIdentityState, CaptureQueueHighwater, CaptureQueueLane,
    CaptureSchemaVersionRecord, CaptureScopeState, CaptureSessionState, CaptureSourceChannel,
    CaptureStore, CaptureSubagentClaimState, CaptureSubagentLinkState,
    CaptureSubagentSourceChannel, MAX_BRIDGE_EVENT_PAYLOAD_BYTES, MAX_CAPTURE_DEDUP_KEY_BYTES,
    WORKSPACE_SCOPE_AUDIT_ACTION, capture_declared_non_source_tables, capture_sha256_hex,
    capture_source_tables_from_sql, invert_capture_timestamp, is_capture_append_only_error,
    is_capture_owner_mismatch_error, is_capture_symlink_rejected_error, is_capture_tombstone_error,
};
#[cfg(unix)]
pub use capture_store::{CAPTURE_DB_FILE_MODE, CAPTURE_PRIVATE_DIR_MODE};
pub use config_store::{
    CONFIG_FORMAT_MANIFEST_FILE, CONFIG_FORMAT_MANIFEST_VERSION, CONFIG_MIGRATION_LOCK_FILE,
    CONFIG_REDB_FILE_NAME, CONFIG_SQLITE_FILE_NAME, CONFIG_SQLITE_TOMBSTONE_SENTINEL,
    ConfigBatchAppliedOp, ConfigBatchOp, ConfigEntry, ConfigFormatManifest, ConfigInitPhase,
    ConfigScopeAuthority, ConfigScopeLock, ConfigStore, DEFAULT_CONFIG_SCOPE_LOCK_TIMEOUT,
    LIBRA_CONFIG_GLOBAL_DB_ENV, LIBRA_CONFIG_SYSTEM_DB_ENV, LegacyConfigEntry, LockedConfigScope,
    MetadataCasOutcome, MetadataEntryRecord, MetadataStore, SQLITE_MIGRATED_FENCE_SQL,
    SQLITE_MIGRATED_FENCE_TABLE, SchemaVersionReceipt, TombstoneReserveOutcome,
    config_format_manifest_path, config_migration_lock_path, config_redb_path_in_scope_dir,
    config_scope_dir_from_db_path, config_sqlite_path_in_scope_dir, inspect_config_scope_authority,
    is_config_sqlite_fenced_tombstone, is_config_sqlite_tombstone_sentinel, key_in_section,
    open_config_scope_for_read, open_config_scope_for_read_with_deadline,
    open_config_scope_read_only, open_config_scope_read_only_with_deadline,
    open_config_scope_read_write, open_config_scope_read_write_with_deadline,
    open_locked_config_scope_for_read, open_locked_config_scope_read_only,
    open_locked_config_scope_read_write, open_or_create_locked_config_scope_for_write,
    publish_config_format_manifest, read_config_format_manifest,
    reserve_config_sqlite_tombstone_hard_link,
};
#[cfg(unix)]
pub use config_store::{
    GLOBAL_CONFIG_FILE_MODE, GLOBAL_CONFIG_TOMBSTONE_MODE, REPOSITORY_CONFIG_FILE_MODE,
    SYSTEM_CONFIG_FILE_MODE, SYSTEM_CONFIG_TOMBSTONE_MODE, expected_config_file_mode,
    expected_config_tombstone_mode,
};
#[cfg(feature = "storage-redb")]
pub use cross_store::{
    CROSS_STORE_CAPTURE_UNREACHABLE_PREFIX, CROSS_STORE_INCONSISTENT_SNAPSHOT_PREFIX,
    CROSS_STORE_INTENT_CODEC_VERSION, CROSS_STORE_SNAPSHOT_MAX_RETRIES, CrossStoreCommitOutcome,
    CrossStoreConsistentSnapshot, CrossStoreCoordinator, CrossStoreIntentRecord,
    CrossStoreReconcileOutcome, CrossStoreRefCasOp, DEFAULT_SNAPSHOT_RETRY_BACKOFF,
    is_cross_store_capture_unavailable_error, is_cross_store_inconsistent_snapshot_error,
    reconcile_pending_intents, snapshot_consistent_read_only_blocking,
};
pub use error::{StorageBackendError, StorageResult};
#[cfg(feature = "storage-sqlite")]
pub use git_state_store::SqliteGitStateStore;
pub use git_state_store::{
    AiDecisionProposalRecord, AiFinalDecisionRecord, AiIndexIntentContextFrameRecord,
    AiIndexIntentPlanRecord, AiIndexIntentTaskRecord, AiIndexPlanStepTaskRecord,
    AiIndexRunEventRecord, AiIndexRunPatchsetRecord, AiIndexTaskRunRecord,
    AiLiveContextWindowRecord, AiOperationLinkRecord, AiRiskScoreBreakdownRecord,
    AiSchedulerPlanHeadRecord, AiSchedulerSelectedPlanRecord, AiSchedulerStateRecord,
    AiThreadIntentRecord, AiThreadParticipantRecord, AiThreadProviderMetadataRecord,
    AiThreadRecord, AiValidationReportRecord, ApprovedPermissionRecord, AutomationLogRecord,
    BisectStateRecord, BridgeIndexPublicationRecord, CONFIG_STORE_REPO_SOURCE_TABLES,
    ChangeIdentityRecord, ChangePredecessorRecord, ChangeRevisionRecord,
    GIT_STORE_CORE_SOURCE_TABLES, GitStateStore, INITIAL_WORKTREE_REGISTRY_CAPABILITIES,
    LayerPathRecord, LayerRecord, MAX_MEMORY_RECALL_LIMIT, MAX_MEMORY_RECALL_PATH_BYTES,
    MAX_MEMORY_RECALL_PATH_DEPTH, MAX_MEMORY_RECALL_SCAN_CANDIDATES, MEMORY_BY_PATH_INDEX_NAME,
    MemoryEpisodeBundle, MemoryEpisodeEvidenceRecord, MemoryEpisodePathRecord, MemoryEpisodeRecord,
    MemoryEpisodeSearchDocRecord, MemoryEvidenceKind, MemoryLinkConfidence, MemoryOutcome,
    MemoryPathChangeKind, MemoryPathRecallMatch, MemoryProjectionReplaceScope,
    MemoryProjectionStateRecord, MemoryResolutionStatus, MemorySourceKind,
    OP_HEAD_GENERATION_SENTINEL, OperationHeadCasOutcome, OperationHeadConvergeOutcome,
    OperationHeadsSnapshot, OperationJournalRecord, OperationRecord, OperationScopeKind,
    OperationScopeProvenance, RB05_WORKFLOW_STATE_SOURCE_TABLES,
    RB05B_AI_MEMORY_BRIDGE_SOURCE_TABLES, REPOSITORY_ACTIVE_SOURCE_TABLES_COUNT,
    RETIRED_REPOSITORY_SOURCE_TABLES, RebaseStateRecord, SequenceStateRecord, SourceCallLogRecord,
    SparseViewSnapshot, WorkingDirtyEntryRecord, WorkingDirtyMetaRecord,
    WorkspaceLeaseAcquireOutcome, WorkspaceLeaseMutationOutcome, WorkspaceRecordKind,
    WorkspaceRecordOwnerKind, WorkspaceRecordRow, WorkspaceRecordState, WorktreeIntentOp,
    WorktreeIntentRecord, WorktreeIntentWrite, WorktreeLifecycleRecord, WorktreeLifecycleState,
    repository_active_source_tables,
};
#[cfg(feature = "storage-redb")]
pub use git_state_store::{
    RedbCompletionLayerRow, RedbCompletionOpFilter, RedbCompletionOpHistory, RedbGitStateStore,
};
#[cfg(feature = "storage-sqlite")]
pub use git_store::SqliteGitStore;
pub use git_store::{
    BridgePublicationPhase, BridgePublicationRecord, DEFAULT_NOTES_REF_PREFIX, GitStore,
    MAX_BRIDGE_OPERATION_ID_LEN, NoteBatchOutcome, NoteCasOp, NoteRecord, NoteWriteOutcome,
    OBLITERATION_FENCE_ERROR_PREFIX, ObjectHashKind, ObjectIndexRecord, ObjectObliterationRecord,
    ObliterationRequest, ObliterationState, REFLOG_HEAD_REF_NAME, RefBatchCasOutcome,
    RefCasBatchOp, RefCasOutcome, RefKey, RefRecord, RefTarget, ReflogEntry, ReflogWrite,
    RenameBranchOutcome, RenameBranchRequest, RevisionOrdinalAppendOutcome, RevisionOrdinalMeta,
    UpdateRefBatchCommand, UpdateRefBatchOp, UpdateRefBatchOutcome, UpdateRefBatchRejection,
    UpdateRefBatchRequest, UpdateRefBatchTarget, UpdateRefCommandOutcome, UpdateRefExpected,
    UpdateRefLogMeta, UpdateRefNoteOp, UpdateRefNotesSync, UpdateRefSymrefExpected,
    is_obliteration_fenced_error, is_valid_bridge_operation_id,
};
#[cfg(feature = "storage-redb")]
pub use git_store::{RedbCompletionRefsQuery, RedbCompletionRefsSnapshot, RedbGitStore};
pub use manifest::{
    INITIAL_STORAGE_GENERATION, LEGACY_SQLITE_DB_FILE, ManifestOrigin, PRIVATE_SUBDIR,
    Phase2DbState, Phase2Progress, REDB_SUBDIR, RedbGenerationPaths, ResolvedStorageLayout,
    STORAGE_FORMAT_MANIFEST_FILE, STORAGE_FORMAT_MANIFEST_VERSION, SourceDigests, StorageAuthority,
    StorageFormatManifest, canonical_capture_redb_rel_path, canonical_git_redb_rel_path,
    detect_storage_authority, format_generation_id, publish_storage_manifest,
    read_storage_manifest, resolve_redb_generation_paths, resolve_storage_layout,
    storage_manifest_path,
};
#[cfg(feature = "storage-redb")]
pub use meta::{
    CURRENT_REDB_FORMAT_VERSION, MAX_SUPPORTED_READER_VERSION, META_SCHEMA_CODEC_VERSION,
    META_SCHEMA_SINGLETON_KEY, META_SCHEMA_TABLE, MIGRATION_TOMBSTONE_MIN_READER_VERSION,
    MetaSchemaRecord, MetaSchemaRole, begin_checked_read, begin_checked_write,
    begin_checked_write_blocking, init_meta_schema, validate_meta_schema, verify_meta_schema_read,
    verify_meta_schema_write, write_migration_tombstone,
};
#[cfg(feature = "storage-redb")]
pub use opener::{
    CACHE_SIZE_LONG_LIVED, CACHE_SIZE_READ_ONLY, CACHE_SIZE_STANDARD_WRITE, RedbOpenProfile,
    RedbRepairContext, RedbRepairReport, RedbWriteProfile, begin_write_bounded,
    begin_write_bounded_blocking, commit_write_bounded, create_redb_writable, open_redb_read_only,
    open_redb_writable, open_redb_writable_for_repair, repair_redb_explicit,
};
#[cfg(feature = "storage-queue")]
pub use queue::{
    CAPTURE_QUEUE_MAX_TOTAL_BYTES, CAPTURE_QUEUE_OWNER_ERROR_PREFIX,
    CAPTURE_QUEUE_PAYLOAD_SCHEMA_VERSION, CAPTURE_QUEUE_SEGMENT_ROTATION_BYTES,
    CAPTURE_QUEUE_SUBDIR, CAPTURE_QUEUE_SYMLINK_ERROR_PREFIX, CAPTURE_SPOOL_CAPACITY_LOCK_FILE,
    CAPTURE_SPOOL_SUBDIR, CAPTURE_SPOOL_TOMBSTONE_NAMES, CAPTURE_SPOOL_TOMBSTONE_SENTINEL,
    CaptureDrainReport, CaptureQueueInitReport, CaptureQueueOccupancy, CaptureQueuePaths,
    CaptureQueueWriter, CaptureSpoolTombstonePaths, CaptureSpoolTombstoneReport,
    DEFAULT_QUEUE_APPEND_LOCK_TIMEOUT, DEFAULT_WRITER_MAX_BATCH_SIZE,
    DEFAULT_WRITER_MAX_BATCH_WINDOW, DecodedFrame, FRAME_BODY_FIXED_OVERHEAD, FRAME_FLAG_NONE,
    FRAME_FLAG_PRIORITY, FRAME_HEADER_LEN, FRAME_MAGIC, FrameDecodeError, FrameEncodeError,
    FrameStreamDecoder, FrameStreamItem, HIGHWATER_MIRROR_LEN, HIGHWATER_MIRROR_MAGIC,
    HIGHWATER_MIRROR_VERSION, LTM2_HEADER_LEN, LTM2_MAGIC, LTM2_MAX_LEN, LTM2_MIN_LEN,
    LTM2_SEALED_ENTRY_LEN, LTM2_TRAILER_LEN, LTM2_VERSION, LaneInitOutcome, LaneRecoveryReport,
    LaneTailMeta, Ltm2CodecError, MAX_FRAME_BODY_LEN, MAX_FRAME_DEDUP_KEY_LEN,
    MAX_FRAME_PAYLOAD_LEN, MAX_SEALED_SEGMENTS, MIN_FRAME_BODY_LEN, ParsedFrameHeader,
    QUARANTINE_DIAGNOSTIC_CODE, QUEUE_APPEND_LOCK_FILE, QUEUE_HIGHWATER_MIRROR_FILE,
    QUEUE_LANE_NORMAL_DIR, QUEUE_LANE_PRIORITY_DIR, QUEUE_QUARANTINE_DIR, QUEUE_TAIL_META_BAK_FILE,
    QUEUE_TAIL_META_BAK_TMP_FILE, QUEUE_TAIL_META_FILE, QUEUE_TAIL_META_TMP_FILE,
    QUEUE_WRITER_LOCK_FILE, QuarantinePublishReport, QueueAppendOptions, QueueHighwaterSnapshot,
    QueueWriterOptions, SealedSegmentMeta, SegmentAppendOutcome, SpoolTombstoneOutcome,
    WriterLockGuard, append_encoded_frame, append_encoded_frame_at_root,
    append_encoded_frame_at_root_with_options, append_encoded_frame_with_options, append_frame,
    append_frame_at_root, append_frame_at_root_with_options, append_frame_with_options,
    append_postcard_frame, append_postcard_frame_with_options, compute_next_highwater,
    crc32c_append, crc32c_checksum, decode_frame, decode_postcard_payload, drain_capture_queue,
    drain_capture_queue_at_root, encode_frame, encode_postcard_frame, highwater_mirror_path,
    init_capture_queue, init_capture_queue_at_root, init_redb_capture_spool_tombstones,
    is_capture_queue_owner_mismatch_error, is_capture_queue_symlink_rejected_error,
    is_lane_meta_temp_name, is_lane_quarantine_temp_name, is_writer_active,
    is_writer_active_at_root, load_authoritative_highwater, matches_segment_log_glob,
    matches_segment_log_glob_bytes, measure_capture_queue_occupancy,
    measure_capture_queue_occupancy_at_root, parse_and_verify_header, parse_segment_log_file_name,
    publish_quarantine_durable, quarantine_and_truncate_segment, quarantine_and_unlink_orphan,
    quarantine_artifact_id, read_converged_lane_tail_meta, read_highwater_mirror, recover_lane,
    recover_lane_at_root, segment_log_file_name, sync_highwater_mirror_from_store,
    tail_meta_bak_path, tail_meta_path, try_acquire_writer_lock, try_acquire_writer_lock_at_root,
    validate_frame_body_len, write_highwater_mirror, writer_lock_path,
};
#[cfg(all(feature = "storage-queue", unix))]
pub use queue::{CAPTURE_SPOOL_TOMBSTONE_MODE, QUEUE_DIR_MODE, QUEUE_FILE_MODE};
#[cfg(feature = "storage-redb")]
pub use redb::RedbConfigStore;
pub use role::DatabaseRole;
#[cfg(feature = "storage-sqlite")]
pub use sqlite::SqliteConfigStore;

/// Returns whether the SQLite storage backend was compiled into this binary.
#[must_use]
pub const fn has_sqlite_backend() -> bool {
    cfg!(feature = "storage-sqlite")
}

/// Returns whether the redb storage backend was compiled into this binary.
#[must_use]
pub const fn has_redb_backend() -> bool {
    cfg!(feature = "storage-redb")
}

/// Returns whether the capture frame queue was compiled into this binary.
#[must_use]
pub const fn has_storage_queue() -> bool {
    cfg!(feature = "storage-queue")
}

/// Atomically replace `dst` with `src` on Windows using write-through
/// `MoveFileExW`, retrying transient `ERROR_ACCESS_DENIED` failures for up to
/// one second while the destination is not read-only.
///
/// `MoveFileExW` can report `ERROR_ACCESS_DENIED` when another process still
/// holds a transient handle to the destination even though it permits deletion
/// sharing. Callers surface the returned I/O error with their own context.
#[cfg(windows)]
pub fn durable_replace_file_windows(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> std::io::Result<()> {
    use std::{
        fs,
        os::windows::ffi::OsStrExt as _,
        time::{Duration, Instant},
    };

    use windows_sys::Win32::{
        Foundation::ERROR_ACCESS_DENIED,
        Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    };

    let source: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let destination: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        // SAFETY: both paths are NUL-terminated UTF-16 buffers alive for the
        // synchronous `MoveFileExW` call.
        let moved = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        let retryable = error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
            && fs::metadata(dst).is_ok_and(|metadata| !metadata.permissions().readonly());
        if !retryable || Instant::now() >= deadline {
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(windows)]
mod windows_private {
    use std::{
        ffi::{OsStr, c_void},
        fs::File,
        io,
        os::windows::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, io::AsRawHandle as _},
        path::{Component, Path, PathBuf, Prefix},
        ptr,
        time::{Duration, Instant},
    };

    use windows_sys::Win32::{
        Foundation::{ERROR_SHARING_VIOLATION, LocalFree},
        Security::{
            ACL,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
            },
            DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            READ_CONTROL, WRITE_DAC,
        },
    };

    use crate::utils::windows_fs;

    struct OwnedLocal(*mut c_void);

    impl Drop for OwnedLocal {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by a Win32 API documented to use LocalAlloc.
                let _ = unsafe { LocalFree(self.0) };
            }
        }
    }

    fn current_user_owns(file: &File) -> io::Result<bool> {
        let sid_text = windows_fs::current_user_sid_string()?;
        let wide_sid: Vec<u16> = OsStr::new(&sid_text).encode_wide().chain(Some(0)).collect();
        let mut current_sid: PSID = ptr::null_mut();
        // SAFETY: `wide_sid` is NUL-terminated UTF-16 and the returned SID is freed by
        // `OwnedLocal` after the comparison.
        if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut current_sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let current_sid = OwnedLocal(current_sid);
        let mut owner: PSID = ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `file` is a live handle and all output pointers are valid local storage.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _descriptor = OwnedLocal(descriptor);
        if owner.is_null() {
            return Ok(false);
        }
        // SAFETY: both SIDs are valid and remain live for the comparison.
        Ok(unsafe { EqualSid(owner, current_sid.0) } != 0)
    }

    pub(super) fn ensure_private_handle(file: &File) -> io::Result<()> {
        if windows_fs::validate_private(file).is_ok() {
            return Ok(());
        }
        if !current_user_owns(file)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows path must be owned by the current user",
            ));
        }
        let info = windows_fs::information(file)?;
        let is_directory = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        let inheritance = if is_directory { "OICI" } else { "" };
        let sid = windows_fs::current_user_sid_string()?;
        let sddl = format!("D:P(A;{inheritance};FA;;;{sid})(A;{inheritance};FA;;;SY)");
        let wide_sddl: Vec<u16> = OsStr::new(&sddl).encode_wide().chain(Some(0)).collect();
        let mut raw_descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `wide_sddl` is NUL-terminated UTF-16 and the returned descriptor is
        // owned by `raw_descriptor` until dropped below.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_sddl.as_ptr(),
                1,
                &mut raw_descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let raw_descriptor = OwnedLocal(raw_descriptor);
        let mut present = 0;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut defaulted = 0;
        // SAFETY: `raw_descriptor` is a valid security descriptor and all output pointers
        // are writable local storage.
        if unsafe {
            GetSecurityDescriptorDacl(raw_descriptor.0, &mut present, &mut dacl, &mut defaulted)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if present == 0 || dacl.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private Windows ACL descriptor has no DACL",
            ));
        }
        // SAFETY: `file` was opened with WRITE_DAC, `dacl` is valid until
        // `raw_descriptor` is dropped, and SetSecurityInfo copies the DACL.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null(),
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        drop(raw_descriptor);
        windows_fs::validate_private(file)
    }

    fn transient_race_error(err: &io::Error) -> bool {
        err.kind() == io::ErrorKind::NotFound
            || err.kind() == io::ErrorKind::PermissionDenied
            || err.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
    }

    fn open_directory_component_shared(path: &Path) -> io::Result<File> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let info = windows_fs::information(&file)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private Windows path must be a real non-reparse directory",
            ));
        }
        Ok(file)
    }

    fn open_directory_shared(path: &Path) -> io::Result<File> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let mut parts = absolute.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private Windows directory must be absolute",
            ));
        };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private Windows directory must use a local drive",
            ));
        }
        if !matches!(parts.next(), Some(Component::RootDir)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private Windows directory must be rooted",
            ));
        }
        let mut current = PathBuf::from(prefix.as_os_str());
        current.push("\\");
        let mut final_directory = None;
        for component in parts {
            let Component::Normal(name) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "private Windows directory contains a non-normal component",
                ));
            };
            windows_fs::validate_component(name)?;
            current.push(name);
            final_directory = Some(open_directory_component_shared(&current)?);
        }
        if let Some(directory) = final_directory {
            Ok(directory)
        } else {
            open_directory_component_shared(&current)
        }
    }

    fn repair_private_directory_acl(path: &Path, pinned: &File) -> io::Result<()> {
        let acl_handle = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let info = windows_fs::information(&acl_handle)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
            || windows_fs::identity(&acl_handle)? != windows_fs::identity(pinned)?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private Windows directory changed during ACL validation",
            ));
        }
        ensure_private_handle(&acl_handle)?;
        drop(acl_handle);
        windows_fs::validate_private(pinned)
    }

    pub(super) fn ensure_private_directory(path: &Path) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut parent_created = false;
        loop {
            match windows_fs::create_private_directory(path) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => break,
                Err(err) if err.kind() == io::ErrorKind::NotFound && !parent_created => {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    parent_created = true;
                }
                Err(err) if transient_race_error(&err) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(err),
            }
        }

        // Use share-all handles while validating/repairing an existing
        // directory: concurrent initializers may hold a GENERIC_WRITE handle
        // while fsyncing the same directory, and `open_tree`'s read-only share
        // mode would surface a transient ERROR_SHARING_VIOLATION.
        loop {
            match open_directory_shared(path) {
                Ok(pinned) => {
                    if windows_fs::validate_private(&pinned).is_ok() {
                        return Ok(());
                    }
                    match repair_private_directory_acl(path, &pinned) {
                        Ok(()) => return Ok(()),
                        Err(err) if transient_race_error(&err) && Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if transient_race_error(&err) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Ensure `path` is a real, non-reparse directory with a protected owner-only
/// Windows DACL (current user + SYSTEM), creating it or repairing an inherited
/// DACL on an existing current-user-owned directory.
#[cfg(windows)]
pub fn ensure_private_directory_windows(path: &std::path::Path) -> std::io::Result<()> {
    windows_private::ensure_private_directory(path)
}

/// Repair a current-user-owned file or directory handle to a protected
/// owner-only Windows DACL. The caller must open `file` with `WRITE_DAC` access
/// and verify it refers to the intended non-reparse object.
#[cfg(windows)]
pub fn ensure_private_handle_windows(file: &std::fs::File) -> std::io::Result<()> {
    windows_private::ensure_private_handle(file)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[cfg(feature = "storage-sqlite")]
    #[test]
    fn sqlite_only_rejects_redb_override() {
        #[cfg(not(feature = "storage-redb"))]
        if let Some(dir) = std::env::var_os("LIBRA_RB01C_SQLITE_ONLY_CHILD_DIR") {
            let real_err = StorageBackendKind::resolve(std::path::Path::new(&dir)).expect_err(
                "sqlite-only build must reject LIBRA_STORAGE_BACKEND=redb via resolve()",
            );
            assert!(
                matches!(real_err, StorageBackendError::UnsupportedBackend { .. }),
                "expected UnsupportedBackend in sqlite-only child process, got {real_err:?}"
            );
            assert_eq!(real_err.stable_code_str(), "LBR-CLI-003");
            println!("RB01C_SQLITE_ONLY_CHILD_OK");
            return;
        }

        let fresh = tempdir().expect("create fresh storage dir");
        let err =
            StorageBackendKind::resolve_with_capabilities(fresh.path(), Some("redb"), true, false)
                .expect_err("sqlite-only capability must reject redb override");
        assert!(
            matches!(err, StorageBackendError::UnsupportedBackend { .. }),
            "expected UnsupportedBackend, got {err:?}"
        );
        assert_eq!(err.stable_code_str(), "LBR-CLI-003");

        #[cfg(not(feature = "storage-redb"))]
        {
            let exe = std::env::current_exe().expect("locate current test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg("storage::tests::sqlite_only_rejects_redb_override")
                .arg("--nocapture")
                .env("LIBRA_RB01C_SQLITE_ONLY_CHILD_DIR", fresh.path())
                .env(LIBRA_STORAGE_BACKEND_ENV, "redb")
                .env("LIBRA_TEST", "1")
                .output()
                .expect("spawn isolated sqlite-only resolve child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success()
                    && stdout.contains("RB01C_SQLITE_ONLY_CHILD_OK")
                    && stdout.contains("1 passed; 0 failed"),
                "isolated sqlite-only resolve child did not execute expected test (status={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );

            let resolved = StorageBackendKind::resolve_from_override(fresh.path(), Some("sqlite"))
                .expect("sqlite-only build must accept sqlite override");
            assert_eq!(resolved, StorageBackendKind::Sqlite);

            let default_resolved = StorageBackendKind::resolve_from_override(fresh.path(), None)
                .expect("sqlite-only build must default to sqlite");
            assert_eq!(default_resolved, StorageBackendKind::Sqlite);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_private_directory_and_file_helpers_repair_inherited_dacl() {
        use std::os::windows::fs::OpenOptionsExt as _;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            READ_CONTROL, WRITE_DAC,
        };

        let root = tempdir().expect("create Windows ACL helper tempdir");
        let dir = root.path().join("inherited-private");
        std::fs::create_dir(&dir).expect("create inherited directory");
        ensure_private_directory_windows(&dir).expect("secure existing directory");
        let directory_handle =
            crate::utils::windows_fs::open_tree(&dir).expect("open secured directory");
        crate::utils::windows_fs::validate_private(&directory_handle)
            .expect("repaired directory must pass private ACL validation");

        let file_path = dir.join("lock");
        std::fs::write(&file_path, b"").expect("create inherited lock file");
        let acl_handle = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&file_path)
            .expect("open lock file for ACL repair");
        ensure_private_handle_windows(&acl_handle).expect("repair inherited file DACL");
        crate::utils::windows_fs::validate_private(&acl_handle)
            .expect("repaired file must pass private ACL validation");
    }

    #[cfg(feature = "storage-redb")]
    #[test]
    fn redb_only_rejects_sqlite_override() {
        #[cfg(not(feature = "storage-sqlite"))]
        if let Some(dir) = std::env::var_os("LIBRA_RB01C_REDB_ONLY_CHILD_DIR") {
            let real_err = StorageBackendKind::resolve(std::path::Path::new(&dir)).expect_err(
                "redb-only build must reject LIBRA_STORAGE_BACKEND=sqlite via resolve()",
            );
            assert!(
                matches!(real_err, StorageBackendError::UnsupportedBackend { .. }),
                "expected UnsupportedBackend in redb-only child process, got {real_err:?}"
            );
            assert_eq!(real_err.stable_code_str(), "LBR-CLI-003");
            println!("RB01C_REDB_ONLY_CHILD_OK");
            return;
        }

        let fresh = tempdir().expect("create fresh storage dir");
        let err = StorageBackendKind::resolve_with_capabilities(
            fresh.path(),
            Some("sqlite"),
            false,
            true,
        )
        .expect_err("redb-only capability must reject sqlite override");
        assert!(
            matches!(err, StorageBackendError::UnsupportedBackend { .. }),
            "expected UnsupportedBackend, got {err:?}"
        );
        assert_eq!(err.stable_code_str(), "LBR-CLI-003");

        #[cfg(not(feature = "storage-sqlite"))]
        {
            let exe = std::env::current_exe().expect("locate current test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg("storage::tests::redb_only_rejects_sqlite_override")
                .arg("--nocapture")
                .env("LIBRA_RB01C_REDB_ONLY_CHILD_DIR", fresh.path())
                .env(LIBRA_STORAGE_BACKEND_ENV, "sqlite")
                .env("LIBRA_TEST", "1")
                .output()
                .expect("spawn isolated redb-only resolve child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success()
                    && stdout.contains("RB01C_REDB_ONLY_CHILD_OK")
                    && stdout.contains("1 passed; 0 failed"),
                "isolated redb-only resolve child did not execute expected test (status={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
        }
    }
}
