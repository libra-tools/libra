//! Inverted cross-crate VCS port implemented by root `libra` (`RootBridgeVcsAdapter`)
//! so `libra-ai`'s bridge and MCP VCS services never depend back on `src/command/**`.

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use git_internal::{
    hash::ObjectHash,
    internal::{
        index::Index,
        object::{commit::Commit, tree::Tree},
    },
};
use libra_core::internal::status_types::{Changes, HeadTreeSnapshot, WorktreeStamps};

use crate::checkpoint_input::CheckpointInputSpec;

/// Expected parent commit precondition for internal fenced commits (MC-18 / MC-28).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedParent {
    /// Require the current branch (or detached HEAD) to resolve to this exact commit OID.
    Commit(String),
    /// Require the current branch ref to not exist yet (unborn branch, root commit).
    Unborn,
}

/// Expected HEAD symbolic-reference state for internal fenced commits (MC-24).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadRef {
    /// Require HEAD to point symbolically at `refs/heads/<name>`.
    Branch(String),
    /// Require HEAD to be detached.
    Detached,
}

/// Narrow request DTO for `commit.create` / `vcs.commit`.
#[derive(Debug, Clone)]
pub struct BridgeCommitRequest {
    pub message: String,
    pub signoff: bool,
    pub allow_empty: bool,
    pub expected_parent: Option<ExpectedParent>,
    pub expected_head_ref: Option<HeadRef>,
    pub expected_tree: Option<ObjectHash>,
    pub refuse_hooks: bool,
}

/// Outcome DTO returned by [`BridgeVcsPort::run_commit`].
#[derive(Debug, Clone)]
pub struct BridgeCommitOutcome {
    pub commit: String,
    pub short_id: String,
    pub subject: String,
    pub branch: Option<String>,
    pub head: String,
    pub root_commit: bool,
    pub signoff: bool,
    pub signed: bool,
    pub post_commit_skipped: bool,
}

/// Error DTO returned by commit / prepared-commit recovery operations.
#[derive(Debug, Clone)]
pub enum BridgeCommitError {
    BridgeFenceChanged,
    HookRefused(String),
    Other(String),
}

impl fmt::Display for BridgeCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BridgeFenceChanged => write!(f, "bridge commit fence changed"),
            Self::HookRefused(hook) => {
                write!(f, "repository hook '{hook}' refused by active hook policy")
            }
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for BridgeCommitError {}

/// Error DTO returned by status observation queries.
#[derive(Debug, Clone)]
pub struct BridgeStatusError {
    pub message: String,
}

impl BridgeStatusError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for BridgeStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BridgeStatusError {}

/// Request DTO for service-mode diff queries.
#[derive(Debug, Clone)]
pub struct BridgeDiffRequest {
    pub staged: bool,
    pub old: Option<String>,
    pub new: Option<String>,
    pub paths: Vec<String>,
}

/// Pre-captured diff sides for bounded MCP diffs.
#[derive(Debug, Clone)]
pub struct BridgeBoundedDiffSnapshot {
    pub old_label: String,
    pub old_blobs: Vec<(PathBuf, ObjectHash)>,
    pub old_modes: HashMap<PathBuf, u32>,
    pub new_label: String,
    pub new_blobs: Vec<(PathBuf, ObjectHash)>,
    pub new_modes: HashMap<PathBuf, u32>,
}

/// Per-file diff entry returned by [`BridgeVcsPort::run_diff_for_service`] and
/// [`BridgeVcsPort::run_diff_for_service_bounded`].
#[derive(Debug, Clone)]
pub struct BridgeDiffFile {
    pub path: String,
    pub status: String,
    pub insertions: usize,
    pub deletions: usize,
    pub rename_from: Option<String>,
    pub binary: bool,
    pub raw_patch: String,
    pub patch_omitted: bool,
    pub omitted_reason: Option<&'static str>,
}

impl BridgeDiffFile {
    pub fn raw_patch(&self) -> &str {
        &self.raw_patch
    }
}

/// Diff output DTO returned by service diff methods.
#[derive(Debug, Clone)]
pub struct BridgeDiffOutput {
    pub old_ref: String,
    pub new_ref: String,
    pub files_changed: usize,
    pub total_insertions: usize,
    pub total_deletions: usize,
    pub files: Vec<BridgeDiffFile>,
    pub files_omitted: usize,
}

/// Diff error DTO returned by service diff methods.
#[derive(Debug, Clone)]
pub enum BridgeDiffError {
    NotInRepo,
    Other(String),
}

impl fmt::Display for BridgeDiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInRepo => write!(f, "not in a libra repository"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for BridgeDiffError {}

/// Request DTO for typed worktree restore.
#[derive(Debug, Clone)]
pub struct BridgeRestoreRequest {
    pub pathspec: Vec<String>,
    pub source: Option<String>,
    pub worktree: bool,
}

/// Error DTO returned by shared workspace / trace query methods (MC-10/12/20).
#[derive(Debug, Clone)]
pub struct BridgeQueryError {
    pub stable_code: &'static str,
    pub message: String,
    pub is_usage: bool,
}

impl BridgeQueryError {
    pub fn unsupported(method: &str) -> Self {
        Self {
            stable_code: "LBR-AGENT-037",
            message: format!("bridge VCS port does not implement {method}"),
            is_usage: false,
        }
    }
}

impl fmt::Display for BridgeQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BridgeQueryError {}

/// Rewind plan summary DTO for `checkpoint.restore`.
#[derive(Debug, Clone)]
pub struct BridgeRewindPlan {
    pub restored_paths: usize,
    pub deleted_paths: usize,
}

/// Cross-crate port implemented by root `libra` (`src/command/agent/bridge_adapter.rs`).
#[doc(hidden)]
#[async_trait::async_trait(?Send)]
pub trait BridgeVcsPort: Send + Sync {
    async fn run_commit(
        &self,
        req: BridgeCommitRequest,
    ) -> Result<BridgeCommitOutcome, BridgeCommitError>;

    /// Inspect the current repository for runnable commit-lifecycle hooks
    /// (`pre-commit`, `prepare-commit-msg`, `commit-msg`, `post-commit`)
    /// without executing any hook process (MC-23 / MC-08).
    fn runnable_commit_hooks(&self) -> Result<Vec<String>, String>;

    async fn ensure_prepared_recovery_has_no_sequences(&self) -> Result<(), String>;

    async fn resume_prepared_bridge_commit(
        &self,
        commit_id: &str,
        commit_message: &str,
    ) -> Result<(), BridgeCommitError>;

    fn load_head_tree_snapshot(
        &self,
        head_oid: &ObjectHash,
    ) -> Result<HeadTreeSnapshot, BridgeStatusError>;

    fn changes_to_be_committed_with_head(
        &self,
        index: &Index,
        head_tree: Option<&HeadTreeSnapshot>,
    ) -> Changes;

    async fn changes_to_be_committed_safe(&self) -> Result<Changes, BridgeStatusError>;

    fn changes_to_be_staged(&self) -> Result<Changes, BridgeStatusError>;

    fn changes_to_be_staged_split_with_index_observation(
        &self,
        workdir: &Path,
        index: &Index,
        ignore_case: bool,
        file_mode: bool,
        staged: &Changes,
    ) -> Result<(Changes, Changes, Option<WorktreeStamps>), BridgeStatusError>;

    fn effective_ignore_case_for_workdir(&self, workdir: &Path) -> Result<bool, BridgeStatusError>;

    fn default_core_file_mode(&self) -> bool;

    async fn collect_status_json_envelope_bounded(
        &self,
        working_dir: &Path,
        max_entries: usize,
    ) -> Result<serde_json::Value, BridgeStatusError>;

    async fn get_reachable_commits(
        &self,
        head_oid: String,
        max_depth: Option<usize>,
    ) -> anyhow::Result<Vec<Commit>>;

    async fn run_diff_for_service(
        &self,
        req: BridgeDiffRequest,
    ) -> Result<BridgeDiffOutput, BridgeDiffError>;

    async fn run_diff_for_service_bounded(
        &self,
        req: BridgeDiffRequest,
        snapshot: Option<BridgeBoundedDiffSnapshot>,
    ) -> Result<BridgeDiffOutput, BridgeDiffError>;

    async fn run_diff_index_snapshot(
        &self,
        head: Option<(ObjectHash, Tree)>,
        index: Index,
        paths: Vec<String>,
    ) -> Result<BridgeDiffOutput, BridgeDiffError>;

    async fn run_restore_checked(&self, req: BridgeRestoreRequest) -> anyhow::Result<()>;

    fn build_rewind_plan(&self, target: &ObjectHash) -> anyhow::Result<BridgeRewindPlan>;

    async fn resolve_checkpoint_input_spec(
        &self,
        spec: &str,
    ) -> Result<CheckpointInputSpec, String>;

    /// Shared workspace list query (MC-10 / GC-02).
    async fn query_workspace_list(
        &self,
        _states: Vec<String>,
        _limit: Option<u64>,
        _cursor: Option<String>,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        Err(BridgeQueryError::unsupported("query_workspace_list"))
    }

    /// Shared workspace show query (MC-10 / GC-02).
    async fn query_workspace_show(
        &self,
        _workspace_id: &str,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        Err(BridgeQueryError::unsupported("query_workspace_show"))
    }

    /// Shared trace session list query (MC-12 / GC-02).
    async fn query_trace_session_list(
        &self,
        _agent: Option<String>,
        _state: Option<String>,
        _limit: Option<u64>,
        _cursor: Option<String>,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        Err(BridgeQueryError::unsupported("query_trace_session_list"))
    }

    /// Shared trace session show query (MC-12 / GC-02).
    async fn query_trace_session_show(
        &self,
        _session_id: &str,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        Err(BridgeQueryError::unsupported("query_trace_session_show"))
    }

    /// Shared trace checkpoint list query (MC-20 / GC-02).
    async fn query_trace_checkpoint_list(
        &self,
        _session: Option<String>,
        _limit: Option<u64>,
        _cursor: Option<String>,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        Err(BridgeQueryError::unsupported("query_trace_checkpoint_list"))
    }

    /// Shared trace checkpoint show query (MC-20 / GC-02, metadata-only).
    async fn query_trace_checkpoint_show(
        &self,
        _checkpoint_id: &str,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        Err(BridgeQueryError::unsupported("query_trace_checkpoint_show"))
    }
}

static BRIDGE_VCS_PORT: OnceLock<&'static dyn BridgeVcsPort> = OnceLock::new();

/// Register the root-provided [`BridgeVcsPort`] implementation.
///
/// Idempotent: subsequent calls after the first registration are no-ops.
#[doc(hidden)]
pub fn register_bridge_vcs_port(port: &'static dyn BridgeVcsPort) {
    let _ = BRIDGE_VCS_PORT.set(port);
}

/// Access the registered [`BridgeVcsPort`], or return a structured error if
/// root `libra` has not registered the adapter yet.
pub(crate) fn bridge_vcs_port() -> Result<&'static dyn BridgeVcsPort, String> {
    BRIDGE_VCS_PORT
        .get()
        .copied()
        .ok_or_else(|| "bridge VCS port is not registered in this process".to_string())
}
