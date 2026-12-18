//! Investigate run directory store (`.libra/sessions/agent-runs/<run_id>/`).
//!
//! Persists the E8-libra run wire for the AG-23 strict-round-robin
//! investigate workflow (plan.md Task A8; `docs/development/tracing/agent.md`
//! E8-libra + 落地执行补充规格 §5). Shares the run-directory layout with
//! [`crate::internal::ai::review`] — same `state.json` / `manifest.json` /
//! `findings.md` / `reviewers/<slug>.{stdout,stderr}.redacted.log` file
//! set, same keyset ordering, same tolerant reads — but carries the
//! round-robin state fields (`turn`, `next_agent_idx`, `completed_rounds`,
//! `quorum`, `stances`, `pending_turn`, …) that review has no use for.
//!
//! # Single-writer contract
//!
//! Unlike review's concurrent fan-in, investigate is strictly serial: one
//! investigator runs at a time and exactly one process drives a run's
//! turns at once. That single-writer invariant is enforced at the OS level
//! by [`InvestigateRunStore::try_lock_run`] (an `flock`-based run lock);
//! `findings.md` is therefore written by a single producer with a
//! whole-file snapshot overwrite.

use std::{
    fs::{self, File},
    io::{self},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

// The run-id / reviewer-name validators and the redaction summary are
// shared verbatim with the review store (same path-traversal guard, same
// filesystem-safe log naming, same redaction accounting).
pub use crate::internal::ai::review::store::{
    RedactionReportSummary, is_valid_run_id, sanitize_reviewer_name,
};
use crate::internal::ai::{
    checkpoint_input::{
        CheckpointInputIoError, RunMetadataBytes, ScopedIoBudget, cleanup_checkpoint_input,
        open_scoped_run_root, read_run_metadata,
    },
    review::store::{AGENT_FINDINGS_OTYPE, read_json_opt, utc_timestamp},
    workspace_isolation::{
        TaskWorkspaceDescriptor, cleanup_task_workspaces, cleanup_task_workspaces_until,
        has_task_workspace_intents, validate_task_workspace_descriptor, verify_task_workspace,
    },
};

/// `manifest.json` schema version (E8-libra manifest contract).
pub const INVESTIGATE_MANIFEST_SCHEMA_VERSION: u32 = 2;

/// The `kind` value investigate runs stamp into `state.json` /
/// `manifest.json` (`review|investigate` per E8-libra; review owns
/// `review`).
pub const INVESTIGATE_RUN_KIND: &str = "investigate";

/// Canonical findings document name recorded in `findings_doc`.
pub const INVESTIGATE_FINDINGS_DOC: &str = "findings.md";

/// Directory under the sessions root holding one subdirectory per run
/// (shared with review — a run id is unique across both kinds).
const AGENT_RUNS_DIR: &str = "agent-runs";
/// Cross-process cancel-request marker file inside a run directory.
const CANCEL_REQUESTED_FILE: &str = "cancel.requested";
/// Per-run OS lock file (`flock`-guarded; see [`InvestigateRunStore::try_lock_run`]).
const RUN_LOCK_FILE: &str = ".lock";

// ---------------------------------------------------------------------------
// Terminal states / pause reasons / stance dispositions
// ---------------------------------------------------------------------------

/// The terminal states an investigate run can END in. A run that PAUSES
/// (resumable via `investigate continue`) has `terminal_state == None`
/// and a `pending_turn` instead — see [`PauseReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvestigateTerminalState {
    /// At least `quorum` distinct investigators submitted a concluding
    /// stance — the investigation converged.
    Quorum,
    /// The turn budget (`max_turns`) was exhausted before quorum. Whether
    /// this reads as "success" or "partial" is informational and derives
    /// from whether any findings were recorded (documented in the CLI /
    /// docs); the terminal state itself is `max_turns`.
    MaxTurns,
    /// The run was cancelled (`investigate cancel` / SIGINT / SIGTERM —
    /// one shared cleanup path).
    Cancelled,
    /// The run-level wall-clock budget (`max_turns * 120s`, capped at
    /// 3600s per `agent.md` 强制补强项 #11) was exceeded — fail-closed,
    /// every process/lock/workspace released.
    Timeout,
    /// Infrastructure failure (workspace/store) before or between turns.
    Error,
}

impl InvestigateTerminalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quorum => "quorum",
            Self::MaxTurns => "max_turns",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Error => "error",
        }
    }
}

impl std::fmt::Display for InvestigateTerminalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a run PAUSED (non-terminal): the recorded `pending_turn` names the
/// turn `investigate continue` will retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    /// The investigator produced no new findings (empty output on a
    /// successful turn) — the investigation stalled.
    Stalled,
    /// The investigator failed to launch, exited non-zero, or hit its
    /// per-turn deadline. `continue` retries the same turn.
    AgentFailure,
}

impl PauseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stalled => "stalled",
            Self::AgentFailure => "agent_failure",
        }
    }
}

impl std::fmt::Display for PauseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The disposition an investigator's stance signals for a turn. Detected
/// from the (redacted) stdout by [`classify_stance_disposition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StanceDisposition {
    /// The investigator signalled a conclusion (counts toward quorum).
    Concluding,
    /// The investigator wants the investigation to continue.
    Continuing,
}

impl StanceDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Concluding => "concluding",
            Self::Continuing => "continuing",
        }
    }
}

/// Classify a stance from an investigator's redacted stdout.
///
/// Conservative, deterministic rule (the quorum semantics `agent.md` §5
/// leaves to the implementation): a stance is [`StanceDisposition::Concluding`]
/// when its output contains the case-insensitive token `conclud` (matching
/// "conclude" / "concluding" / an explicit `STANCE: concluding` marker);
/// otherwise it is [`StanceDisposition::Continuing`]. Emptiness is handled
/// upstream (an empty successful turn is a *stall*, not a stance).
pub fn classify_stance_disposition(stdout: &str) -> StanceDisposition {
    if stdout.to_ascii_lowercase().contains("conclud") {
        StanceDisposition::Concluding
    } else {
        StanceDisposition::Continuing
    }
}

// ---------------------------------------------------------------------------
// Stance / pending-turn records
// ---------------------------------------------------------------------------

/// One investigator turn's recorded stance (the single-writer `stances`
/// list in `state.json`). The `summary` is a redacted, ANSI-safe excerpt
/// of the investigator's stdout — provenance=untrusted, always rendered
/// through the sink's ANSI stripper before display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StanceEntry {
    /// 1-based turn number this stance was produced on.
    pub turn: u32,
    /// Index into `agents` (round-robin position).
    pub agent_idx: usize,
    pub slug: String,
    pub disposition: StanceDisposition,
    /// Redacted, control-scrubbed one-block excerpt (provenance=untrusted).
    pub summary: String,
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout_truncated: bool,
}

/// The turn a paused run will retry on `investigate continue`. Present iff
/// the run paused (`terminal_state == None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingTurn {
    pub turn: u32,
    pub agent_idx: usize,
    pub slug: String,
    pub reason: PauseReason,
    /// Redacted single-line detail (e.g. the launch/exit failure) — never
    /// raw stderr.
    #[serde(default)]
    pub detail: Option<String>,
}

// ---------------------------------------------------------------------------
// Manifest (E8 exact key set) — kind = "investigate"
// ---------------------------------------------------------------------------

/// `manifest.json` — the E8-libra fields plus the optional v2 managed
/// workspace descriptor. Legacy v1 documents remain readable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvestigateManifest {
    pub schema_version: u32,
    pub run_id: String,
    /// Always `"investigate"` ([`INVESTIGATE_RUN_KIND`]).
    pub kind: String,
    /// Investigator slugs in round-robin order.
    pub agents: Vec<String>,
    pub starting_sha: String,
    /// Human-readable investigate scope (the topic label).
    pub target_scope: String,
    /// `null` while the run is in flight or PAUSED; exactly one terminal
    /// state once it ends.
    pub terminal_state: Option<InvestigateTerminalState>,
    /// RFC 3339 UTC, fixed microsecond precision (lexicographic order ==
    /// chronological order — the keyset pagination contract relies on it).
    pub created_at: String,
    pub updated_at: String,
    /// OID of `findings.md` in the object store. `null` at create time / for
    /// empty findings; populated at terminal manifest write (A0-06) with a
    /// content-addressed, `object_index`-visible, doctor-repairable blob.
    pub findings_oid: Option<String>,
    pub redaction_report: RedactionReportSummary,
    /// Manual attachments (A0-06): `{oid, path, provenance:"manual", size,
    /// attached_at}` per external file attached via `libra investigate
    /// attach`. Empty until the first attach; attached bytes are redacted and
    /// object_index-tagged like findings.
    pub manual_attach: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_descriptor: Option<TaskWorkspaceDescriptor>,
}

// ---------------------------------------------------------------------------
// State (engine-internal, carries the E8-entire round-robin fields)
// ---------------------------------------------------------------------------

/// `state.json` — the investigate run's persisted state, carrying every
/// E8-entire round-robin field (`agent.md:869` / plan.md:995):
/// `run_id`, `topic`, `agents`, `max_turns`, `quorum`, `completed_rounds`,
/// `turn`, `next_agent_idx`, `stances`, `findings_doc`, `starting_sha`,
/// `started_at`, `updated_at`, `pending_turn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvestigateRunState {
    pub schema_version: u32,
    pub run_id: String,
    /// The investigation topic — untrusted seed text (plan.md:998). Stored
    /// verbatim for display; ALWAYS sanitized on render and redacted +
    /// spotlit before any prompt injection.
    pub topic: String,
    pub kind: String,
    /// Investigator slugs in strict round-robin order.
    pub agents: Vec<String>,
    pub max_turns: u32,
    pub quorum: u32,
    /// Number of complete round-robin rounds finished.
    pub completed_rounds: u32,
    /// Number of turns that produced a stance so far.
    pub turn: u32,
    /// Index into `agents` of the next investigator to run.
    pub next_agent_idx: usize,
    pub stances: Vec<StanceEntry>,
    /// Relative name of the single-writer findings document
    /// ([`INVESTIGATE_FINDINGS_DOC`]).
    pub findings_doc: String,
    pub starting_sha: String,
    pub started_at: String,
    pub updated_at: String,
    /// Set iff the run PAUSED and is resumable via `investigate continue`.
    #[serde(default)]
    pub pending_turn: Option<PendingTurn>,
    /// `null` while running/paused; exactly one terminal state at the end.
    #[serde(default)]
    pub terminal_state: Option<InvestigateTerminalState>,
    /// Set when a cross-process cancel request was observed.
    #[serde(default)]
    pub cancel_requested: bool,
    /// Root of the run's materialized isolated workspace (recorded before
    /// investigators spawn so an orphaned run can be cleaned up).
    #[serde(default)]
    pub workspace_root: Option<String>,
    /// Durable ownership information for this drive pass's workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_descriptor: Option<TaskWorkspaceDescriptor>,
    /// PD-02 checkpoint scope: when set, every drive pass (including
    /// `investigate continue` resumes) materializes THIS checkpoint's
    /// content as the investigators' whole workspace instead of a
    /// worktree snapshot. Persisted so a resume can never silently fall
    /// back to reviewing the current worktree.
    #[serde(default)]
    pub checkpoint_input: Option<crate::internal::ai::checkpoint_input::CheckpointInputSpec>,
}

impl InvestigateRunState {
    pub fn is_terminal(&self) -> bool {
        self.terminal_state.is_some()
    }

    /// Whether the run is paused (non-terminal with a recorded
    /// `pending_turn`).
    pub fn is_paused(&self) -> bool {
        self.terminal_state.is_none() && self.pending_turn.is_some()
    }

    /// Distinct investigators (by slug) that have submitted at least one
    /// concluding stance.
    pub fn concluding_agent_count(&self) -> usize {
        let mut seen: Vec<&str> = Vec::new();
        for stance in &self.stances {
            if stance.disposition == StanceDisposition::Concluding
                && !seen.contains(&stance.slug.as_str())
            {
                seen.push(&stance.slug);
            }
        }
        seen.len()
    }
}

// ---------------------------------------------------------------------------
// Listing / keyset pagination
// ---------------------------------------------------------------------------

/// One row of `investigate list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvestigateRunSummary {
    pub run_id: String,
    pub kind: String,
    pub agents: Vec<String>,
    pub topic: String,
    pub turn: u32,
    pub max_turns: u32,
    pub terminal_state: Option<InvestigateTerminalState>,
    /// Present iff paused (resumable).
    pub pause_reason: Option<PauseReason>,
    pub started_at: String,
    pub updated_at: String,
}

/// Keyset cursor for `investigate list` pagination: strictly-after
/// position in (`started_at DESC`, `run_id DESC`) order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvestigateRunCursor {
    pub started_at: String,
    pub run_id: String,
}

/// One keyset page.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InvestigateRunPage {
    pub items: Vec<InvestigateRunSummary>,
    pub next_cursor: Option<InvestigateRunCursor>,
    pub has_more: bool,
}

// ---------------------------------------------------------------------------
// Run lock (OS-level; flock)
// ---------------------------------------------------------------------------

/// RAII exclusive lock on a run directory's `.lock` file. Held for the
/// duration of a turn-execution pass so a concurrent `investigate
/// continue` on the same run fails closed (plan.md:997). The `flock` is
/// released when the file handle drops (including process death), so a
/// crashed driver never leaves a permanently stuck run.
#[derive(Debug)]
pub struct RunLock {
    #[cfg_attr(windows, allow(dead_code))]
    file: File,
    run_id: String,
}

impl RunLock {
    pub fn run_id(&self) -> &str {
        &self.run_id
    }
}

#[cfg(unix)]
impl Drop for RunLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // Best-effort explicit unlock; closing the fd also releases it.
        // SAFETY: plain libc syscall on a fd we own.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Filesystem store for investigate run directories, rooted at a
/// `.libra/sessions` directory (runs live under
/// `<sessions_root>/agent-runs/<run_id>/`).
#[derive(Clone, Debug)]
pub struct InvestigateRunStore {
    sessions_root: PathBuf,
}

impl InvestigateRunStore {
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        Self {
            sessions_root: sessions_root.into(),
        }
    }

    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    pub fn runs_root(&self) -> PathBuf {
        self.sessions_root.join(AGENT_RUNS_DIR)
    }

    pub fn run_dir(&self, run_id: &str) -> io::Result<PathBuf> {
        if !is_valid_run_id(run_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "invalid investigate run id '{run_id}': expected only ASCII letters, \
                     digits, '-' or '_' (run `libra investigate list` for known run ids)"
                ),
            ));
        }
        Ok(self.runs_root().join(run_id))
    }

    pub fn state_path(&self, run_id: &str) -> io::Result<PathBuf> {
        Ok(self.run_dir(run_id)?.join("state.json"))
    }

    pub fn manifest_path(&self, run_id: &str) -> io::Result<PathBuf> {
        Ok(self.run_dir(run_id)?.join("manifest.json"))
    }

    pub fn findings_path(&self, run_id: &str) -> io::Result<PathBuf> {
        Ok(self.run_dir(run_id)?.join(INVESTIGATE_FINDINGS_DOC))
    }

    pub fn reviewers_dir(&self, run_id: &str) -> io::Result<PathBuf> {
        Ok(self.run_dir(run_id)?.join("reviewers"))
    }

    /// `reviewers/<name>.stdout.redacted.log`.
    pub fn investigator_stdout_log_path(&self, run_id: &str, name: &str) -> io::Result<PathBuf> {
        Ok(self
            .reviewers_dir(run_id)?
            .join(format!("{name}.stdout.redacted.log")))
    }

    /// `reviewers/<name>.stderr.redacted.log`.
    pub fn investigator_stderr_log_path(&self, run_id: &str, name: &str) -> io::Result<PathBuf> {
        Ok(self
            .reviewers_dir(run_id)?
            .join(format!("{name}.stderr.redacted.log")))
    }

    /// Create the run directory plus the initial `state.json`,
    /// `manifest.json` and an empty `findings.md`. Fails with
    /// [`io::ErrorKind::AlreadyExists`] if the run already exists.
    #[allow(clippy::too_many_arguments)]
    pub fn create_run(
        &self,
        run_id: &str,
        topic: &str,
        agents: &[String],
        max_turns: u32,
        quorum: u32,
        starting_sha: &str,
    ) -> io::Result<InvestigateRunState> {
        let dir = self.run_dir(run_id)?;
        if dir.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "investigate run '{run_id}' already exists at {}",
                    dir.display()
                ),
            ));
        }
        fs::create_dir_all(dir.join("reviewers"))?;

        let now = utc_timestamp();
        let state = InvestigateRunState {
            schema_version: INVESTIGATE_MANIFEST_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            topic: topic.to_string(),
            kind: INVESTIGATE_RUN_KIND.to_string(),
            agents: agents.to_vec(),
            max_turns,
            quorum,
            completed_rounds: 0,
            turn: 0,
            next_agent_idx: 0,
            stances: Vec::new(),
            findings_doc: INVESTIGATE_FINDINGS_DOC.to_string(),
            starting_sha: starting_sha.to_string(),
            started_at: now.clone(),
            updated_at: now.clone(),
            pending_turn: None,
            terminal_state: None,
            cancel_requested: false,
            workspace_root: None,
            workspace_descriptor: None,
            checkpoint_input: None,
        };
        let manifest = InvestigateManifest {
            schema_version: INVESTIGATE_MANIFEST_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            kind: INVESTIGATE_RUN_KIND.to_string(),
            agents: agents.to_vec(),
            starting_sha: starting_sha.to_string(),
            target_scope: topic.to_string(),
            terminal_state: None,
            created_at: now.clone(),
            updated_at: now,
            findings_oid: None,
            redaction_report: RedactionReportSummary::default(),
            manual_attach: Vec::new(),
            workspace_descriptor: None,
        };
        self.write_state(&state)?;
        self.write_manifest(&manifest)?;
        fs::write(dir.join(INVESTIGATE_FINDINGS_DOC), b"")?;
        Ok(state)
    }

    /// Acquire the run's exclusive OS lock (`flock` on `<run_dir>/.lock`).
    /// Returns [`io::ErrorKind::WouldBlock`] when another process already
    /// holds it (a concurrent `investigate continue` — fail closed,
    /// plan.md:997), and [`io::ErrorKind::NotFound`] when the run does not
    /// exist.
    pub fn try_lock_run(&self, run_id: &str) -> io::Result<RunLock> {
        let dir = self.run_dir(run_id)?;
        if !dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("investigate run '{run_id}' not found (run `libra investigate list`)"),
            ));
        }
        let path = dir.join(RUN_LOCK_FILE);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&path)?;
        acquire_flock(&file, run_id)?;
        Ok(RunLock {
            file,
            run_id: run_id.to_string(),
        })
    }

    /// Whole-file overwrite of `state.json`.
    pub fn write_state(&self, state: &InvestigateRunState) -> io::Result<()> {
        validate_document(
            state.schema_version,
            &state.run_id,
            &state.kind,
            "state.json",
        )?;
        self.validate_workspace_descriptor(
            state.schema_version,
            &state.run_id,
            state.workspace_descriptor.as_ref(),
        )?;
        self.ensure_mutable_run(&state.run_id)?;
        let path = self.state_path(&state.run_id)?;
        let json = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
        fs::write(path, json)
    }

    /// Load-modify-write one run's `state.json`, bumping `updated_at`.
    /// Returns `Ok(false)` when the run does not exist.
    pub fn update_state<F>(&self, run_id: &str, mutate: F) -> io::Result<bool>
    where
        F: FnOnce(&mut InvestigateRunState),
    {
        let Some(mut state) = self.load_state(run_id)? else {
            return Ok(false);
        };
        mutate(&mut state);
        state.updated_at = utc_timestamp();
        self.write_state(&state)?;
        Ok(true)
    }

    pub fn write_manifest(&self, manifest: &InvestigateManifest) -> io::Result<()> {
        validate_document(
            manifest.schema_version,
            &manifest.run_id,
            &manifest.kind,
            "manifest.json",
        )?;
        self.validate_workspace_descriptor(
            manifest.schema_version,
            &manifest.run_id,
            manifest.workspace_descriptor.as_ref(),
        )?;
        self.ensure_mutable_run(&manifest.run_id)?;
        let path = self.manifest_path(&manifest.run_id)?;
        let json = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
        fs::write(path, json)
    }

    pub fn load_state(&self, run_id: &str) -> io::Result<Option<InvestigateRunState>> {
        read_json_opt(&self.state_path(run_id)?)
    }

    pub fn load_manifest(&self, run_id: &str) -> io::Result<Option<InvestigateManifest>> {
        read_json_opt(&self.manifest_path(run_id)?)
    }

    /// Refuse mutations of unknown or foreign run formats, including writes
    /// whose in-memory state was loaded before another process changed disk.
    pub fn ensure_mutable_run(&self, run_id: &str) -> io::Result<()> {
        for (path, label) in [
            (self.state_path(run_id)?, "state.json"),
            (self.manifest_path(run_id)?, "manifest.json"),
        ] {
            let Some(document) = read_json_opt::<serde_json::Value>(&path)? else {
                continue;
            };
            let schema = document["schema_version"].as_u64();
            if !matches!(schema, Some(1 | 2))
                || document["run_id"].as_str() != Some(run_id)
                || document["kind"].as_str() != Some(INVESTIGATE_RUN_KIND)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "investigate run '{run_id}' has an unsupported schema or identity in {label}; keep the run and use a compatible Libra version"
                    ),
                ));
            }
            if let Some(value) = document
                .get("workspace_descriptor")
                .filter(|value| !value.is_null())
            {
                let descriptor = serde_json::from_value(value.clone()).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, format!(
                        "investigate run '{run_id}' has an unsupported workspace descriptor in {label}: {error}; keep its metadata and use a compatible Libra version"
                    ))
                })?;
                self.validate_workspace_descriptor(
                    schema.unwrap_or_default() as u32,
                    run_id,
                    Some(&descriptor),
                )?;
            }
        }
        Ok(())
    }

    fn validate_workspace_descriptor(
        &self,
        schema: u32,
        run_id: &str,
        descriptor: Option<&TaskWorkspaceDescriptor>,
    ) -> io::Result<()> {
        let Some(descriptor) = descriptor else {
            return Ok(());
        };
        if schema != INVESTIGATE_MANIFEST_SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed investigate workspace descriptors require schema version 2",
            ));
        }
        let run_id = uuid::Uuid::parse_str(run_id).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("managed investigate workspace requires a UUID run id: {error}"),
            )
        })?;
        validate_task_workspace_descriptor(&self.libra_dir()?, run_id, descriptor)
    }

    /// Record the newly created attempt in both lifecycle documents. The
    /// shared creator has already persisted its cleanup intent at this point.
    pub fn record_workspace(
        &self,
        run_id: &str,
        descriptor: &TaskWorkspaceDescriptor,
    ) -> io::Result<()> {
        self.ensure_mutable_run(run_id)?;
        if descriptor.run_id.to_string() != run_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "investigate workspace descriptor belongs to a different run",
            ));
        }
        verify_task_workspace(&self.libra_dir()?, &self.run_dir(run_id)?, descriptor)?;
        self.update_state(run_id, |state| {
            state.schema_version = INVESTIGATE_MANIFEST_SCHEMA_VERSION;
            state.workspace_root = Some(descriptor.canonical_path.display().to_string());
            state.workspace_descriptor = Some(descriptor.clone());
        })?;
        let mut manifest = self.load_manifest(run_id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "investigate run manifest is missing",
            )
        })?;
        manifest.schema_version = INVESTIGATE_MANIFEST_SCHEMA_VERSION;
        manifest.workspace_descriptor = Some(descriptor.clone());
        self.write_manifest(&manifest)
    }

    /// Remove only workspace attempts proven by this run's durable intents.
    /// Retain metadata and intents on refusal so cleanup can be retried.
    pub fn cleanup_workspaces(&self, run_id: &str) -> io::Result<()> {
        self.ensure_mutable_run(run_id)?;
        self.cleanup_proven_workspaces(run_id, None)
    }

    fn cleanup_proven_workspaces(&self, run_id: &str, deadline: Option<Instant>) -> io::Result<()> {
        let run_dir = self.run_dir(run_id)?;
        let run_uuid = match uuid::Uuid::parse_str(run_id) {
            Ok(id) => id,
            Err(_) => {
                // Explicit clean may rely on a valid terminal manifest when
                // state.json is corrupt. Lifecycle proof is checked before
                // this helper; malformed JSON does not grant workspace rights.
                let has_descriptor = [self.state_path(run_id)?, self.manifest_path(run_id)?]
                    .iter()
                    .filter_map(|path| read_json_opt::<serde_json::Value>(path).ok().flatten())
                    .any(|document| {
                        document
                            .get("workspace_descriptor")
                            .is_some_and(|value| !value.is_null())
                    });
                if has_descriptor || has_task_workspace_intents(&run_dir)? {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "managed investigate workspace requires a UUID run id; keep its metadata and inspect the cleanup intents",
                    ));
                }
                return Ok(());
            }
        };
        match deadline {
            Some(deadline) => {
                cleanup_task_workspaces_until(&self.libra_dir()?, &run_dir, run_uuid, deadline)
            }
            None => cleanup_task_workspaces(&self.libra_dir()?, &run_dir, run_uuid),
        }
    }

    /// Overwrite `findings.md` (single-writer snapshot of already-redacted
    /// content — the runner is the sole producer).
    pub fn write_findings(&self, run_id: &str, content: &str) -> io::Result<()> {
        self.ensure_mutable_run(run_id)?;
        fs::write(self.findings_path(run_id)?, content.as_bytes())
    }

    pub fn read_findings(&self, run_id: &str) -> io::Result<Option<String>> {
        match fs::read_to_string(self.findings_path(run_id)?) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Append one redacted block to an investigator log.
    pub fn append_investigator_log(&self, path: &Path, content: &str) -> io::Result<()> {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(content.as_bytes())
    }

    /// Update the manifest's terminal state + redaction summary, bumping
    /// `updated_at`. `terminal` is `None` for a paused run (stays in
    /// flight).
    /// A0-06: the `.libra` dir (git object-store root) derived from the
    /// store's `<.libra>/sessions` root.
    pub(crate) fn libra_dir(&self) -> io::Result<PathBuf> {
        self.sessions_root()
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "investigate sessions root has no parent .libra directory",
                )
            })
    }

    /// §C.4.3 writer-vs-deleter: objectize `bytes` and publish the manifest
    /// that roots the resulting oid, as ONE sequence under the repository
    /// maintenance lock.
    ///
    /// The two halves cannot be separated by a caller, which is the point.
    /// Findings and attachments are content-addressed, so objectizing can
    /// resolve to an oid that already exists — including one a `gc` has
    /// already quarantined. In the window between the objectize and the
    /// manifest write the blob has no root in this run, and the other
    /// protections do not cover it: the manifest EXISTS (so the
    /// missing-manifest fail-closed does not fire) and does not yet name the
    /// oid. A concurrent deletion phase would take the bytes and leave the
    /// manifest pointing at nothing.
    ///
    /// `libra review` / `libra investigate` deliberately do NOT take the
    /// command-level shared hold — an AI run lasts minutes and holding it
    /// would starve every deleter (§C.10) — so the hold lives here, around
    /// the publication itself, which is the only part that needs it.
    /// `publish` receives the oid and must be the call that writes the
    /// manifest naming it.
    #[doc(hidden)]
    pub fn objectize_and_publish<F>(&self, bytes: &[u8], publish: F) -> io::Result<String>
    where
        F: FnOnce(&str) -> io::Result<()>,
    {
        let libra_dir = self.libra_dir()?;
        let publication = crate::internal::maintenance_lock::MaintenanceLock::shared(&libra_dir)
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to take the repository maintenance lock before publishing: {error}"
                ))
            })?;
        let oid = raw_object::write(&publication, &libra_dir, bytes)?;
        publish(&oid)?;
        Ok(oid)
    }

    pub fn write_manifest_terminal(
        &self,
        run_id: &str,
        terminal: Option<InvestigateTerminalState>,
        redaction: RedactionReportSummary,
    ) -> io::Result<()> {
        self.ensure_mutable_run(run_id)?;
        let mut manifest = self.load_manifest(run_id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("investigate run '{run_id}' has no manifest.json to finalize"),
            )
        })?;
        manifest.terminal_state = terminal;
        manifest.redaction_report = redaction;
        manifest.updated_at = utc_timestamp();
        // A0-06: objectize the final findings.md so `findings_oid` points at a
        // real, object_index-visible, doctor-repairable blob. The objectize
        // and the manifest write that roots it are ONE sequence under the
        // maintenance lock — `objectize_and_publish` is the only way to reach
        // the object writer, so this cannot be split by accident (§C.4.3).
        let findings = self.read_findings(run_id)?.unwrap_or_default();
        if findings.is_empty() {
            return self.write_manifest(&manifest);
        }
        self.objectize_and_publish(findings.as_bytes(), |oid| {
            manifest.findings_oid = Some(oid.to_string());
            self.write_manifest(&manifest)
        })?;
        Ok(())
    }

    /// Cross-process cancel request: drop a marker file the owning driver
    /// polls. Returns `false` when the run does not exist.
    pub fn mark_cancel_requested(&self, run_id: &str) -> io::Result<bool> {
        let dir = self.run_dir(run_id)?;
        if !dir.is_dir() {
            return Ok(false);
        }
        self.ensure_mutable_run(run_id)?;
        fs::write(dir.join(CANCEL_REQUESTED_FILE), b"")?;
        Ok(true)
    }

    pub fn cancel_requested(&self, run_id: &str) -> bool {
        self.run_dir(run_id)
            .map(|dir| dir.join(CANCEL_REQUESTED_FILE).exists())
            .unwrap_or(false)
    }

    /// Mark a non-running run `cancelled` directly (used by
    /// `investigate cancel` when no live driver answers the marker).
    /// Returns `Ok(true)` when it transitioned, `Ok(false)` when already
    /// terminal, and [`io::ErrorKind::NotFound`] when it does not exist.
    pub fn mark_cancelled(&self, run_id: &str) -> io::Result<bool> {
        self.ensure_mutable_run(run_id)?;
        let mut state = self.load_state(run_id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("investigate run '{run_id}' not found (run `libra investigate list`)"),
            )
        })?;
        if state.is_terminal() {
            return Ok(false);
        }
        // A cancel discards the pending resume point.
        state.pending_turn = None;
        state.terminal_state = Some(InvestigateTerminalState::Cancelled);
        state.updated_at = utc_timestamp();
        self.write_state(&state)?;
        let redaction = self
            .load_manifest(run_id)?
            .map(|m| m.redaction_report)
            .unwrap_or_default();
        self.write_manifest_terminal(run_id, Some(InvestigateTerminalState::Cancelled), redaction)?;
        Ok(true)
    }

    /// Every run, sorted in keyset order (`started_at DESC, run_id DESC`).
    /// Only investigate-kind runs are returned (the directory is shared
    /// with review). Unreadable or foreign entries are skipped.
    pub fn list_runs(&self) -> io::Result<Vec<InvestigateRunSummary>> {
        let mut runs = Vec::new();
        let entries = match fs::read_dir(self.runs_root()) {
            Ok(read_dir) => read_dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.path().is_dir() {
                continue;
            }
            let Ok(Some(state)) =
                read_json_opt::<InvestigateRunState>(&entry.path().join("state.json"))
            else {
                continue;
            };
            if state.kind != INVESTIGATE_RUN_KIND {
                continue;
            }
            let pause_reason = state.pending_turn.as_ref().map(|p| p.reason);
            runs.push(InvestigateRunSummary {
                run_id: state.run_id,
                kind: state.kind,
                agents: state.agents,
                topic: state.topic,
                turn: state.turn,
                max_turns: state.max_turns,
                terminal_state: state.terminal_state,
                pause_reason,
                started_at: state.started_at,
                updated_at: state.updated_at,
            });
        }
        runs.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.run_id.cmp(&a.run_id))
        });
        Ok(runs)
    }

    /// One keyset page after `cursor` (exclusive), `limit` items max.
    pub fn list_runs_page(
        &self,
        cursor: Option<&InvestigateRunCursor>,
        limit: usize,
    ) -> io::Result<InvestigateRunPage> {
        let all = self.list_runs()?;
        let after = |run: &InvestigateRunSummary| match cursor {
            None => true,
            Some(cursor) => {
                (run.started_at.as_str(), run.run_id.as_str())
                    < (cursor.started_at.as_str(), cursor.run_id.as_str())
            }
        };
        let mut remaining = all.into_iter().filter(after);
        let items: Vec<InvestigateRunSummary> = remaining.by_ref().take(limit).collect();
        let has_more = remaining.next().is_some();
        let next_cursor = if has_more {
            items.last().map(|run| InvestigateRunCursor {
                started_at: run.started_at.clone(),
                run_id: run.run_id.clone(),
            })
        } else {
            None
        };
        Ok(InvestigateRunPage {
            items,
            next_cursor,
            has_more,
        })
    }

    /// Remove an own-kind terminal run. `Ok(false)` means it is absent.
    /// Investigate callers must retain the run lock through this operation.
    pub fn clean_run(&self, run_id: &str) -> io::Result<bool> {
        self.clean_run_checked(run_id, false)
    }

    fn clean_run_checked(&self, run_id: &str, bulk: bool) -> io::Result<bool> {
        let budget = ScopedIoBudget {
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled: Arc::new(|| false),
        };
        self.clean_run_with_budget(run_id, bulk, &budget)
    }

    fn clean_run_with_budget(
        &self,
        run_id: &str,
        bulk: bool,
        budget: &ScopedIoBudget,
    ) -> io::Result<bool> {
        let dir = self.run_dir(run_id)?;
        let runs_root = self.runs_root();
        let trusted_root = if runs_root.is_absolute() {
            runs_root
        } else {
            std::env::current_dir()?.join(runs_root)
        };
        let root = match open_scoped_run_root(&trusted_root, run_id, budget) {
            Ok(root) => root,
            // The immutable Unix anchor reports absence as this typed refusal;
            // Windows reports NotFound. Preserve the existing false/0 contract.
            Err(CheckpointInputIoError::Refused {
                reason: "a missing trusted root or run directory",
            }) => return Ok(false),
            Err(CheckpointInputIoError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(false);
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        let mut metadata = read_run_metadata(&root, budget).map_err(io::Error::other)?;
        if !cleanup_metadata_is_terminal(&metadata, run_id, bulk) {
            if bulk {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "investigate run '{run_id}' is not proven to be a finished investigate run; \
                     keep it, inspect state.json and manifest.json, and cancel an unfinished \
                     run with `libra investigate cancel {run_id}` before retrying"
                ),
            ));
        }
        for document in [&metadata.state, &metadata.manifest].into_iter().flatten() {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(document)
                && let Some(descriptor) = value
                    .get("workspace_descriptor")
                    .filter(|value| !value.is_null())
            {
                let descriptor: TaskWorkspaceDescriptor =
                    serde_json::from_value(descriptor.clone())
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                self.validate_workspace_descriptor(
                    value["schema_version"].as_u64().unwrap_or_default() as u32,
                    run_id,
                    Some(&descriptor),
                )?;
            }
        }
        // Public investigate clean already holds its original run lock. The
        // direct library bulk entry acquires its own lock after lifecycle proof.
        let _bulk_lock = if bulk {
            match self.try_lock_run(run_id) {
                Ok(lock) => Some(lock),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // Drop metadata bodies before taking the second bounded snapshot.
        // The immutable helper owns all no-follow reads and input cleanup.
        metadata.state = None;
        metadata.manifest = None;
        // Managed attempts live outside the metadata directory. Remove them
        // first; failure must leave the run and its retry proof in place.
        self.cleanup_proven_workspaces(run_id, Some(budget.deadline))?;
        cleanup_checkpoint_input(&root, budget).map_err(io::Error::other)?;
        let current = read_run_metadata(&root, budget).map_err(io::Error::other)?;
        if metadata.root_identity != current.root_identity
            || metadata.state_identity != current.state_identity
            || metadata.manifest_identity != current.manifest_identity
        {
            return Err(io::Error::other(
                "run lifecycle metadata changed during input cleanup; keep the run and inspect concurrent changes before retrying",
            ));
        }
        if Instant::now() >= budget.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "run cleanup reached its deadline; keep the run and inspect its bounded input before retrying",
            ));
        }
        // The bounded root handle deliberately omits Windows delete sharing so
        // ancestors stay pinned during cleanup. Release it before unlinking the
        // finished run directory itself.
        drop(root);
        fs::remove_dir_all(&dir).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to remove finished investigate run '{run_id}': {error}; inspect filesystem access before retrying"),
            )
        })?;
        Ok(true)
    }

    /// Remove only readable own-kind terminal runs. Foreign, unfinished and
    /// corrupt bulk candidates survive; removed counts successful deletions.
    pub fn clean_all(&self) -> io::Result<usize> {
        let entries = match fs::read_dir(self.runs_root()) {
            Ok(read_dir) => read_dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut removed = 0usize;
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_dir() && !file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(run_id) = name.to_str().filter(|id| is_valid_run_id(id)) else {
                continue;
            };
            if self.clean_run_checked(run_id, true)? {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

fn validate_document(schema: u32, run_id: &str, kind: &str, label: &str) -> io::Result<()> {
    if !matches!(schema, 1 | INVESTIGATE_MANIFEST_SCHEMA_VERSION)
        || kind != INVESTIGATE_RUN_KIND
        || !is_valid_run_id(run_id)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cannot write investigate {label} with an unsupported schema or identity; keep the run and use a compatible Libra version"
            ),
        ));
    }
    Ok(())
}

/// A parseable foreign, incomplete or nonterminal document vetoes cleanup.
/// Only a specifically requested corrupt/missing state may use a valid
/// same-root own-kind terminal manifest; bulk never sweeps that fallback.
fn cleanup_metadata_is_terminal(metadata: &RunMetadataBytes, run_id: &str, bulk: bool) -> bool {
    let state = match metadata.state.as_deref() {
        Some(bytes) if serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok() => {
            match serde_json::from_slice::<InvestigateRunState>(bytes) {
                Ok(state) => Some(state),
                Err(_) => return false,
            }
        }
        _ => None,
    };
    if bulk && state.is_none() {
        return false;
    }
    let manifest = match metadata.manifest.as_deref() {
        Some(bytes) => match serde_json::from_slice::<InvestigateManifest>(bytes) {
            Ok(manifest) => Some(manifest),
            Err(_) => return false,
        },
        None => None,
    };
    if let Some(state) = &state
        && (!matches!(
            state.schema_version,
            1 | INVESTIGATE_MANIFEST_SCHEMA_VERSION
        ) || state.run_id != run_id
            || state.kind != INVESTIGATE_RUN_KIND
            || !state.is_terminal())
    {
        return false;
    }
    if let Some(manifest) = &manifest
        && (!matches!(
            manifest.schema_version,
            1 | INVESTIGATE_MANIFEST_SCHEMA_VERSION
        ) || manifest.run_id != run_id
            || manifest.kind != INVESTIGATE_RUN_KIND)
    {
        return false;
    }
    match (state, manifest) {
        (Some(state), Some(manifest)) => {
            // Finalization writes terminal state before publishing the manifest.
            // An interrupted second write leaves None, which is not a conflict
            // with this already-proved own-kind terminal state.
            (manifest.terminal_state.is_none() || state.terminal_state == manifest.terminal_state)
                && state.starting_sha == manifest.starting_sha
                && state.agents == manifest.agents
                && state.topic == manifest.target_scope
        }
        (Some(_), None) => true,
        (None, Some(manifest)) => manifest.terminal_state.is_some(),
        (None, None) => false,
    }
}

/// Try to acquire an exclusive, non-blocking `flock` on `file`.
#[cfg(unix)]
fn acquire_flock(file: &File, run_id: &str) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: plain libc syscall on a fd we own.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "investigate run '{run_id}' is already being driven by another process; \
                 wait for it to finish or check `libra investigate show {run_id}`"
            ),
        )),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn acquire_flock(file: &File, run_id: &str) -> io::Result<()> {
    match crate::utils::windows_fs::try_lock(file) {
        Ok(true) => Ok(()),
        Ok(false) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "investigate run '{run_id}' is already being driven by another process; \
                 wait for it to finish or check `libra investigate show {run_id}`"
            ),
        )),
        Err(error) => Err(error),
    }
}

/// Non-Unix/non-Windows fallback: no OS advisory lock available, so the lock
/// is a best-effort no-op (single-writer is still enforced by the run's
/// serial turn loop within a process).
#[cfg(not(any(unix, windows)))]
fn acquire_flock(_file: &File, _run_id: &str) -> io::Result<()> {
    Ok(())
}

/// Raw object publication — the object writer, behind a lock the caller must
/// already hold.
///
/// The boundary is enforced by the module system and the signature, not by
/// convention: [`write`] is private to this file, and it cannot be called
/// without a [`MaintenanceLock`] guard, which only
/// `investigate` run publication takes. A future site that wanted to objectize
/// bytes without publishing them would have to acquire the lock to do it,
/// which is the invariant (plan-20260714 §C.4.3).
mod raw_object {
    use std::{io, path::Path};

    use super::AGENT_FINDINGS_OTYPE;
    use crate::internal::maintenance_lock::MaintenanceLock;

    /// Write `bytes` as a content-addressed git blob and enqueue it into
    /// `object_index`. Content-addressed, so re-writing identical bytes is
    /// idempotent.
    pub(super) fn write(
        _held: &MaintenanceLock,
        libra_dir: &Path,
        bytes: &[u8],
    ) -> io::Result<String> {
        let oid = crate::utils::object::write_git_object(libra_dir, "blob", bytes)
            .map_err(|e| io::Error::other(format!("failed to write findings object: {e}")))?;
        crate::utils::client_storage::enqueue_agent_blob_object_index_update(
            libra_dir,
            &oid.to_string(),
            AGENT_FINDINGS_OTYPE,
            bytes.len() as i64,
        )?;
        Ok(oid.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn store() -> (tempfile::TempDir, InvestigateRunStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        // macOS tempdir may spell /var through a system symlink. The
        // fixture uses its physical root; production no-follow is unchanged.
        let physical = fs::canonicalize(dir.path()).expect("physical temp root");
        let store = InvestigateRunStore::new(physical.join(".libra").join("sessions"));
        (dir, store)
    }

    #[test]
    fn legacy_run_is_readable_without_bulk_format_changes() {
        let (_dir, store) = store();
        store
            .create_run("legacy-run", "topic", &["codex".into()], 4, 1, "sha")
            .unwrap();
        for path in [
            store.state_path("legacy-run").unwrap(),
            store.manifest_path("legacy-run").unwrap(),
        ] {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value["schema_version"] = serde_json::json!(1);
            value
                .as_object_mut()
                .unwrap()
                .remove("workspace_descriptor");
            fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        let before = fs::read(store.state_path("legacy-run").unwrap()).unwrap();
        assert_eq!(
            store
                .load_state("legacy-run")
                .unwrap()
                .unwrap()
                .schema_version,
            1
        );
        assert_eq!(
            fs::read(store.state_path("legacy-run").unwrap()).unwrap(),
            before
        );
        assert!(store.mark_cancelled("legacy-run").unwrap());
        let state = store.load_state("legacy-run").unwrap().unwrap();
        assert_eq!(state.schema_version, 1);
        assert!(state.workspace_descriptor.is_none());
        assert!(store.clean_run("legacy-run").unwrap());
    }

    #[test]
    fn unknown_run_versions_refuse_every_mutation_and_cleanup() {
        for label in ["state.json", "manifest.json"] {
            let (_dir, store) = store();
            store
                .create_run("future-run", "topic", &["codex".into()], 4, 1, "sha")
                .unwrap();
            assert!(store.mark_cancelled("future-run").unwrap());
            let mut stale_state = store.load_state("future-run").unwrap().unwrap();
            let stale_manifest = store.load_manifest("future-run").unwrap().unwrap();
            let run_dir = store.run_dir("future-run").unwrap();
            let path = run_dir.join(label);
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value["schema_version"] = serde_json::json!(99);
            fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let state_before = fs::read(store.state_path("future-run").unwrap()).unwrap();
            let manifest_before = fs::read(store.manifest_path("future-run").unwrap()).unwrap();
            assert!(
                store.load_state("future-run").unwrap().is_some(),
                "show remains readable"
            );
            stale_state.topic = "stale overwrite".into();
            assert!(store.write_state(&stale_state).is_err());
            assert!(store.write_manifest(&stale_manifest).is_err());
            assert!(store.write_findings("future-run", "changed").is_err());
            assert!(store.mark_cancel_requested("future-run").is_err());
            assert!(store.mark_cancelled("future-run").is_err());
            assert!(store.cleanup_workspaces("future-run").is_err());
            assert!(store.clean_run("future-run").is_err());
            assert_eq!(store.clean_all().unwrap(), 0);
            assert!(!run_dir.join(CANCEL_REQUESTED_FILE).exists());
            assert_eq!(
                fs::read(store.state_path("future-run").unwrap()).unwrap(),
                state_before
            );
            assert_eq!(
                fs::read(store.manifest_path("future-run").unwrap()).unwrap(),
                manifest_before
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn replaced_managed_attempt_keeps_retry_metadata_and_outside_files() {
        use std::os::unix::fs::symlink;

        use crate::internal::ai::workspace_isolation::{TaskWorkspaceKind, create_task_workspace};

        let (dir, store) = store();
        let run_id = uuid::Uuid::new_v4();
        let id = run_id.to_string();
        store
            .create_run(&id, "topic", &["codex".into()], 4, 1, "sha")
            .unwrap();
        let run_dir = store.run_dir(&id).unwrap();
        let descriptor = create_task_workspace(
            &store.libra_dir().unwrap(),
            &run_dir,
            run_id,
            TaskWorkspaceKind::Workspace,
        )
        .unwrap();
        store.record_workspace(&id, &descriptor).unwrap();
        assert!(store.mark_cancelled(&id).unwrap());
        let attempt = descriptor.attempt_root();
        let moved_attempt = attempt.with_file_name(format!("{}-saved", descriptor.attempt_id));
        fs::rename(&attempt, &moved_attempt).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("sentinel"), b"keep outside").unwrap();
        symlink(&outside, &attempt).unwrap();
        let state_before = fs::read(store.state_path(&id).unwrap()).unwrap();
        assert!(store.clean_run(&id).is_err());
        assert!(has_task_workspace_intents(&run_dir).unwrap());
        assert_eq!(
            fs::read(store.state_path(&id).unwrap()).unwrap(),
            state_before
        );
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"keep outside");
        fs::remove_file(&attempt).unwrap();
        fs::rename(&moved_attempt, &attempt).unwrap();
        assert!(
            store.clean_run(&id).unwrap(),
            "owned cleanup can be retried"
        );
        assert!(!attempt.exists());
        assert!(!run_dir.exists());
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"keep outside");
    }

    #[test]
    fn unknown_workspace_layout_refuses_mutation_and_cleanup() {
        use crate::internal::ai::workspace_isolation::{TaskWorkspaceKind, create_task_workspace};

        let (_dir, store) = store();
        let run_id = uuid::Uuid::new_v4();
        let id = run_id.to_string();
        store
            .create_run(&id, "topic", &["codex".into()], 4, 1, "sha")
            .unwrap();
        let run_dir = store.run_dir(&id).unwrap();
        let descriptor = create_task_workspace(
            &store.libra_dir().unwrap(),
            &run_dir,
            run_id,
            TaskWorkspaceKind::Workspace,
        )
        .unwrap();
        store.record_workspace(&id, &descriptor).unwrap();
        assert!(store.mark_cancelled(&id).unwrap());
        let path = store.state_path(&id).unwrap();
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["workspace_descriptor"]["layout_version"] = serde_json::json!(99);
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store.mark_cancel_requested(&id).is_err());
        assert!(store.cleanup_workspaces(&id).is_err());
        assert!(store.clean_run(&id).is_err());
        assert!(descriptor.canonical_path.exists());
        assert!(has_task_workspace_intents(&run_dir).unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// §C.4.3: publishing an objectized blob holds the repository
    /// maintenance lock across the manifest write that roots it — the
    /// investigate store's own copy of the invariant, not the review one's.
    #[test]
    fn publication_holds_the_lock_across_the_manifest_write() {
        let (dir, store) = store();
        let libra_dir = dir.path().join(".libra");
        let mut observed_lock_held = false;
        let oid = store
            .objectize_and_publish(b"findings body", |_oid| {
                // Inside the publication window an outside acquirer must be
                // refused. This process holds it shared, and a shared hold is
                // never upgradable, so the refusal here is the one another
                // process would get.
                observed_lock_held =
                    crate::internal::maintenance_lock::MaintenanceLock::try_exclusive(
                        &libra_dir,
                        std::time::Duration::from_millis(50),
                    )
                    .expect("probe")
                    .is_none();
                Ok(())
            })
            .expect("publish");
        assert!(!oid.is_empty());
        assert!(
            observed_lock_held,
            "the lock must be held while the manifest is being written"
        );
        assert!(libra_dir.join("maintenance.lock").exists());
    }

    /// Tripwire for the structural boundary.
    ///
    /// The boundary itself is the module system: the object writer lives in
    /// the private `raw_object` module and its signature demands a held
    /// `MaintenanceLock`, so no site can objectize bytes without taking the
    /// lock — that is not something a test enforces. This only catches the
    /// cheaper regression of someone adding a second call inside the one
    /// function that already holds a guard and then publishing later.
    #[test]
    fn the_object_writer_has_exactly_one_caller() {
        let source = include_str!("store.rs");
        // Split so this test's own text is not a match.
        let needle = concat!("raw_object::", "write(");
        let calls = source.matches(needle).count();
        assert_eq!(
            calls, 1,
            "the object writer must be called only from objectize_and_publish, which holds the \
             maintenance lock across the publication"
        );
    }

    /// E8-libra manifest contract: exactly the 12 keys, no more, no less,
    /// with `kind = "investigate"` (`agent.md:876` / `agent.md:1321`).
    #[test]
    fn manifest_serializes_exactly_the_e8_key_set_with_investigate_kind() {
        let manifest = InvestigateManifest {
            schema_version: INVESTIGATE_MANIFEST_SCHEMA_VERSION,
            run_id: "r1".into(),
            kind: INVESTIGATE_RUN_KIND.into(),
            agents: vec!["codex".into()],
            starting_sha: "abc123".into(),
            target_scope: "why is startup slow".into(),
            terminal_state: Some(InvestigateTerminalState::Quorum),
            created_at: utc_timestamp(),
            updated_at: utc_timestamp(),
            findings_oid: None,
            redaction_report: RedactionReportSummary::default(),
            manual_attach: Vec::new(),
            workspace_descriptor: None,
        };
        let value = serde_json::to_value(&manifest).expect("manifest to json");
        let keys: BTreeSet<String> = value
            .as_object()
            .expect("manifest is a json object")
            .keys()
            .cloned()
            .collect();
        let expected: BTreeSet<String> = [
            "schema_version",
            "run_id",
            "kind",
            "agents",
            "starting_sha",
            "target_scope",
            "terminal_state",
            "created_at",
            "updated_at",
            "findings_oid",
            "redaction_report",
            "manual_attach",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(
            keys, expected,
            "manifest.json must carry exactly the E8 keys"
        );
        assert_eq!(value["kind"], "investigate");
        assert_eq!(value["manual_attach"], serde_json::json!([]));
        assert_eq!(value["findings_oid"], serde_json::Value::Null);
    }

    /// state.json round-trips and carries every E8-entire round-robin
    /// field (plan.md:995 / agent.md:869).
    #[test]
    fn state_round_trips_with_all_round_robin_fields() {
        let (_dir, store) = store();
        let agents = vec!["codex".to_string(), "opencode".to_string()];
        let state = store
            .create_run("run-a", "why slow", &agents, 6, 2, "sha-1")
            .expect("create");
        assert!(!state.is_terminal());
        assert_eq!(state.turn, 0);
        assert_eq!(state.next_agent_idx, 0);
        assert_eq!(state.findings_doc, INVESTIGATE_FINDINGS_DOC);

        // The serialized object must contain every named field.
        let value = serde_json::to_value(&state).expect("state to json");
        let object = value.as_object().expect("state is object");
        for key in [
            "run_id",
            "topic",
            "agents",
            "max_turns",
            "quorum",
            "completed_rounds",
            "turn",
            "next_agent_idx",
            "stances",
            "findings_doc",
            "starting_sha",
            "started_at",
            "updated_at",
            "pending_turn",
        ] {
            assert!(object.contains_key(key), "state.json missing `{key}`");
        }

        // Double-create fails loudly.
        let err = store
            .create_run("run-a", "x", &agents, 6, 2, "sha-1")
            .expect_err("duplicate create");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        // Round-trip a paused mutation.
        store
            .update_state("run-a", |state| {
                state.stances.push(StanceEntry {
                    turn: 1,
                    agent_idx: 0,
                    slug: "codex".into(),
                    disposition: StanceDisposition::Continuing,
                    summary: "looking".into(),
                    exit_code: Some(0),
                    stdout_truncated: false,
                });
                state.turn = 1;
                state.next_agent_idx = 1;
                state.pending_turn = Some(PendingTurn {
                    turn: 2,
                    agent_idx: 1,
                    slug: "opencode".into(),
                    reason: PauseReason::Stalled,
                    detail: None,
                });
            })
            .expect("update");
        let reloaded = store.load_state("run-a").expect("load").expect("state");
        assert!(reloaded.is_paused());
        assert_eq!(reloaded.turn, 1);
        assert_eq!(
            reloaded.pending_turn.as_ref().unwrap().reason,
            PauseReason::Stalled
        );
    }

    #[test]
    fn concluding_agent_count_is_distinct_by_slug() {
        let (_dir, store) = store();
        store
            .create_run("run-q", "t", &["a".into(), "b".into()], 10, 2, "sha")
            .expect("create");
        store
            .update_state("run-q", |state| {
                let mk = |turn, idx, slug: &str, d| StanceEntry {
                    turn,
                    agent_idx: idx,
                    slug: slug.into(),
                    disposition: d,
                    summary: String::new(),
                    exit_code: Some(0),
                    stdout_truncated: false,
                };
                state
                    .stances
                    .push(mk(1, 0, "a", StanceDisposition::Concluding));
                // Same agent concluding twice → still counts once.
                state
                    .stances
                    .push(mk(3, 0, "a", StanceDisposition::Concluding));
                state
                    .stances
                    .push(mk(2, 1, "b", StanceDisposition::Continuing));
            })
            .expect("update");
        let state = store.load_state("run-q").expect("load").expect("state");
        assert_eq!(state.concluding_agent_count(), 1);
    }

    #[test]
    fn stance_disposition_classification_is_conservative() {
        assert_eq!(
            classify_stance_disposition("I conclude the leak is in cache.rs"),
            StanceDisposition::Concluding
        );
        assert_eq!(
            classify_stance_disposition("STANCE: concluding\nroot cause found"),
            StanceDisposition::Concluding
        );
        assert_eq!(
            classify_stance_disposition("still investigating, need another pass"),
            StanceDisposition::Continuing
        );
        assert_eq!(
            classify_stance_disposition(""),
            StanceDisposition::Continuing
        );
    }

    #[test]
    fn list_is_keyset_ordered_and_paginates_and_ignores_review_runs() {
        let (_dir, store) = store();
        for (run_id, started_at) in [
            ("run-a", "2026-07-01T00:00:00.000000Z"),
            ("run-b", "2026-07-02T00:00:00.000000Z"),
            ("run-c", "2026-07-02T00:00:00.000000Z"),
            ("run-d", "2026-07-03T00:00:00.000000Z"),
        ] {
            let mut state = store
                .create_run(run_id, "t", &["codex".into()], 4, 1, "sha")
                .expect("create");
            state.started_at = started_at.to_string();
            state.updated_at = started_at.to_string();
            store.write_state(&state).expect("write");
        }
        // A foreign (review-kind) directory must be ignored by list.
        let review_dir = store.runs_root().join("review-run");
        fs::create_dir_all(&review_dir).expect("review dir");
        fs::write(
            review_dir.join("state.json"),
            serde_json::json!({
                "schema_version": 1, "run_id": "review-run", "kind": "review",
                "agents": [], "starting_sha": "s", "target_scope": "sc",
                "terminal_state": null, "created_at": "2026-07-09T00:00:00.000000Z",
                "updated_at": "2026-07-09T00:00:00.000000Z"
            })
            .to_string(),
        )
        .expect("write review state");

        let all = store.list_runs().expect("list");
        let ids: Vec<&str> = all.iter().map(|r| r.run_id.as_str()).collect();
        assert_eq!(ids, ["run-d", "run-c", "run-b", "run-a"]);

        let page1 = store.list_runs_page(None, 3).expect("page1");
        assert_eq!(page1.items.len(), 3);
        assert!(page1.has_more);
        let cursor = page1.next_cursor.clone().expect("cursor");
        assert_eq!(cursor.run_id, "run-b");
        let page2 = store.list_runs_page(Some(&cursor), 3).expect("page2");
        assert_eq!(page2.items.len(), 1);
        assert!(!page2.has_more);
        let mut walked: Vec<String> = page1
            .items
            .iter()
            .chain(page2.items.iter())
            .map(|r| r.run_id.clone())
            .collect();
        walked.sort();
        assert_eq!(walked, ["run-a", "run-b", "run-c", "run-d"]);
    }

    #[test]
    fn cancel_mark_and_clean_only_touch_investigate_runs() {
        let (_dir, store) = store();
        store
            .create_run("run-x", "t", &["codex".into()], 4, 1, "sha")
            .expect("create");
        assert!(!store.cancel_requested("run-x"));
        assert!(store.mark_cancel_requested("run-x").expect("mark"));
        assert!(store.cancel_requested("run-x"));

        assert!(store.mark_cancelled("run-x").expect("cancel"));
        let state = store.load_state("run-x").expect("load").expect("state");
        assert_eq!(
            state.terminal_state,
            Some(InvestigateTerminalState::Cancelled)
        );
        assert!(!store.mark_cancelled("run-x").expect("cancel again"));

        assert!(store.clean_run("run-x").expect("clean"));
        assert!(!store.clean_run("run-x").expect("clean missing"));

        store
            .create_run("run-y", "t", &["codex".into()], 4, 1, "sha")
            .expect("create");
        assert!(store.mark_cancelled("run-y").expect("finish run-y"));
        store
            .create_run("keep-paused", "t", &["codex".into()], 4, 1, "sha")
            .expect("create nonterminal survivor");
        let paused_path = store.state_path("keep-paused").unwrap();
        let paused_bytes = fs::read(&paused_path).unwrap();
        // A review-kind dir must survive clean_all.
        let review_dir = store.runs_root().join("keep-review");
        fs::create_dir_all(&review_dir).expect("review dir");
        fs::write(
            review_dir.join("state.json"),
            serde_json::json!({"kind": "review"}).to_string(),
        )
        .expect("write");
        assert_eq!(store.clean_all().expect("clean all"), 1);
        assert_eq!(fs::read(&paused_path).unwrap(), paused_bytes);
        assert_eq!(store.clean_all().expect("only nonterminal survivors"), 0);
        assert_eq!(fs::read(&paused_path).unwrap(), paused_bytes);
        assert!(review_dir.exists(), "review runs must not be swept");
    }

    #[cfg(unix)]
    #[test]
    fn fix_rg_scoped_03_cleanup_boundary() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        fn make_terminal(s: &InvestigateRunStore, id: &str) {
            s.create_run(id, "t", &["codex".into()], 4, 1, "sha")
                .unwrap();
            assert!(s.mark_cancelled(id).unwrap());
        }
        fn readonly_input(root: &Path) -> PathBuf {
            let input = root.join("checkpoint-input");
            fs::create_dir_all(input.join("nested")).unwrap();
            fs::write(input.join("nested/payload"), b"captured ordinary").unwrap();
            fs::set_permissions(
                input.join("nested/payload"),
                fs::Permissions::from_mode(0o444),
            )
            .unwrap();
            fs::set_permissions(input.join("nested"), fs::Permissions::from_mode(0o555)).unwrap();
            fs::set_permissions(&input, fs::Permissions::from_mode(0o555)).unwrap();
            input
        }
        let (temp, store) = store();
        store
            .create_run("unfinished", "t", &["codex".into()], 4, 1, "sha")
            .unwrap();
        let paused = store.state_path("unfinished").unwrap();
        let bytes = fs::read(&paused).unwrap();
        assert_eq!(
            store.clean_run("unfinished").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(store.clean_all().unwrap(), 0);
        assert_eq!(fs::read(&paused).unwrap(), bytes);

        let other = super::super::super::review::store::ReviewRunStore::new(store.sessions_root());
        other
            .create_run("foreign", &["codex".into()], "sha", "scope")
            .unwrap();
        assert!(other.mark_cancelled("foreign").unwrap());
        let foreign_state = fs::read(other.state_path("foreign").unwrap()).unwrap();
        assert!(store.clean_run("foreign").is_err());
        assert_eq!(store.clean_all().unwrap(), 0);
        assert_eq!(
            fs::read(other.state_path("foreign").unwrap()).unwrap(),
            foreign_state
        );

        let outside = temp.path().join("outside");
        fs::write(&outside, b"outside sentinel").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o444)).unwrap();
        make_terminal(&store, "finished");
        let root = store.run_dir("finished").unwrap();
        let input = readonly_input(&root);
        // Fixture construction only; production starts with real readonly input.
        fs::set_permissions(input.join("nested"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&outside, input.join("nested/outside-link")).unwrap();
        fs::set_permissions(input.join("nested"), fs::Permissions::from_mode(0o555)).unwrap();
        assert!(store.clean_run("finished").unwrap());
        assert!(!root.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"outside sentinel");
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert!(!store.clean_run("finished").unwrap());

        make_terminal(&store, "corrupt");
        fs::write(store.state_path("corrupt").unwrap(), b"{ broken state").unwrap();
        let corrupt_input = readonly_input(&store.run_dir("corrupt").unwrap());
        assert_eq!(
            store.clean_all().unwrap(),
            0,
            "bulk cannot use corrupt-state fallback"
        );
        assert_eq!(
            fs::metadata(&corrupt_input).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert!(
            store.clean_run("corrupt").unwrap(),
            "specific valid terminal manifest recovery"
        );

        // Exercise the real first state-write API with the original unfinished
        // manifest: both direct and library bulk cleanup must remain possible.
        store
            .create_run("state-first", "t", &["codex".into()], 4, 1, "sha")
            .unwrap();
        assert!(
            store
                .update_state("state-first", |state| {
                    state.terminal_state = Some(InvestigateTerminalState::Cancelled);
                })
                .unwrap()
        );
        assert!(
            store
                .load_manifest("state-first")
                .unwrap()
                .unwrap()
                .terminal_state
                .is_none()
        );
        readonly_input(&store.run_dir("state-first").unwrap());
        assert_eq!(store.clean_all().unwrap(), 1);
        store
            .create_run("state-first-direct", "t", &["codex".into()], 4, 1, "sha")
            .unwrap();
        assert!(
            store
                .update_state("state-first-direct", |state| {
                    state.terminal_state = Some(InvestigateTerminalState::Cancelled);
                })
                .unwrap()
        );
        readonly_input(&store.run_dir("state-first-direct").unwrap());
        assert!(store.clean_run("state-first-direct").unwrap());

        for (id, field, value) in [
            ("bad-kind", "kind", serde_json::json!("foreign")),
            ("bad-id", "run_id", serde_json::json!("different-run")),
            ("bad-schema", "schema_version", serde_json::json!(99)),
            (
                "bad-terminal",
                "terminal_state",
                serde_json::json!("quorum"),
            ),
        ] {
            make_terminal(&store, id);
            let manifest = store.manifest_path(id).unwrap();
            let mut doc: serde_json::Value =
                serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            doc[field] = value;
            fs::write(&manifest, serde_json::to_vec(&doc).unwrap()).unwrap();
            let state_before = fs::read(store.state_path(id).unwrap()).unwrap();
            let input = readonly_input(&store.run_dir(id).unwrap());
            assert!(store.clean_run(id).is_err());
            assert_eq!(store.clean_all().unwrap(), 0);
            assert_eq!(
                fs::read(store.state_path(id).unwrap()).unwrap(),
                state_before
            );
            assert_eq!(
                fs::metadata(&input).unwrap().permissions().mode() & 0o777,
                0o555
            );
            // Test teardown after the refusal has been proved, never a bypass.
            fs::set_permissions(&input, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(input.join("nested"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        make_terminal(&store, "parseable-foreign");
        fs::write(
            store.state_path("parseable-foreign").unwrap(),
            br#"{"kind":"foreign"}"#,
        )
        .unwrap();
        assert!(
            store.clean_run("parseable-foreign").is_err(),
            "valid foreign JSON cannot use the own terminal manifest"
        );
        assert_eq!(store.clean_all().unwrap(), 0);
        make_terminal(&store, "deadline");
        let root = store.run_dir("deadline").unwrap();
        let input = readonly_input(&root);
        let expired = ScopedIoBudget {
            deadline: Instant::now(),
            cancelled: Arc::new(|| false),
        };
        assert!(
            store
                .clean_run_with_budget("deadline", false, &expired)
                .is_err()
        );
        assert_eq!(
            fs::metadata(&input).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::read(input.join("nested/payload")).unwrap(),
            b"captured ordinary"
        );
        assert!(store.clean_run("deadline").unwrap());
        make_terminal(&store, "locked");
        let lock = store.try_lock_run("locked").unwrap();
        assert_eq!(store.clean_all().unwrap(), 0);
        assert!(store.run_dir("locked").unwrap().exists());
        drop(lock);
        assert_eq!(store.clean_all().unwrap(), 1);

        // Root, ancestor and metadata symlinks are refused before input chmod.
        make_terminal(&store, "linked-target");
        let target = store.run_dir("linked-target").unwrap();
        let input = readonly_input(&target);
        let link = store.run_dir("linked-root").unwrap();
        symlink(&target, &link).unwrap();
        assert!(store.clean_run("linked-root").is_err());
        fs::remove_file(&link).unwrap();
        let sessions_link = temp.path().join("linked-sessions");
        symlink(store.sessions_root(), &sessions_link).unwrap();
        let through_link = InvestigateRunStore::new(&sessions_link);
        assert!(through_link.clean_run("linked-target").is_err());
        fs::remove_file(&sessions_link).unwrap();
        for name in ["state.json", "manifest.json"] {
            let path = target.join(name);
            let saved = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            symlink(&outside, &path).unwrap();
            assert!(store.clean_run("linked-target").is_err());
            assert_eq!(
                fs::metadata(&input).unwrap().permissions().mode() & 0o777,
                0o555
            );
            fs::remove_file(&path).unwrap();
            fs::write(&path, saved).unwrap();
        }
        assert!(store.clean_run("linked-target").unwrap());

        make_terminal(&store, "over-metadata");
        let root = store.run_dir("over-metadata").unwrap();
        let input = readonly_input(&root);
        let state_path = store.state_path("over-metadata").unwrap();
        let state = fs::read(&state_path).unwrap();
        File::options()
            .write(true)
            .open(&state_path)
            .unwrap()
            .set_len(64 * 1024 * 1024 + 1)
            .unwrap();
        assert!(store.clean_run("over-metadata").is_err());
        assert_eq!(
            fs::metadata(&input).unwrap().permissions().mode() & 0o777,
            0o555
        );
        fs::write(&state_path, state).unwrap();
        assert!(store.clean_run("over-metadata").unwrap());

        make_terminal(&store, "over-input");
        let root = store.run_dir("over-input").unwrap();
        let input = root.join("checkpoint-input");
        fs::create_dir(&input).unwrap();
        for n in 0..4097 {
            fs::write(input.join(format!("f-{n:04}")), b"bounded").unwrap();
        }
        fs::set_permissions(&input, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(store.clean_run("over-input").is_err());
        assert_eq!(
            fs::metadata(&input).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(fs::read_dir(&input).unwrap().count(), 4097);
        fs::set_permissions(&input, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(&input).unwrap();
        assert!(store.clean_run("over-input").unwrap());
        make_terminal(&store, "bulk-finished");
        readonly_input(&store.run_dir("bulk-finished").unwrap());
        assert_eq!(store.clean_all().unwrap(), 1);
        assert!(!store.run_dir("bulk-finished").unwrap().exists());
        assert_eq!(fs::read(&outside).unwrap(), b"outside sentinel");
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }

    #[test]
    fn run_id_validation_blocks_traversal() {
        let (_dir, store) = store();
        for bad in ["", "../evil", "a/b", "a\\b", "..", "run id"] {
            assert!(
                store.run_dir(bad).is_err(),
                "run id '{bad}' must be rejected"
            );
        }
        assert!(store.run_dir("0e6f0a1c-run_1").is_ok());
    }

    /// The run lock is exclusive: a second acquisition while the first is
    /// held fails closed with `WouldBlock` (plan.md:997), and releasing
    /// the first makes the run lockable again.
    #[cfg(unix)]
    #[test]
    fn run_lock_is_exclusive_and_fails_closed() {
        let (_dir, store) = store();
        store
            .create_run("run-lock", "t", &["codex".into()], 4, 1, "sha")
            .expect("create");
        let guard = store.try_lock_run("run-lock").expect("first lock");
        let err = store
            .try_lock_run("run-lock")
            .expect_err("second lock must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(guard);
        // Released — lockable again.
        let _again = store
            .try_lock_run("run-lock")
            .expect("relock after release");

        // Locking a missing run is NotFound.
        assert_eq!(
            store.try_lock_run("nope").expect_err("missing run").kind(),
            io::ErrorKind::NotFound
        );
    }
}
