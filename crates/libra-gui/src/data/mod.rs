//! Read-only data seam for the desktop window.
//!
//! The GPUI main thread never reads a repository: it sends numbered requests to
//! one background worker and renders the snapshots it receives. Every database
//! connection is injected and opened without schema management, so a window
//! read cannot migrate the repository (ADR-UID-01/02).

mod context;
mod history;
mod memory;
mod operations;
mod repo;
mod runs;
mod session_detail;
mod sessions;
mod snapshot;
mod state;
mod worker;

pub use context::{
    Availability, SourceAvailability, availability, availability_capabilities, capabilities,
    merge_availability, unresolved_availability,
};
pub use history::{AttributionFilter, GpgSignature, HistoryRow, age_label, split_commit_message};
pub use memory::{MEMORY_ROW_CAP, MemoryRead, MemoryRow, matches_filter as memory_matches_filter};
pub use operations::{
    OPERATIONS_PAGE_SIZE, OperationRow, OperationsRead, filtered_page, matches_filter, page_range,
    page_slice,
};
pub use repo::READ_BUSY_TIMEOUT;
pub use runs::{
    RUN_FILE_CAP, RUN_METADATA_CAP, RUN_ROWS_PER_KIND, RUN_STATE_CAP, RunRow, RunsRead,
    matches_filter as runs_matches_filter, visible_on,
};
pub use session_detail::{
    SessionCheckpointDetail, SessionDetail, SessionEventDetail, SessionFileTouch,
    SessionLifecycleEvent, SessionTurnDetail, read_session_detail, short_session_id,
};
pub use sessions::{SESSION_ROW_CAP, SessionRow, clock_from_epoch};
pub use snapshot::{BranchSummary, DataError, RepoContext, Snapshot};
pub use state::{ProbeOutcome, SourceState};
pub use worker::{CLOSE_BUDGET, DataHandle, QUEUE_CAP, ReadOutcome};

#[cfg(test)]
mod tests;
