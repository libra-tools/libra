//! plan-20260926 MEM-01/02 deterministic Episode projection.
//!
//! `memory/` implements the repository-scoped, zero-authority projection of
//! durable agent-development facts into `memory_episode` / evidence / path
//! rows (GC-DM-01). It holds no authoritative state and can always be
//! re-derived by `libra memory rebuild`; a stale index never answers
//! (freshness is validated on read).
//!
//! This module deliberately does NOT depend on the removed anchor-confidence
//! / provider / prompt / operation-wrapper surfaces (ER-06 / GC ban; verified
//! by DM-02's `rg` guard).

pub mod derive_agent_session;
mod derive_commit;
mod episode;
mod error;
pub mod paths;
mod projection;
pub mod query;
pub mod reader;

pub use derive_agent_session::{
    AgentSessionDerivation, RawAgentCheckpoint, RawAgentSession, agent_session_fingerprint,
    derive_agent_session_episodes, derive_agent_session_episodes_from_raw,
    derive_agent_session_episodes_with_store, map_agent_session_outcome,
};
pub use derive_commit::{derive_commit_episodes, derive_commit_episodes_with_store};
pub use episode::{
    Episode, EvidenceEdge, MemoryConfidence, Outcome, PathRow, SourceKind, content_digest,
    episode_id,
};
pub use error::MemoryError;
pub use paths::{
    CountingTreeReader, DEFAULT_MAX_COLLECTED_LEAVES, DEFAULT_MAX_COLLECTED_PATH_BYTES,
    DEFAULT_MAX_TREE_ENTRIES, DEFAULT_MAX_TREE_OBJECT_BYTES, RawTreeEntry, TreeTraversalBudget,
    code_path_utf8_text, diff_commit_paths, diff_trees_pruned, diff_trees_pruned_with_budget,
    encode_code_path_b64, lookup_blob_oid_in_tree, normalize_query_path_bytes, quote_code_path,
};
pub use projection::{
    RebuildReport, commit_fingerprint, meta, meta_with_store, project_episodes,
    project_episodes_with_store, rebuild, rebuild_all, rebuild_all_with_store, rebuild_with_store,
    session_meta, session_meta_with_store, sync_agent_sessions, sync_agent_sessions_with_store,
};
pub use query::{
    DEFAULT_RECALL_LIMIT, DriftState, MAX_RECALL_LIMIT, MAX_RECALL_PATH_BYTES,
    MAX_RECALL_PATH_DEPTH, MAX_RECALL_SCAN_CANDIDATES, RecallHit, RecallResult,
    compute_drift_for_path, outcome_rank_weight, path_match_rank, recall_by_path,
    recall_by_path_with_scan_budget, recall_by_path_with_store,
    recall_by_path_with_store_and_scan_budget, render_recall_hit_human, resolve_current_head_tree,
};
pub use reader::{
    EPISODE_SELECTOR_VERSION, EpisodeView, EvidenceView, PathView, ProjectionStatus, list_episodes,
    list_episodes_with_store, normalize_path_text, projection_is_stale,
    projection_is_stale_with_capture, projection_is_stale_with_store,
    projection_is_stale_with_stores, read_episode, read_episode_with_store, read_status,
    read_status_with_capture, read_status_with_store, read_status_with_stores, render_code_path,
};
