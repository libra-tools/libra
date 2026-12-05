//! Version 2 operation-log primitives.

pub mod doctor;
pub mod facet;
pub mod facets;
#[doc(hidden)]
pub mod history;
pub mod middleware;
pub mod reconcile;
pub mod restore;
pub mod snapshot;
pub mod store;
pub mod undo;
pub mod view;
pub mod working_copy;

pub use doctor::{DoctorEngine, DoctorError, DoctorIssue, DoctorReport};
pub use facet::{
    FacetCapture, FacetCaptureCtx, FacetDiff, FacetError, FacetName, FacetRegistry,
    FacetRestoreCtx, RestorePolicy, StateFacet,
};
pub use facets::{RawIndexFacet, SequencerFacet, SparseFacet, registry_for_scope};
#[doc(hidden)]
pub use history::{
    OPERATION_HISTORY_CTE, OPERATION_HISTORY_FIELDS, OPERATION_SNAPSHOT_CAP, OperationHistoryEntry,
    operation_history_entry_from_row, operation_snapshot_rows,
};
pub use middleware::{
    COMMIT_EDITOR_REENTRY_TOKEN_ENV, ClassificationError, CommitEditorReentryOutcome,
    CommitEditorReentrySession, MutationClass, OperationError, OperationFuture, OperationResult,
    OperationTxn, PostOperationPhase, ProcessLiveness, ReentryGuardRecord, ReentryGuardState,
    ReentryProcessIdentity, ScopeLease, TEST_COMMIT_NESTED_WAIT_MS_ENV,
    begin_commit_editor_reentry, capture_current_repo_reference_state, classify_command,
    current_operation_id, current_process_identity, held_worktree_scope_lease_matches,
    inspect_process_identity, is_nested_commit_editor_reentry, register_post_operation_phase,
    resolve_commit_nested_wait_timeout, run_with_operation,
};
pub use reconcile::{ReconcileEngine, ReconcileError, ReconcileOutcome, RefConflict};
pub use restore::{
    RestoreEngine, RestoreError, RestoreReceipt, RestoreWhat, recover_restore_transactions,
};
pub use snapshot::{ScanError, ScanResult, SnapshotError, SnapshotOutcome, WorkspaceSnapshotter};
pub use store::{
    JournalEntry, JournalPhase, OpHeadsView, OperationKind, OperationMetaV2, OperationStatusV2,
    OperationStoreV2, OperationV2, StoreError,
};
pub use undo::{UndoEngine, UndoError};
pub use view::{
    CapturePolicy, Completeness, HeadState, RepoViewV2, WorkspaceId, WorkspaceSnapshotV2,
};
pub use working_copy::{PinnedRequestScope, PointerError, Staleness, WorkspaceStatePointer};
