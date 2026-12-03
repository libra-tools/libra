//! MCP recoverable write session, write quota ledger, and actor-scoped checkpoint
//! storage (plan-20261019 MC-06, MC-07, ADR-MC-05, ADR-MC-06).
//!
//! All write tools enter through [`McpWriteSession`], which holds the per-actor
//! private lock (`<shared_storage>/mcp/actors/<actor>.write.lock`), reconciles
//! interrupted `pending` operations at startup, serializes cross-actor writes
//! via `<shared_storage>/mcp/repo.write.lock`, enforces the repository-wide
//! write quota (`agent_mcp_usage`), and guards each write call with a hard
//! process-terminating deadline so locks are always released on stall.
//!
//! Both SQLite (`agent_mcp_*` tables in `<shared_storage>/libra.db`) and Redb
//! (`<shared_storage>/mcp/store.redb` via `MultiWriter` opener) are supported
//! with identical transactional semantics.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "storage-sqlite")]
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, Statement,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    lock::{
        PinnedStorageRoot, PrivateLockError, PrivateLockGuard, acquire_private_lock_under_root,
        pin_storage_root,
    },
    protocol::ToolInvokeError,
};
#[cfg(feature = "storage-sqlite")]
use crate::internal::ai::agent_bridge::{ingress::BridgeSource, storage as bridge_storage};
use crate::{
    internal::{
        ai::agent_bridge::{
            authorization as bridge_auth,
            vcs::{self, ExpectedParent, HeadRef},
            vcs_port::{BridgeCommitRequest, bridge_vcs_port},
        },
        head::Head,
    },
    storage::StorageBackendKind,
};

/// Maximum UTF-8 byte length of a canonicalized `agent_mcp_intent.request_json`
/// or `result_json` payload (MC-06 AC-54).
pub const MAX_INTENT_PAYLOAD_BYTES: usize = 256 * 1024;

/// Default repository-wide write quota: maximum operation groups across all actors.
pub const DEFAULT_MAX_GROUPS: i64 = 10_000;

/// Default repository-wide write quota: maximum total payload bytes (512 MiB).
pub const DEFAULT_MAX_PAYLOAD_BYTES: i64 = 512 * 1024 * 1024;

/// Reserved upper bound for `result_json` while a write operation is in flight.
pub const RESULT_RESERVATION_BYTES: i64 = 256 * 1024;

/// Default hard write deadline; exceeding it terminates the process to release locks.
pub const DEFAULT_WRITE_DEADLINE: Duration = Duration::from_secs(120);

/// Maximum time a write tool waits for `<shared_storage>/mcp/repo.write.lock`.
pub const REPO_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default read-only actor when `--actor` is omitted without `--allow-write`.
pub const DEFAULT_READONLY_ACTOR: &str = "mcp";

/// Pure platform predicate for `--allow-write` (MC-06 AC-29/30, DEFER-MC-08).
pub const fn writes_supported_on_platform(is_unix: bool) -> bool {
    is_unix
}

/// Validate `--actor`: 1..=64 ASCII characters in `[A-Za-z0-9._-]`.
pub fn validate_actor(actor: &str) -> bool {
    !actor.is_empty()
        && actor.len() <= 64
        && actor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate client `operation_id`: 1..=128 ASCII characters in `[A-Za-z0-9._:-]`.
/// Deliberately forbids `~`, which separates actor and operation id.
pub fn validate_operation_id(op_id: &str) -> Result<(), String> {
    if op_id.is_empty() || op_id.len() > 128 {
        return Err("operation_id must be 1..=128 bytes of ASCII [A-Za-z0-9._:-]".to_string());
    }
    if !op_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(
            "operation_id may contain only ASCII [A-Za-z0-9._:-] (must not contain '~')"
                .to_string(),
        );
    }
    Ok(())
}

/// Stable repository-scoped session id for an MCP actor (ADR-MC-05).
pub fn bridge_session_id_for_actor(actor: &str) -> String {
    format!("mcp~{actor}")
}

/// Actor-qualified durable operation id (ADR-MC-05).
pub fn durable_operation_id(actor: &str, client_op_id: &str) -> String {
    format!("{actor}~{client_op_id}")
}

/// Actor-qualified checkpoint id derived from a client `operation_id` (ADR-MC-05).
pub fn checkpoint_id_for(actor: &str, client_op_id: &str) -> String {
    format!("{actor}~ck~{client_op_id}")
}

/// Errors returned while opening an [`McpWriteSession`].
#[derive(Debug)]
pub enum WriteSessionOpenError {
    /// Usage/policy error (`LBR-CLI-002`, exit code 129).
    Usage(String),
    /// Fatal lock, permission, or storage error (non-zero exit).
    Fatal(String),
}

impl std::fmt::Display for WriteSessionOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(msg) | Self::Fatal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for WriteSessionOpenError {}

/// Single MCP checkpoint row returned to MC-07 read tools.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpCheckpointEntry {
    pub checkpoint_id: String,
    pub bridge_session_id: String,
    pub agent_checkpoint_id: Option<String>,
    pub target_oid: Option<String>,
    pub created_at: i64,
}

/// Snapshot of MCP durable state used by dual-backend verification tests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpStoreSnapshot {
    pub sessions: Vec<McpSessionRecord>,
    pub operations: Vec<McpOperationRecord>,
    pub checkpoints: Vec<McpCheckpointEntry>,
    pub links: Vec<McpLinkRecord>,
    pub intents: Vec<McpIntentRecord>,
    pub usage: Option<McpUsageRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpSessionRecord {
    pub bridge_session_id: String,
    pub source: String,
    pub repository_id: String,
    pub worktree_id: Option<String>,
    pub workspace_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_id: Option<String>,
    pub session_state: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpOperationRecord {
    pub operation_id: String,
    pub bridge_session_id: String,
    pub method: String,
    pub params_digest: String,
    pub repository_id: String,
    pub workspace_id: Option<String>,
    pub status: String,
    pub result_digest: Option<String>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct McpLinkRecord {
    pub bridge_session_id: String,
    pub source_type: String,
    pub source_id: String,
    pub target_type: String,
    pub target_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpIntentRecord {
    pub operation_id: String,
    pub tool: String,
    pub request_json: String,
    pub created_at: i64,
    pub result_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpUsageRecord {
    pub groups: i64,
    pub payload_bytes: i64,
}

/// Active `--allow-write` session for one MCP actor inside one repository.
#[derive(Debug)]
pub struct McpWriteSession {
    pinned_storage: Arc<PinnedStorageRoot>,
    repository_id: String,
    actor: String,
    bridge_session_id: String,
    _actor_lock: PrivateLockGuard,
}

impl McpWriteSession {
    /// Open a write session for `actor` in the repository rooted at shared
    /// `storage`. Pins and verifies the storage root directory inode, acquires
    /// the private per-actor lock directly beneath the pinned descriptor, and
    /// runs startup pending reconciliation before returning.
    pub async fn open(storage: PathBuf, actor: String) -> Result<Self, WriteSessionOpenError> {
        if !writes_supported_on_platform(cfg!(unix)) {
            return Err(WriteSessionOpenError::Usage(
                "libra agent mcp: --allow-write is only supported on Unix platforms".to_string(),
            ));
        }
        if !validate_actor(&actor) {
            return Err(WriteSessionOpenError::Usage(format!(
                "libra agent mcp: --actor '{actor}' must match [A-Za-z0-9._-]{{1,64}}"
            )));
        }

        let pinned_storage = Arc::new(pin_storage_root(&storage).map_err(|err| match err {
            PrivateLockError::UnsupportedPlatform => WriteSessionOpenError::Usage(
                "libra agent mcp: --allow-write is only supported on Unix platforms".to_string(),
            ),
            other => WriteSessionOpenError::Fatal(format!("libra agent mcp: {other}")),
        })?);
        let actor_lock_name = format!("{actor}.write.lock");
        let actor_lock = acquire_private_lock_under_root(
            &pinned_storage,
            &["mcp", "actors"],
            &actor_lock_name,
            None,
        )
        .map_err(|err| match err {
            PrivateLockError::Busy { .. } => WriteSessionOpenError::Usage(format!(
                "libra agent mcp: another --allow-write process is already active for actor '{actor}'"
            )),
            PrivateLockError::UnsupportedPlatform => WriteSessionOpenError::Usage(
                "libra agent mcp: --allow-write is only supported on Unix platforms".to_string(),
            ),
            other => WriteSessionOpenError::Fatal(format!("libra agent mcp: {other}")),
        })?;

        let storage_path = pinned_storage.path().to_path_buf();
        let repository_id = super::stdio::repository_id_for_storage(&storage_path).await;
        if repository_id == "unavailable" {
            return Err(WriteSessionOpenError::Fatal(
                "libra agent mcp: repository identity (libra.repoid) is unavailable".to_string(),
            ));
        }

        let bridge_session_id = bridge_session_id_for_actor(&actor);
        pinned_storage
            .verify_still_matches()
            .map_err(|err| WriteSessionOpenError::Fatal(format!("libra agent mcp: {err}")))?;
        reconcile_pending_for_actor(&storage_path, &repository_id, &bridge_session_id)
            .await
            .map_err(|err| {
                WriteSessionOpenError::Fatal(format!(
                    "libra agent mcp: startup pending reconciliation failed: {}",
                    err.message
                ))
            })?;

        Ok(Self {
            pinned_storage,
            repository_id,
            actor,
            bridge_session_id,
            _actor_lock: actor_lock,
        })
    }

    pub fn storage(&self) -> &Path {
        self.pinned_storage.path()
    }

    pub fn repository_id(&self) -> &str {
        &self.repository_id
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    pub fn bridge_session_id(&self) -> &str {
        &self.bridge_session_id
    }

    /// Execute one write tool call under the hard write deadline watchdog.
    pub fn run_write_tool(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<Value, ToolInvokeError> {
        let _watchdog = WriteDeadlineGuard::start(write_deadline());
        self.pinned_storage.verify_still_matches().map_err(|err| {
            ToolInvokeError::internal(format!("MCP storage root verification failed: {err}"))
        })?;
        let pinned_storage = Arc::clone(&self.pinned_storage);
        let repository_id = self.repository_id.clone();
        let actor = self.actor.clone();
        let bridge_session_id = self.bridge_session_id.clone();
        let args = arguments.clone();
        let name = tool_name.to_string();

        run_async_in_write_context(move || async move {
            match name.as_str() {
                "libra_checkpoint_create" => {
                    execute_checkpoint_create(
                        &pinned_storage,
                        &repository_id,
                        &actor,
                        &bridge_session_id,
                        &args,
                    )
                    .await
                }
                "libra_commit" => {
                    execute_commit(
                        &pinned_storage,
                        &repository_id,
                        &actor,
                        &bridge_session_id,
                        &args,
                    )
                    .await
                }
                #[cfg(debug_assertions)]
                "libra_test_repo_write"
                    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1") =>
                {
                    execute_test_repo_write(
                        &pinned_storage,
                        &repository_id,
                        &actor,
                        &bridge_session_id,
                        &args,
                    )
                    .await
                }
                other => Err(ToolInvokeError::invalid_params(format!(
                    "unsupported MCP write tool '{other}'"
                ))),
            }
        })
    }
}

/// Watchdog that exits the process with a non-zero status if a write tool
/// exceeds [`write_deadline`] so the OS immediately releases all file locks.
struct WriteDeadlineGuard {
    cancel: Option<mpsc::Sender<()>>,
}

impl WriteDeadlineGuard {
    fn start(deadline: Duration) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || match rx.recv_timeout(deadline) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::error!(
                    deadline_ms = deadline.as_millis() as u64,
                    "MCP write tool exceeded hard deadline; terminating process to release locks"
                );
                eprintln!(
                    "libra agent mcp: write tool exceeded hard deadline ({} ms); terminating to release locks",
                    deadline.as_millis()
                );
                std::process::exit(1);
            }
        });
        Self { cancel: Some(tx) }
    }
}

impl Drop for WriteDeadlineGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(());
        }
    }
}

fn write_deadline() -> Duration {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Ok(raw) = std::env::var("LIBRA_MCP_TEST_WRITE_DEADLINE_MS")
        && let Ok(ms) = raw.parse::<u64>()
        && ms > 0
    {
        return Duration::from_millis(ms);
    }
    DEFAULT_WRITE_DEADLINE
}

fn max_groups_quota() -> i64 {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Ok(raw) = std::env::var("LIBRA_MCP_TEST_MAX_GROUPS")
        && let Ok(limit) = raw.parse::<i64>()
        && limit >= 0
    {
        return limit;
    }
    DEFAULT_MAX_GROUPS
}

fn max_payload_bytes_quota() -> i64 {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Ok(raw) = std::env::var("LIBRA_MCP_TEST_MAX_PAYLOAD_BYTES")
        && let Ok(limit) = raw.parse::<i64>()
        && limit >= 0
    {
        return limit;
    }
    DEFAULT_MAX_PAYLOAD_BYTES
}

fn record_quota_read_rows(rows: usize) {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Ok(path) = std::env::var("LIBRA_MCP_TEST_QUOTA_READ_ROWS_FILE")
    {
        let _ = std::fs::write(path, rows.to_string());
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = rows;
    }
}

fn maybe_trigger_crash_point(point: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var("LIBRA_MCP_TEST_CRASH_POINT").ok().as_deref() == Some(point)
    {
        std::process::exit(99);
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = point;
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn run_async_in_write_context<Make, F, T>(make_future: Make) -> Result<T, ToolInvokeError>
where
    Make: FnOnce() -> F + Send,
    F: std::future::Future<Output = Result<T, ToolInvokeError>>,
    T: Send,
{
    let hash_kind = git_internal::hash::get_hash_kind();
    let run_local = move || {
        git_internal::hash::set_hash_kind(hash_kind);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                ToolInvokeError::internal(format!("failed to create MCP write runtime: {err}"))
            })?;
        rt.block_on(make_future())
    };
    if tokio::runtime::Handle::try_current().is_err() {
        run_local()
    } else {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("mcp-write-rt".to_string())
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(scope, run_local)
                .map_err(|err| {
                    ToolInvokeError::internal(format!(
                        "failed to spawn MCP write worker thread: {err}"
                    ))
                })?
                .join()
                .map_err(|_| ToolInvokeError::internal("MCP write worker thread panicked"))?
        })
    }
}

fn acquire_repo_lock_for_storage(
    pinned_storage: &PinnedStorageRoot,
) -> Result<PrivateLockGuard, ToolInvokeError> {
    let guard = acquire_private_lock_under_root(
        pinned_storage,
        &["mcp"],
        "repo.write.lock",
        Some(REPO_LOCK_WAIT_TIMEOUT),
    )
    .map_err(|err| match err {
        PrivateLockError::Busy { .. } => ToolInvokeError::timeout(
            "timed out waiting 30 s for the MCP repository write lock; retry shortly",
        ),
        other => ToolInvokeError::internal(format!(
            "could not acquire MCP repository write lock: {other}"
        )),
    })?;
    pinned_storage.verify_still_matches().map_err(|err| {
        ToolInvokeError::internal(format!(
            "MCP storage root changed after repository lock acquisition: {err}"
        ))
    })?;
    Ok(guard)
}

fn parse_client_operation_id(arguments: &Value) -> Result<String, ToolInvokeError> {
    let Some(op_id) = arguments.get("operation_id").and_then(Value::as_str) else {
        return Err(ToolInvokeError::invalid_params(
            "operation_id is required and must be a string",
        ));
    };
    validate_operation_id(op_id).map_err(ToolInvokeError::invalid_params)?;
    Ok(op_id.to_string())
}

// ---------------------------------------------------------------------------
// Tool executors
// ---------------------------------------------------------------------------

async fn execute_checkpoint_create(
    pinned_storage: &PinnedStorageRoot,
    repository_id: &str,
    actor: &str,
    bridge_session_id: &str,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let storage = pinned_storage.path();
    let client_op_id = parse_client_operation_id(arguments)?;
    let durable_op_id = durable_operation_id(actor, &client_op_id);

    // Check existing operation/intent BEFORE acquiring the repo lock or reading
    // HEAD so replays succeed across worktrees, after HEAD advances, and at quota.
    if let Some(existing) = lookup_existing_operation(storage, &durable_op_id).await? {
        if existing.operation.status == "quarantined" {
            return Err(ToolInvokeError::denied(
                "operation is quarantined after an interrupted write; inspect repository state and issue a new operation_id",
            ));
        }
        let Some(intent) = existing.intent else {
            return Err(ToolInvokeError::denied(
                "operation exists without an intent record; inspect repository state and issue a new operation_id",
            ));
        };
        let intent_value: Value = serde_json::from_str(&intent.request_json).map_err(|_| {
            ToolInvokeError::internal("stored MCP intent request_json is not valid JSON")
        })?;
        let stored_client_args = intent_value
            .get("client_args")
            .cloned()
            .unwrap_or(Value::Null);
        if intent.tool != "libra_checkpoint_create" || &stored_client_args != arguments {
            return Err(ToolInvokeError::digest_conflict(
                "operation_id was previously used with different tool or parameters",
            ));
        }
        if existing.operation.status == "applied" {
            if let Some(result_json) = intent.result_json {
                let value: Value = serde_json::from_str(&result_json).map_err(|_| {
                    ToolInvokeError::internal("stored MCP intent result_json is not valid JSON")
                })?;
                return Ok(value);
            }
            let target_oid = intent_value["bridge_params"]["target_oid"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let checkpoint_id = intent_value["bridge_params"]["checkpoint_id"]
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| checkpoint_id_for(actor, &client_op_id));
            return Ok(checkpoint_result_value(
                &checkpoint_id,
                bridge_session_id,
                &client_op_id,
                &target_oid,
                false,
            ));
        }
        if existing.operation.status == "failed" {
            // Re-execute deterministic checkpoint creation using stored intent
            // without incrementing quota groups a second time (AC-36).
            let _repo_lock = acquire_repo_lock_for_storage(pinned_storage)?;
            let target_oid = intent_value["bridge_params"]["target_oid"]
                .as_str()
                .ok_or_else(|| {
                    ToolInvokeError::internal("stored checkpoint intent is missing target_oid")
                })?
                .to_string();
            let checkpoint_id = intent_value["bridge_params"]["checkpoint_id"]
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| checkpoint_id_for(actor, &client_op_id));
            let created = insert_checkpoint_row(
                storage,
                &checkpoint_id,
                bridge_session_id,
                None,
                Some(&target_oid),
                now_ms(),
            )
            .await?;
            maybe_trigger_crash_point("before_checkpoint_links");
            insert_checkpoint_links(storage, bridge_session_id, &checkpoint_id, &durable_op_id)
                .await?;
            let result_val = checkpoint_result_value(
                &checkpoint_id,
                bridge_session_id,
                &client_op_id,
                &target_oid,
                created,
            );
            let result_json = serde_json::to_string(&result_val)
                .map_err(|_| ToolInvokeError::internal("failed to serialize checkpoint result"))?;
            finalize_operation_applied(
                storage,
                &durable_op_id,
                &checkpoint_id,
                &result_json,
                false,
            )
            .await?;
            return Ok(result_val);
        }
        return Err(ToolInvokeError::denied(
            "operation is still pending; retry after the active writer finishes",
        ));
    }

    // Fresh operation: take the repository write lock, read this worktree's HEAD.
    let _repo_lock = acquire_repo_lock_for_storage(pinned_storage)?;
    let head = Head::current_commit_result()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("failed to read HEAD: {err}")))?;
    let Some(head_oid) = head else {
        return Err(ToolInvokeError::denied(
            "cannot create an MCP checkpoint on an unborn HEAD; create an initial commit first",
        ));
    };
    let head_oid_str = head_oid.to_string();
    let checkpoint_id = checkpoint_id_for(actor, &client_op_id);
    let bridge_params = json!({
        "checkpoint_id": checkpoint_id,
        "operation_id": durable_op_id,
        "session_id": bridge_session_id,
        "target_oid": head_oid_str,
    });
    let request_value = json!({
        "bridge_params": bridge_params,
        "client_args": arguments,
        "method": "checkpoint.create",
    });
    let request_json = serde_json::to_string(&request_value).map_err(|_| {
        ToolInvokeError::internal("failed to serialize canonical checkpoint request")
    })?;
    if request_json.len() > MAX_INTENT_PAYLOAD_BYTES {
        return Err(ToolInvokeError::payload_too_large(format!(
            "canonical MCP write request exceeds {MAX_INTENT_PAYLOAD_BYTES} UTF-8 bytes"
        )));
    }
    let bridge_params_str = serde_json::to_string(&bridge_params)
        .map_err(|_| ToolInvokeError::internal("failed to serialize bridge params for digest"))?;
    let params_digest = sha256_hex(bridge_params_str.as_bytes());

    admit_fresh_write_operation(
        storage,
        &AdmitWriteInput {
            repository_id,
            actor,
            bridge_session_id,
            durable_op_id: &durable_op_id,
            tool: "libra_checkpoint_create",
            method: "checkpoint.create",
            params_digest: &params_digest,
            request_json: &request_json,
            now_ms: now_ms(),
        },
    )
    .await?;

    maybe_trigger_crash_point("before_checkpoint_insert");

    let created = insert_checkpoint_row(
        storage,
        &checkpoint_id,
        bridge_session_id,
        None,
        Some(&head_oid_str),
        now_ms(),
    )
    .await?;

    maybe_trigger_crash_point("before_checkpoint_links");

    insert_checkpoint_links(storage, bridge_session_id, &checkpoint_id, &durable_op_id).await?;

    let result_val = checkpoint_result_value(
        &checkpoint_id,
        bridge_session_id,
        &client_op_id,
        &head_oid_str,
        created,
    );
    let result_json = serde_json::to_string(&result_val)
        .map_err(|_| ToolInvokeError::internal("failed to serialize checkpoint result"))?;
    finalize_operation_applied(storage, &durable_op_id, &checkpoint_id, &result_json, true).await?;

    Ok(result_val)
}

fn checkpoint_result_value(
    checkpoint_id: &str,
    session_id: &str,
    client_op_id: &str,
    target_oid: &str,
    created: bool,
) -> Value {
    json!({
        "checkpoint_id": checkpoint_id,
        "created": created,
        "operation_id": client_op_id,
        "session_id": session_id,
        "target_oid": target_oid,
    })
}

async fn execute_commit(
    pinned_storage: &PinnedStorageRoot,
    repository_id: &str,
    actor: &str,
    bridge_session_id: &str,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let storage = pinned_storage.path();
    let client_op_id = parse_client_operation_id(arguments)?;
    let durable_op_id = durable_operation_id(actor, &client_op_id);
    let message = vcs::parse_commit_message(&Some(arguments.clone()))
        .map_err(|err| ToolInvokeError::invalid_params(err.message))?;

    let (expected_parent, expected_head_val) = match arguments.get("expected_head") {
        Some(Value::Null) => (ExpectedParent::Unborn, Value::Null),
        Some(Value::String(oid)) => {
            crate::internal::object_format::parse_repo_oid(oid).map_err(|_| {
                ToolInvokeError::invalid_params(format!(
                    "expected_head '{oid}' is not a valid object id"
                ))
            })?;
            (
                ExpectedParent::Commit(oid.clone()),
                Value::String(oid.clone()),
            )
        }
        _ => {
            return Err(ToolInvokeError::invalid_params(
                "libra_commit requires 'expected_head' (commit OID string or null)",
            ));
        }
    };
    let (expected_head_ref, expected_head_ref_val) = match arguments.get("expected_head_ref") {
        Some(Value::Null) => (HeadRef::Detached, Value::Null),
        Some(Value::String(branch)) if !branch.is_empty() => (
            HeadRef::Branch(branch.clone()),
            Value::String(branch.clone()),
        ),
        _ => {
            return Err(ToolInvokeError::invalid_params(
                "libra_commit requires 'expected_head_ref' (branch name or null)",
            ));
        }
    };
    let (expected_tree, expected_tree_str) =
        match arguments.get("expected_tree").and_then(Value::as_str) {
            Some(oid) => {
                let parsed = crate::internal::object_format::parse_repo_oid(oid).map_err(|_| {
                    ToolInvokeError::invalid_params(format!(
                        "expected_tree '{oid}' is not a valid object id"
                    ))
                })?;
                (parsed, oid.to_string())
            }
            None => {
                return Err(ToolInvokeError::invalid_params(
                    "libra_commit requires 'expected_tree' (staged tree OID string)",
                ));
            }
        };
    let allow_empty = match arguments.get("allow_empty") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(ToolInvokeError::invalid_params(
                "allow_empty must be a boolean",
            ));
        }
    };

    // Check existing operation/intent BEFORE acquiring the repo lock so replays
    // return the original commit id and quarantine/digest conflicts fail fast.
    if let Some(existing) = lookup_existing_operation(storage, &durable_op_id).await? {
        if existing.operation.status == "quarantined" {
            return Err(ToolInvokeError::denied(
                "operation is quarantined after an interrupted commit; inspect repository state and issue a new operation_id",
            ));
        }
        let Some(intent) = existing.intent else {
            return Err(ToolInvokeError::denied(
                "operation exists without an intent record; inspect repository state and issue a new operation_id",
            ));
        };
        let intent_value: Value = serde_json::from_str(&intent.request_json).map_err(|_| {
            ToolInvokeError::internal("stored MCP intent request_json is not valid JSON")
        })?;
        let stored_client_args = intent_value
            .get("client_args")
            .cloned()
            .unwrap_or(Value::Null);
        if intent.tool != "libra_commit" || &stored_client_args != arguments {
            return Err(ToolInvokeError::digest_conflict(
                "operation_id was previously used with different tool or parameters",
            ));
        }
        if existing.operation.status == "applied"
            && let Some(result_json) = intent.result_json
        {
            let value: Value = serde_json::from_str(&result_json).map_err(|_| {
                ToolInvokeError::internal("stored MCP intent result_json is not valid JSON")
            })?;
            return Ok(value);
        }
        return Err(ToolInvokeError::denied(
            "operation is not replayable in its current state; issue a new operation_id",
        ));
    }

    // Operator-injected approval for `--allow-write --actor <actor>` (ADR-MC-06 / MC-08 AC-14).
    let approval_json = json!({
        "approver": format!("operator:--allow-write:{actor}"),
        "decision": "approved",
    });
    let bridge_params = json!({
        "allow_empty": allow_empty,
        "approval": approval_json,
        "expected_head": expected_head_val,
        "expected_head_ref": expected_head_ref_val,
        "expected_tree": expected_tree_str,
        "message": message,
        "operation_id": durable_op_id,
        "session_id": bridge_session_id,
    });
    let parsed_approval = bridge_auth::Approval::from_params(&Some(bridge_params.clone()))
        .transpose()
        .map_err(|err| ToolInvokeError::invalid_params(err.message))?;
    bridge_auth::enforce("commit.create", parsed_approval.as_ref())
        .map_err(|err| ToolInvokeError::denied(err.message))?;

    let request_value = json!({
        "bridge_params": bridge_params,
        "client_args": arguments,
        "method": "commit.create",
    });
    let request_json = serde_json::to_string(&request_value)
        .map_err(|_| ToolInvokeError::internal("failed to serialize canonical commit request"))?;
    if request_json.len() > MAX_INTENT_PAYLOAD_BYTES {
        return Err(ToolInvokeError::payload_too_large(format!(
            "canonical MCP write request exceeds {MAX_INTENT_PAYLOAD_BYTES} UTF-8 bytes"
        )));
    }
    let bridge_params_str = serde_json::to_string(&bridge_params)
        .map_err(|_| ToolInvokeError::internal("failed to serialize bridge params for digest"))?;
    let params_digest = sha256_hex(bridge_params_str.as_bytes());

    let _repo_lock = acquire_repo_lock_for_storage(pinned_storage)?;

    // Hook pre-check BEFORE admitting or mutating anything: any runnable commit
    // hook refuses immediately with LBR-AGENT-035 (reason = "hooks_present") and
    // zero repository or MCP store writes (MC-08 AC-16..20).
    if let Err(err) = vcs::precheck_mcp_commit_hooks() {
        return Err(ToolInvokeError::denied_reason("hooks_present", err.message));
    }

    admit_fresh_write_operation(
        storage,
        &AdmitWriteInput {
            repository_id,
            actor,
            bridge_session_id,
            durable_op_id: &durable_op_id,
            tool: "libra_commit",
            method: "commit.create",
            params_digest: &params_digest,
            request_json: &request_json,
            now_ms: now_ms(),
        },
    )
    .await?;

    let commit_result = vcs::commit_create_fenced_refusing_hooks(
        &message,
        allow_empty,
        expected_parent,
        Some(expected_head_ref),
        Some(expected_tree),
    )
    .await;
    let mut result_val = match commit_result {
        Ok(value) => value,
        Err(err) => {
            finalize_operation_failed(storage, &durable_op_id).await?;
            if err.resource.as_deref() == Some("hooks_present") {
                return Err(ToolInvokeError::denied_reason("hooks_present", err.message));
            }
            return Err(ToolInvokeError {
                stable_code: err.stable_code,
                message: err.message,
                retryable: err.retryable,
                reason: None,
            });
        }
    };
    let Some(commit_oid) = result_val
        .get("commit")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    else {
        finalize_operation_failed(storage, &durable_op_id).await?;
        return Err(ToolInvokeError::internal(
            "commit.create produced no commit id",
        ));
    };

    // Crash failpoint strictly after commit effect (HEAD updated) and before
    // recording `applied` so restart reconciles the pending row to `quarantined`
    // (MC-08 AC-15).
    maybe_trigger_crash_point("after_commit_effect");

    insert_commit_links(storage, bridge_session_id, &commit_oid, &durable_op_id).await?;

    if let Some(obj) = result_val.as_object_mut() {
        obj.insert("operation_id".to_string(), Value::String(client_op_id));
        obj.insert(
            "session_id".to_string(),
            Value::String(bridge_session_id.to_string()),
        );
    }
    let result_json = serde_json::to_string(&result_val)
        .map_err(|_| ToolInvokeError::internal("failed to serialize commit result"))?;
    finalize_operation_applied(storage, &durable_op_id, &commit_oid, &result_json, true).await?;

    Ok(result_val)
}

#[cfg(debug_assertions)]
async fn execute_test_repo_write(
    pinned_storage: &PinnedStorageRoot,
    repository_id: &str,
    actor: &str,
    bridge_session_id: &str,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let storage = pinned_storage.path();
    let client_op_id = parse_client_operation_id(arguments)?;
    let expected_head = arguments
        .get("expected_head")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolInvokeError::invalid_params("expected_head must be a string"))?
        .to_string();
    let stall = arguments
        .get("stall")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = arguments
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("mcp test repo write")
        .to_string();
    let durable_op_id = durable_operation_id(actor, &client_op_id);

    let request_value = json!({
        "bridge_params": {
            "expected_head": expected_head,
            "message": message,
            "operation_id": durable_op_id,
            "session_id": bridge_session_id,
            "stall": stall,
        },
        "client_args": arguments,
        "method": "test.repo_write",
    });
    let request_json = serde_json::to_string(&request_value)
        .map_err(|_| ToolInvokeError::internal("failed to serialize canonical test write"))?;
    if request_json.len() > MAX_INTENT_PAYLOAD_BYTES {
        return Err(ToolInvokeError::payload_too_large(format!(
            "canonical MCP write request exceeds {MAX_INTENT_PAYLOAD_BYTES} UTF-8 bytes"
        )));
    }

    if let Some(existing) = lookup_existing_operation(storage, &durable_op_id).await? {
        if existing.operation.status == "quarantined" {
            return Err(ToolInvokeError::denied(
                "operation is quarantined after an interrupted write; inspect repository state and issue a new operation_id",
            ));
        }
        let Some(intent) = existing.intent else {
            return Err(ToolInvokeError::denied(
                "operation exists without an intent record",
            ));
        };
        let intent_value: Value = serde_json::from_str(&intent.request_json).map_err(|_| {
            ToolInvokeError::internal("stored MCP intent request_json is not valid JSON")
        })?;
        let stored_client_args = intent_value
            .get("client_args")
            .cloned()
            .unwrap_or(Value::Null);
        if intent.tool != "libra_test_repo_write" || &stored_client_args != arguments {
            return Err(ToolInvokeError::digest_conflict(
                "operation_id was previously used with different tool or parameters",
            ));
        }
        if existing.operation.status == "applied"
            && let Some(result_json) = intent.result_json
        {
            let value: Value = serde_json::from_str(&result_json).map_err(|_| {
                ToolInvokeError::internal("stored MCP intent result_json is not valid JSON")
            })?;
            return Ok(value);
        }
        return Err(ToolInvokeError::denied(
            "operation is not replayable in its current state; issue a new operation_id",
        ));
    }

    let params_digest = sha256_hex(request_json.as_bytes());
    admit_fresh_write_operation(
        storage,
        &AdmitWriteInput {
            repository_id,
            actor,
            bridge_session_id,
            durable_op_id: &durable_op_id,
            tool: "libra_test_repo_write",
            method: "test.repo_write",
            params_digest: &params_digest,
            request_json: &request_json,
            now_ms: now_ms(),
        },
    )
    .await?;

    let _repo_lock = acquire_repo_lock_for_storage(pinned_storage)?;
    if stall {
        // Hold the repository write lock until the hard deadline watchdog
        // terminates the process.
        tokio::time::sleep(Duration::from_secs(600)).await;
    }

    let actual_head = Head::current_commit_result()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("failed to read HEAD: {err}")))?
        .map(|oid| oid.to_string())
        .unwrap_or_default();
    if actual_head != expected_head {
        finalize_operation_failed(storage, &durable_op_id).await?;
        return Err(ToolInvokeError::stale_fence(format!(
            "expected_head '{expected_head}' does not match current HEAD '{actual_head}'"
        )));
    }

    let vcs_port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    let commit_result = vcs_port
        .run_commit(BridgeCommitRequest {
            message,
            signoff: false,
            allow_empty: true,
            expected_parent: None,
            expected_head_ref: None,
            expected_tree: None,
            refuse_hooks: false,
        })
        .await;
    let outcome = match commit_result {
        Ok(outcome) => outcome,
        Err(err) => {
            finalize_operation_failed(storage, &durable_op_id).await?;
            return Err(ToolInvokeError::internal(format!(
                "test repo write commit failed: {err}"
            )));
        }
    };

    let result_val = json!({
        "commit": outcome.commit,
        "operation_id": client_op_id,
    });
    let result_json = serde_json::to_string(&result_val)
        .map_err(|_| ToolInvokeError::internal("failed to serialize test repo write result"))?;
    finalize_operation_applied(storage, &durable_op_id, &outcome.commit, &result_json, true)
        .await?;
    Ok(result_val)
}

// ---------------------------------------------------------------------------
// Dual-backend store layer (SQLite + Redb)
// ---------------------------------------------------------------------------

struct ExistingOperationAndIntent {
    operation: McpOperationRecord,
    intent: Option<McpIntentRecord>,
}

struct AdmitWriteInput<'a> {
    repository_id: &'a str,
    actor: &'a str,
    bridge_session_id: &'a str,
    durable_op_id: &'a str,
    tool: &'a str,
    method: &'a str,
    params_digest: &'a str,
    request_json: &'a str,
    now_ms: i64,
}

#[cfg(feature = "storage-redb")]
mod redb_mcp_store {
    use std::path::{Path, PathBuf};

    use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

    use super::*;
    use crate::{
        internal::db::schema::DatabaseRole,
        storage::opener::{
            RedbRepairContext, begin_write_bounded_blocking, create_redb_writable,
            open_redb_read_only,
        },
    };

    const MCP_SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("agent_mcp_session");
    const MCP_OPERATIONS: TableDefinition<&str, &[u8]> =
        TableDefinition::new("agent_mcp_operation");
    const MCP_CHECKPOINTS: TableDefinition<&str, &[u8]> =
        TableDefinition::new("agent_mcp_checkpoint");
    const MCP_LINKS: TableDefinition<&str, &[u8]> = TableDefinition::new("agent_mcp_link");
    const MCP_INTENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("agent_mcp_intent");
    const MCP_USAGE: TableDefinition<u8, &[u8]> = TableDefinition::new("agent_mcp_usage");

    pub(super) fn store_path(storage: &Path) -> PathBuf {
        storage.join("mcp").join("store.redb")
    }

    fn open_rw(storage: &Path) -> Result<Database, ToolInvokeError> {
        let mcp_dir = storage.join("mcp");
        super::super::lock::ensure_private_dir(&mcp_dir).map_err(|err| {
            ToolInvokeError::internal(format!("MCP redb store directory check failed: {err}"))
        })?;
        let path = store_path(storage);
        create_redb_writable(
            &path,
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )
        .map_err(|err| ToolInvokeError::internal(format!("open MCP redb store: {err}")))
    }

    fn link_key(source_type: &str, source_id: &str, target_type: &str, target_id: &str) -> String {
        format!("{source_type}\0{source_id}\0{target_type}\0{target_id}")
    }

    fn validate_usage_record(usage: &McpUsageRecord, context: &str) -> Result<(), ToolInvokeError> {
        if usage.groups < 0 || usage.payload_bytes < 0 {
            return Err(ToolInvokeError::internal(format!(
                "{context}: corrupt agent_mcp_usage negative counter (groups={}, payload_bytes={})",
                usage.groups, usage.payload_bytes
            )));
        }
        Ok(())
    }

    pub(super) fn reconcile_pending(
        storage: &Path,
        repository_id: &str,
        bridge_session_id: &str,
    ) -> Result<(), ToolInvokeError> {
        let path = store_path(storage);
        if !path.exists() {
            return Ok(());
        }
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb reconcile tx: {err}")))?;

        let pending_ops: Vec<McpOperationRecord> = {
            let mut out = Vec::new();
            let tbl = wtx
                .open_table(MCP_OPERATIONS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open ops: {err}")))?;
            for entry in tbl
                .iter()
                .map_err(|err| ToolInvokeError::internal(format!("redb iter ops: {err}")))?
            {
                let (_, raw) = entry
                    .map_err(|err| ToolInvokeError::internal(format!("redb read op: {err}")))?;
                let op: McpOperationRecord = serde_json::from_slice(raw.value())
                    .map_err(|err| ToolInvokeError::internal(format!("decode op: {err}")))?;
                if op.bridge_session_id == bridge_session_id
                    && op.repository_id == repository_id
                    && op.status == "pending"
                {
                    out.push(op);
                }
            }
            out
        };

        if pending_ops.is_empty() {
            drop(wtx);
            return Ok(());
        }

        let mut ops_tbl = wtx
            .open_table(MCP_OPERATIONS)
            .map_err(|err| ToolInvokeError::internal(format!("redb open ops: {err}")))?;
        let ck_tbl = wtx
            .open_table(MCP_CHECKPOINTS)
            .map_err(|err| ToolInvokeError::internal(format!("redb open checkpoints: {err}")))?;
        let mut links_tbl = wtx
            .open_table(MCP_LINKS)
            .map_err(|err| ToolInvokeError::internal(format!("redb open links: {err}")))?;
        let mut intents_tbl = wtx
            .open_table(MCP_INTENTS)
            .map_err(|err| ToolInvokeError::internal(format!("redb open intents: {err}")))?;
        let mut usage_tbl = wtx
            .open_table(MCP_USAGE)
            .map_err(|err| ToolInvokeError::internal(format!("redb open usage: {err}")))?;

        let mut usage = match usage_tbl
            .get(1u8)
            .map_err(|err| ToolInvokeError::internal(format!("redb get usage: {err}")))?
        {
            Some(raw) => {
                let decoded = serde_json::from_slice::<McpUsageRecord>(raw.value())
                    .map_err(|err| ToolInvokeError::internal(format!("decode usage: {err}")))?;
                validate_usage_record(&decoded, "reconcile agent_mcp_usage")?;
                decoded
            }
            None => McpUsageRecord {
                groups: 0,
                payload_bytes: 0,
            },
        };
        let mut usage_changed = false;

        let ts = now_ms();
        for mut op in pending_ops {
            let intent_opt = match intents_tbl
                .get(op.operation_id.as_str())
                .map_err(|err| ToolInvokeError::internal(format!("redb get intent: {err}")))?
            {
                Some(raw) => Some(
                    serde_json::from_slice::<McpIntentRecord>(raw.value()).map_err(|err| {
                        ToolInvokeError::internal(format!("decode intent: {err}"))
                    })?,
                ),
                None => None,
            };

            if op.method == "checkpoint.create" {
                let (checkpoint_id, client_op_id, target_oid) =
                    extract_checkpoint_fields_from_intent(&op.operation_id, intent_opt.as_ref());
                let ck_exists = ck_tbl
                    .get(checkpoint_id.as_str())
                    .map_err(|err| ToolInvokeError::internal(format!("redb get ck: {err}")))?
                    .is_some();
                if ck_exists {
                    // Idempotently restore association link.
                    let lkey =
                        link_key("checkpoint", &checkpoint_id, "operation", &op.operation_id);
                    let link_rec = McpLinkRecord {
                        bridge_session_id: op.bridge_session_id.clone(),
                        source_type: "checkpoint".to_string(),
                        source_id: checkpoint_id.clone(),
                        target_type: "operation".to_string(),
                        target_id: op.operation_id.clone(),
                    };
                    let link_bytes = serde_json::to_vec(&link_rec)
                        .map_err(|err| ToolInvokeError::internal(format!("encode link: {err}")))?;
                    links_tbl
                        .insert(lkey.as_str(), link_bytes.as_slice())
                        .map_err(|err| ToolInvokeError::internal(format!("insert link: {err}")))?;

                    let result_val = checkpoint_result_value(
                        &checkpoint_id,
                        &op.bridge_session_id,
                        &client_op_id,
                        &target_oid,
                        true,
                    );
                    let result_json = serde_json::to_string(&result_val).map_err(|err| {
                        ToolInvokeError::internal(format!("encode reconciled result: {err}"))
                    })?;
                    if let Some(mut intent) = intent_opt {
                        intent.result_json = Some(result_json.clone());
                        let ibytes = serde_json::to_vec(&intent).map_err(|err| {
                            ToolInvokeError::internal(format!("encode intent: {err}"))
                        })?;
                        intents_tbl
                            .insert(op.operation_id.as_str(), ibytes.as_slice())
                            .map_err(|err| {
                                ToolInvokeError::internal(format!("update intent: {err}"))
                            })?;
                    }
                    op.status = "applied".to_string();
                    op.result_digest = Some(checkpoint_id);
                    op.completed_at = Some(ts);
                    usage.payload_bytes = (usage.payload_bytes - RESULT_RESERVATION_BYTES
                        + result_json.len() as i64)
                        .max(0);
                    usage_changed = true;
                } else {
                    op.status = "failed".to_string();
                    op.completed_at = Some(ts);
                    usage.payload_bytes = (usage.payload_bytes - RESULT_RESERVATION_BYTES).max(0);
                    usage_changed = true;
                }
            } else {
                op.status = "quarantined".to_string();
                op.completed_at = Some(ts);
                usage.payload_bytes = (usage.payload_bytes - RESULT_RESERVATION_BYTES).max(0);
                usage_changed = true;
            }

            let op_bytes = serde_json::to_vec(&op)
                .map_err(|err| ToolInvokeError::internal(format!("encode op: {err}")))?;
            ops_tbl
                .insert(op.operation_id.as_str(), op_bytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("update op: {err}")))?;
        }

        if usage_changed && usage.groups > 0 {
            let ubytes = serde_json::to_vec(&usage)
                .map_err(|err| ToolInvokeError::internal(format!("encode usage: {err}")))?;
            usage_tbl
                .insert(1u8, ubytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("update usage: {err}")))?;
        }

        drop(usage_tbl);
        drop(intents_tbl);
        drop(links_tbl);
        drop(ck_tbl);
        drop(ops_tbl);
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb reconcile commit: {err}")))?;
        Ok(())
    }

    pub(super) fn lookup_existing(
        storage: &Path,
        durable_op_id: &str,
    ) -> Result<Option<ExistingOperationAndIntent>, ToolInvokeError> {
        let path = store_path(storage);
        if !path.exists() {
            return Ok(None);
        }
        let db = open_redb_read_only(&path, DatabaseRole::Repository)
            .map_err(|err| ToolInvokeError::internal(format!("open MCP redb ro: {err}")))?;
        let rtx = db
            .begin_read()
            .map_err(|err| ToolInvokeError::internal(format!("redb read tx: {err}")))?;
        let op = match rtx.open_table(MCP_OPERATIONS) {
            Ok(tbl) => match tbl
                .get(durable_op_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get op: {err}")))?
            {
                Some(raw) => serde_json::from_slice::<McpOperationRecord>(raw.value())
                    .map_err(|err| ToolInvokeError::internal(format!("decode op: {err}")))?,
                None => return Ok(None),
            },
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(err) => return Err(ToolInvokeError::internal(format!("redb open ops: {err}"))),
        };
        let intent = match rtx.open_table(MCP_INTENTS) {
            Ok(tbl) => match tbl
                .get(durable_op_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get intent: {err}")))?
            {
                Some(raw) => Some(
                    serde_json::from_slice::<McpIntentRecord>(raw.value()).map_err(|err| {
                        ToolInvokeError::internal(format!("decode intent: {err}"))
                    })?,
                ),
                None => None,
            },
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(err) => {
                return Err(ToolInvokeError::internal(format!(
                    "redb open intents: {err}"
                )));
            }
        };
        Ok(Some(ExistingOperationAndIntent {
            operation: op,
            intent,
        }))
    }

    pub(super) fn admit_fresh(
        storage: &Path,
        input: &AdmitWriteInput<'_>,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb admit tx: {err}")))?;

        let max_groups = max_groups_quota();
        let max_bytes = max_payload_bytes_quota();
        let reserve_bytes =
            (input.request_json.len() as i64).saturating_add(RESULT_RESERVATION_BYTES);

        {
            let mut usage_tbl = wtx
                .open_table(MCP_USAGE)
                .map_err(|err| ToolInvokeError::internal(format!("redb open usage: {err}")))?;
            let current = match usage_tbl
                .get(1u8)
                .map_err(|err| ToolInvokeError::internal(format!("redb get usage: {err}")))?
            {
                Some(raw) => serde_json::from_slice::<McpUsageRecord>(raw.value())
                    .map_err(|err| ToolInvokeError::internal(format!("decode usage: {err}")))?,
                None => McpUsageRecord {
                    groups: 0,
                    payload_bytes: 0,
                },
            };
            if let Err(err) = validate_usage_record(&current, "admit agent_mcp_usage") {
                drop(usage_tbl);
                drop(wtx);
                return Err(err);
            }
            record_quota_read_rows(1);
            let next_groups = current.groups.saturating_add(1);
            let next_bytes = current.payload_bytes.saturating_add(reserve_bytes);
            if next_groups > max_groups || next_bytes > max_bytes {
                drop(usage_tbl);
                drop(wtx);
                return Err(ToolInvokeError::denied_reason(
                    "write_quota",
                    format!(
                        "MCP repository write quota exceeded (groups {next_groups}/{max_groups}, payload bytes {next_bytes}/{max_bytes})"
                    ),
                ));
            }
            let updated_usage = McpUsageRecord {
                groups: next_groups,
                payload_bytes: next_bytes,
            };
            let ubytes = serde_json::to_vec(&updated_usage)
                .map_err(|err| ToolInvokeError::internal(format!("encode usage: {err}")))?;
            usage_tbl
                .insert(1u8, ubytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert usage: {err}")))?;

            let mut sessions_tbl = wtx
                .open_table(MCP_SESSIONS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open sessions: {err}")))?;
            if sessions_tbl
                .get(input.bridge_session_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get session: {err}")))?
                .is_none()
            {
                let session = McpSessionRecord {
                    bridge_session_id: input.bridge_session_id.to_string(),
                    source: "mcp".to_string(),
                    repository_id: input.repository_id.to_string(),
                    worktree_id: None,
                    workspace_id: None,
                    parent_session_id: None,
                    agent_id: Some(input.actor.to_string()),
                    session_state: "open".to_string(),
                    created_at: input.now_ms,
                    updated_at: input.now_ms,
                };
                let sbytes = serde_json::to_vec(&session)
                    .map_err(|err| ToolInvokeError::internal(format!("encode session: {err}")))?;
                sessions_tbl
                    .insert(input.bridge_session_id, sbytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("insert session: {err}")))?;
            }

            let mut intents_tbl = wtx
                .open_table(MCP_INTENTS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open intents: {err}")))?;
            let intent = McpIntentRecord {
                operation_id: input.durable_op_id.to_string(),
                tool: input.tool.to_string(),
                request_json: input.request_json.to_string(),
                created_at: input.now_ms,
                result_json: None,
            };
            let ibytes = serde_json::to_vec(&intent)
                .map_err(|err| ToolInvokeError::internal(format!("encode intent: {err}")))?;
            intents_tbl
                .insert(input.durable_op_id, ibytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert intent: {err}")))?;

            let mut ops_tbl = wtx
                .open_table(MCP_OPERATIONS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open ops: {err}")))?;
            let op = McpOperationRecord {
                operation_id: input.durable_op_id.to_string(),
                bridge_session_id: input.bridge_session_id.to_string(),
                method: input.method.to_string(),
                params_digest: input.params_digest.to_string(),
                repository_id: input.repository_id.to_string(),
                workspace_id: None,
                status: "pending".to_string(),
                result_digest: None,
                created_at: input.now_ms,
                completed_at: None,
            };
            let obytes = serde_json::to_vec(&op)
                .map_err(|err| ToolInvokeError::internal(format!("encode op: {err}")))?;
            ops_tbl
                .insert(input.durable_op_id, obytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert op: {err}")))?;
        }

        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb admit commit: {err}")))?;
        Ok(())
    }

    pub(super) fn insert_checkpoint(
        storage: &Path,
        checkpoint_id: &str,
        bridge_session_id: &str,
        agent_checkpoint_id: Option<&str>,
        target_oid: Option<&str>,
        created_at: i64,
    ) -> Result<bool, ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb ck tx: {err}")))?;
        let created = {
            let mut tbl = wtx
                .open_table(MCP_CHECKPOINTS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open ck: {err}")))?;
            if tbl
                .get(checkpoint_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get ck: {err}")))?
                .is_some()
            {
                false
            } else {
                let rec = McpCheckpointEntry {
                    checkpoint_id: checkpoint_id.to_string(),
                    bridge_session_id: bridge_session_id.to_string(),
                    agent_checkpoint_id: agent_checkpoint_id.map(ToString::to_string),
                    target_oid: target_oid.map(ToString::to_string),
                    created_at,
                };
                let bytes = serde_json::to_vec(&rec)
                    .map_err(|err| ToolInvokeError::internal(format!("encode ck: {err}")))?;
                tbl.insert(checkpoint_id, bytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("insert ck: {err}")))?;
                true
            }
        };
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb ck commit: {err}")))?;
        Ok(created)
    }

    pub(super) fn insert_checkpoint_link(
        storage: &Path,
        bridge_session_id: &str,
        checkpoint_id: &str,
        durable_op_id: &str,
    ) -> Result<(), ToolInvokeError> {
        insert_operation_link(
            storage,
            bridge_session_id,
            "checkpoint",
            checkpoint_id,
            durable_op_id,
        )
    }

    pub(super) fn insert_commit_link(
        storage: &Path,
        bridge_session_id: &str,
        commit_id: &str,
        durable_op_id: &str,
    ) -> Result<(), ToolInvokeError> {
        insert_operation_link(
            storage,
            bridge_session_id,
            "commit",
            commit_id,
            durable_op_id,
        )
    }

    fn insert_operation_link(
        storage: &Path,
        bridge_session_id: &str,
        source_type: &str,
        source_id: &str,
        durable_op_id: &str,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb link tx: {err}")))?;
        {
            let mut tbl = wtx
                .open_table(MCP_LINKS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open links: {err}")))?;
            let key = link_key(source_type, source_id, "operation", durable_op_id);
            let rec = McpLinkRecord {
                bridge_session_id: bridge_session_id.to_string(),
                source_type: source_type.to_string(),
                source_id: source_id.to_string(),
                target_type: "operation".to_string(),
                target_id: durable_op_id.to_string(),
            };
            let bytes = serde_json::to_vec(&rec)
                .map_err(|err| ToolInvokeError::internal(format!("encode link: {err}")))?;
            tbl.insert(key.as_str(), bytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert link: {err}")))?;
        }
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb link commit: {err}")))?;
        Ok(())
    }

    pub(super) fn finalize_applied(
        storage: &Path,
        durable_op_id: &str,
        result_digest: &str,
        result_json: &str,
        release_reservation: bool,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb finalize tx: {err}")))?;
        {
            let mut ops_tbl = wtx
                .open_table(MCP_OPERATIONS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open ops: {err}")))?;
            let existing_op = ops_tbl
                .get(durable_op_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get op: {err}")))?
                .map(|raw| serde_json::from_slice::<McpOperationRecord>(raw.value()))
                .transpose()
                .map_err(|err| ToolInvokeError::internal(format!("decode op: {err}")))?;
            if let Some(mut op) = existing_op {
                op.status = "applied".to_string();
                op.result_digest = Some(result_digest.to_string());
                op.completed_at = Some(now_ms());
                let obytes = serde_json::to_vec(&op)
                    .map_err(|err| ToolInvokeError::internal(format!("encode op: {err}")))?;
                ops_tbl
                    .insert(durable_op_id, obytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("update op: {err}")))?;
            }

            let mut intents_tbl = wtx
                .open_table(MCP_INTENTS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open intents: {err}")))?;
            let existing_intent = intents_tbl
                .get(durable_op_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get intent: {err}")))?
                .map(|raw| serde_json::from_slice::<McpIntentRecord>(raw.value()))
                .transpose()
                .map_err(|err| ToolInvokeError::internal(format!("decode intent: {err}")))?;
            if let Some(mut intent) = existing_intent {
                intent.result_json = Some(result_json.to_string());
                let ibytes = serde_json::to_vec(&intent)
                    .map_err(|err| ToolInvokeError::internal(format!("encode intent: {err}")))?;
                intents_tbl
                    .insert(durable_op_id, ibytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("update intent: {err}")))?;
            }

            let mut usage_tbl = wtx
                .open_table(MCP_USAGE)
                .map_err(|err| ToolInvokeError::internal(format!("redb open usage: {err}")))?;
            let existing_usage = usage_tbl
                .get(1u8)
                .map_err(|err| ToolInvokeError::internal(format!("redb get usage: {err}")))?
                .map(|raw| serde_json::from_slice::<McpUsageRecord>(raw.value()))
                .transpose()
                .map_err(|err| ToolInvokeError::internal(format!("decode usage: {err}")))?;
            if let Some(mut usage) = existing_usage {
                validate_usage_record(&usage, "finalize applied agent_mcp_usage")?;
                let delta = if release_reservation {
                    (result_json.len() as i64) - RESULT_RESERVATION_BYTES
                } else {
                    result_json.len() as i64
                };
                usage.payload_bytes = usage.payload_bytes.saturating_add(delta).max(0);
                let ubytes = serde_json::to_vec(&usage)
                    .map_err(|err| ToolInvokeError::internal(format!("encode usage: {err}")))?;
                usage_tbl
                    .insert(1u8, ubytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("update usage: {err}")))?;
            }
        }
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb finalize commit: {err}")))?;
        Ok(())
    }

    pub(super) fn finalize_failed(
        storage: &Path,
        durable_op_id: &str,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb fail tx: {err}")))?;
        {
            let mut ops_tbl = wtx
                .open_table(MCP_OPERATIONS)
                .map_err(|err| ToolInvokeError::internal(format!("redb open ops: {err}")))?;
            let existing_op = ops_tbl
                .get(durable_op_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get op: {err}")))?
                .map(|raw| serde_json::from_slice::<McpOperationRecord>(raw.value()))
                .transpose()
                .map_err(|err| ToolInvokeError::internal(format!("decode op: {err}")))?;
            if let Some(mut op) = existing_op {
                op.status = "failed".to_string();
                op.completed_at = Some(now_ms());
                let obytes = serde_json::to_vec(&op)
                    .map_err(|err| ToolInvokeError::internal(format!("encode op: {err}")))?;
                ops_tbl
                    .insert(durable_op_id, obytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("update op: {err}")))?;
            }

            let mut usage_tbl = wtx
                .open_table(MCP_USAGE)
                .map_err(|err| ToolInvokeError::internal(format!("redb open usage: {err}")))?;
            let existing_usage = usage_tbl
                .get(1u8)
                .map_err(|err| ToolInvokeError::internal(format!("redb get usage: {err}")))?
                .map(|raw| serde_json::from_slice::<McpUsageRecord>(raw.value()))
                .transpose()
                .map_err(|err| ToolInvokeError::internal(format!("decode usage: {err}")))?;
            if let Some(mut usage) = existing_usage {
                validate_usage_record(&usage, "finalize failed agent_mcp_usage")?;
                usage.payload_bytes = usage
                    .payload_bytes
                    .saturating_sub(RESULT_RESERVATION_BYTES)
                    .max(0);
                let ubytes = serde_json::to_vec(&usage)
                    .map_err(|err| ToolInvokeError::internal(format!("encode usage: {err}")))?;
                usage_tbl
                    .insert(1u8, ubytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("update usage: {err}")))?;
            }
        }
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb fail commit: {err}")))?;
        Ok(())
    }

    pub(super) fn list_actor_checkpoints(
        storage: &Path,
        repository_id: &str,
        bridge_session_id: &str,
        limit: usize,
    ) -> Result<Vec<McpCheckpointEntry>, ToolInvokeError> {
        let path = store_path(storage);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let db = open_redb_read_only(&path, DatabaseRole::Repository)
            .map_err(|err| ToolInvokeError::internal(format!("open MCP redb ro: {err}")))?;
        let rtx = db
            .begin_read()
            .map_err(|err| ToolInvokeError::internal(format!("redb read tx: {err}")))?;
        let session_matches = match rtx.open_table(MCP_SESSIONS) {
            Ok(tbl) => match tbl
                .get(bridge_session_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get session: {err}")))?
            {
                Some(raw) => {
                    let rec: McpSessionRecord =
                        serde_json::from_slice(raw.value()).map_err(|err| {
                            ToolInvokeError::internal(format!("decode session: {err}"))
                        })?;
                    rec.repository_id == repository_id
                }
                None => false,
            },
            Err(redb::TableError::TableDoesNotExist(_)) => false,
            Err(err) => {
                return Err(ToolInvokeError::internal(format!(
                    "redb open sessions: {err}"
                )));
            }
        };
        if !session_matches {
            return Ok(Vec::new());
        }
        let mut checkpoints = Vec::new();
        match rtx.open_table(MCP_CHECKPOINTS) {
            Ok(tbl) => {
                for entry in tbl
                    .iter()
                    .map_err(|err| ToolInvokeError::internal(format!("redb iter ck: {err}")))?
                {
                    let (_, raw) = entry
                        .map_err(|err| ToolInvokeError::internal(format!("redb read ck: {err}")))?;
                    let rec: McpCheckpointEntry = serde_json::from_slice(raw.value())
                        .map_err(|err| ToolInvokeError::internal(format!("decode ck: {err}")))?;
                    if rec.bridge_session_id == bridge_session_id {
                        checkpoints.push(rec);
                    }
                }
            }
            Err(redb::TableError::TableDoesNotExist(_)) => {}
            Err(err) => {
                return Err(ToolInvokeError::internal(format!(
                    "redb open checkpoints: {err}"
                )));
            }
        }
        checkpoints.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.checkpoint_id.cmp(&b.checkpoint_id))
        });
        checkpoints.truncate(limit);
        Ok(checkpoints)
    }

    pub(super) fn show_actor_checkpoint(
        storage: &Path,
        repository_id: &str,
        bridge_session_id: &str,
        checkpoint_id: &str,
    ) -> Result<McpCheckpointEntry, ToolInvokeError> {
        let path = store_path(storage);
        if !path.exists() {
            return Err(ToolInvokeError::scope_mismatch(format!(
                "MCP checkpoint '{checkpoint_id}' does not exist for this actor"
            )));
        }
        let db = open_redb_read_only(&path, DatabaseRole::Repository)
            .map_err(|err| ToolInvokeError::internal(format!("open MCP redb ro: {err}")))?;
        let rtx = db
            .begin_read()
            .map_err(|err| ToolInvokeError::internal(format!("redb read tx: {err}")))?;
        let session_matches = match rtx.open_table(MCP_SESSIONS) {
            Ok(tbl) => match tbl
                .get(bridge_session_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get session: {err}")))?
            {
                Some(raw) => {
                    let rec: McpSessionRecord =
                        serde_json::from_slice(raw.value()).map_err(|err| {
                            ToolInvokeError::internal(format!("decode session: {err}"))
                        })?;
                    rec.repository_id == repository_id
                }
                None => false,
            },
            Err(redb::TableError::TableDoesNotExist(_)) => false,
            Err(err) => {
                return Err(ToolInvokeError::internal(format!(
                    "redb open sessions: {err}"
                )));
            }
        };
        if !session_matches {
            return Err(ToolInvokeError::scope_mismatch(format!(
                "MCP checkpoint '{checkpoint_id}' does not exist for this actor"
            )));
        }
        let ck = match rtx.open_table(MCP_CHECKPOINTS) {
            Ok(tbl) => match tbl
                .get(checkpoint_id)
                .map_err(|err| ToolInvokeError::internal(format!("redb get ck: {err}")))?
            {
                Some(raw) => serde_json::from_slice::<McpCheckpointEntry>(raw.value())
                    .map_err(|err| ToolInvokeError::internal(format!("decode ck: {err}")))?,
                None => {
                    return Err(ToolInvokeError::scope_mismatch(format!(
                        "MCP checkpoint '{checkpoint_id}' does not exist for this actor"
                    )));
                }
            },
            Err(redb::TableError::TableDoesNotExist(_)) => {
                return Err(ToolInvokeError::scope_mismatch(format!(
                    "MCP checkpoint '{checkpoint_id}' does not exist for this actor"
                )));
            }
            Err(err) => {
                return Err(ToolInvokeError::internal(format!(
                    "redb open checkpoints: {err}"
                )));
            }
        };
        if ck.bridge_session_id != bridge_session_id {
            return Err(ToolInvokeError::scope_mismatch(format!(
                "MCP checkpoint '{checkpoint_id}' does not belong to actor session '{bridge_session_id}'"
            )));
        }
        Ok(ck)
    }

    pub(super) fn inspect_snapshot(storage: &Path) -> Result<McpStoreSnapshot, ToolInvokeError> {
        let path = store_path(storage);
        if !path.exists() {
            return Ok(McpStoreSnapshot::default());
        }
        let db = open_redb_read_only(&path, DatabaseRole::Repository)
            .map_err(|err| ToolInvokeError::internal(format!("open MCP redb ro: {err}")))?;
        let rtx = db
            .begin_read()
            .map_err(|err| ToolInvokeError::internal(format!("redb read tx: {err}")))?;
        let mut snap = McpStoreSnapshot::default();
        if let Ok(tbl) = rtx.open_table(MCP_SESSIONS) {
            for entry in tbl
                .iter()
                .map_err(|err| ToolInvokeError::internal(format!("iter sessions: {err}")))?
            {
                let (_, raw) = entry
                    .map_err(|err| ToolInvokeError::internal(format!("read session: {err}")))?;
                snap.sessions.push(
                    serde_json::from_slice(raw.value()).map_err(|err| {
                        ToolInvokeError::internal(format!("decode session: {err}"))
                    })?,
                );
            }
        }
        if let Ok(tbl) = rtx.open_table(MCP_OPERATIONS) {
            for entry in tbl
                .iter()
                .map_err(|err| ToolInvokeError::internal(format!("iter ops: {err}")))?
            {
                let (_, raw) =
                    entry.map_err(|err| ToolInvokeError::internal(format!("read op: {err}")))?;
                snap.operations.push(
                    serde_json::from_slice(raw.value())
                        .map_err(|err| ToolInvokeError::internal(format!("decode op: {err}")))?,
                );
            }
        }
        if let Ok(tbl) = rtx.open_table(MCP_CHECKPOINTS) {
            for entry in tbl
                .iter()
                .map_err(|err| ToolInvokeError::internal(format!("iter ck: {err}")))?
            {
                let (_, raw) =
                    entry.map_err(|err| ToolInvokeError::internal(format!("read ck: {err}")))?;
                snap.checkpoints.push(
                    serde_json::from_slice(raw.value())
                        .map_err(|err| ToolInvokeError::internal(format!("decode ck: {err}")))?,
                );
            }
        }
        if let Ok(tbl) = rtx.open_table(MCP_LINKS) {
            for entry in tbl
                .iter()
                .map_err(|err| ToolInvokeError::internal(format!("iter links: {err}")))?
            {
                let (_, raw) =
                    entry.map_err(|err| ToolInvokeError::internal(format!("read link: {err}")))?;
                snap.links.push(
                    serde_json::from_slice(raw.value())
                        .map_err(|err| ToolInvokeError::internal(format!("decode link: {err}")))?,
                );
            }
        }
        if let Ok(tbl) = rtx.open_table(MCP_INTENTS) {
            for entry in tbl
                .iter()
                .map_err(|err| ToolInvokeError::internal(format!("iter intents: {err}")))?
            {
                let (_, raw) = entry
                    .map_err(|err| ToolInvokeError::internal(format!("read intent: {err}")))?;
                snap.intents.push(
                    serde_json::from_slice(raw.value()).map_err(|err| {
                        ToolInvokeError::internal(format!("decode intent: {err}"))
                    })?,
                );
            }
        }
        match rtx.open_table(MCP_USAGE) {
            Ok(tbl) => {
                if let Some(raw) = tbl
                    .get(1u8)
                    .map_err(|err| ToolInvokeError::internal(format!("read usage: {err}")))?
                {
                    let usage: McpUsageRecord = serde_json::from_slice(raw.value())
                        .map_err(|err| ToolInvokeError::internal(format!("decode usage: {err}")))?;
                    validate_usage_record(&usage, "inspect agent_mcp_usage")?;
                    snap.usage = Some(usage);
                }
            }
            Err(redb::TableError::TableDoesNotExist(_)) => {}
            Err(err) => {
                return Err(ToolInvokeError::internal(format!(
                    "open usage table: {err}"
                )));
            }
        }
        snap.links.sort();
        Ok(snap)
    }

    pub(super) fn seed_pending_op(
        storage: &Path,
        repository_id: &str,
        actor: &str,
        client_op_id: &str,
        method: &str,
        tool: &str,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb seed tx: {err}")))?;
        let sid = bridge_session_id_for_actor(actor);
        let op_id = durable_operation_id(actor, client_op_id);
        let ts = now_ms();
        {
            let mut sessions_tbl = wtx
                .open_table(MCP_SESSIONS)
                .map_err(|err| ToolInvokeError::internal(format!("open sessions: {err}")))?;
            if sessions_tbl
                .get(sid.as_str())
                .map_err(|err| ToolInvokeError::internal(format!("get session: {err}")))?
                .is_none()
            {
                let rec = McpSessionRecord {
                    bridge_session_id: sid.clone(),
                    source: "mcp".to_string(),
                    repository_id: repository_id.to_string(),
                    worktree_id: None,
                    workspace_id: None,
                    parent_session_id: None,
                    agent_id: Some(actor.to_string()),
                    session_state: "open".to_string(),
                    created_at: ts,
                    updated_at: ts,
                };
                let bytes = serde_json::to_vec(&rec)
                    .map_err(|err| ToolInvokeError::internal(format!("encode session: {err}")))?;
                sessions_tbl
                    .insert(sid.as_str(), bytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("insert session: {err}")))?;
            }
            let req_json = json!({
                "client_args": {"operation_id": client_op_id},
                "method": method,
            })
            .to_string();
            let mut intents_tbl = wtx
                .open_table(MCP_INTENTS)
                .map_err(|err| ToolInvokeError::internal(format!("open intents: {err}")))?;
            let irec = McpIntentRecord {
                operation_id: op_id.clone(),
                tool: tool.to_string(),
                request_json: req_json.clone(),
                created_at: ts,
                result_json: None,
            };
            let ibytes = serde_json::to_vec(&irec)
                .map_err(|err| ToolInvokeError::internal(format!("encode intent: {err}")))?;
            intents_tbl
                .insert(op_id.as_str(), ibytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert intent: {err}")))?;

            let mut ops_tbl = wtx
                .open_table(MCP_OPERATIONS)
                .map_err(|err| ToolInvokeError::internal(format!("open ops: {err}")))?;
            let orec = McpOperationRecord {
                operation_id: op_id.clone(),
                bridge_session_id: sid,
                method: method.to_string(),
                params_digest: sha256_hex(req_json.as_bytes()),
                repository_id: repository_id.to_string(),
                workspace_id: None,
                status: "pending".to_string(),
                result_digest: None,
                created_at: ts,
                completed_at: None,
            };
            let obytes = serde_json::to_vec(&orec)
                .map_err(|err| ToolInvokeError::internal(format!("encode op: {err}")))?;
            ops_tbl
                .insert(op_id.as_str(), obytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert op: {err}")))?;
        }
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb seed commit: {err}")))?;
        Ok(())
    }

    pub(super) fn seed_usage(
        storage: &Path,
        groups: i64,
        payload_bytes: i64,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb seed usage tx: {err}")))?;
        {
            let mut tbl = wtx
                .open_table(MCP_USAGE)
                .map_err(|err| ToolInvokeError::internal(format!("open usage: {err}")))?;
            let rec = McpUsageRecord {
                groups,
                payload_bytes,
            };
            let bytes = serde_json::to_vec(&rec)
                .map_err(|err| ToolInvokeError::internal(format!("encode usage: {err}")))?;
            tbl.insert(1u8, bytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert usage: {err}")))?;
        }
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb seed usage commit: {err}")))?;
        Ok(())
    }

    pub(super) fn seed_checkpoint_fixture(
        storage: &Path,
        repository_id: &str,
        actor: &str,
        bridge_session_id: &str,
        checkpoint_id: &str,
        target_oid: &str,
        ts: i64,
    ) -> Result<(), ToolInvokeError> {
        let db = open_rw(storage)?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, Duration::from_secs(10))
                .map_err(|err| ToolInvokeError::internal(format!("redb seed ck tx: {err}")))?;
        {
            let mut sessions_tbl = wtx
                .open_table(MCP_SESSIONS)
                .map_err(|err| ToolInvokeError::internal(format!("open sessions: {err}")))?;
            if sessions_tbl
                .get(bridge_session_id)
                .map_err(|err| ToolInvokeError::internal(format!("get session: {err}")))?
                .is_none()
            {
                let rec = McpSessionRecord {
                    bridge_session_id: bridge_session_id.to_string(),
                    source: "mcp".to_string(),
                    repository_id: repository_id.to_string(),
                    worktree_id: None,
                    workspace_id: None,
                    parent_session_id: None,
                    agent_id: Some(actor.to_string()),
                    session_state: "open".to_string(),
                    created_at: ts,
                    updated_at: ts,
                };
                let bytes = serde_json::to_vec(&rec)
                    .map_err(|err| ToolInvokeError::internal(format!("encode session: {err}")))?;
                sessions_tbl
                    .insert(bridge_session_id, bytes.as_slice())
                    .map_err(|err| ToolInvokeError::internal(format!("insert session: {err}")))?;
            }
            let mut ck_tbl = wtx
                .open_table(MCP_CHECKPOINTS)
                .map_err(|err| ToolInvokeError::internal(format!("open checkpoints: {err}")))?;
            let ck = McpCheckpointEntry {
                checkpoint_id: checkpoint_id.to_string(),
                bridge_session_id: bridge_session_id.to_string(),
                agent_checkpoint_id: None,
                target_oid: Some(target_oid.to_string()),
                created_at: ts,
            };
            let bytes = serde_json::to_vec(&ck)
                .map_err(|err| ToolInvokeError::internal(format!("encode ck: {err}")))?;
            ck_tbl
                .insert(checkpoint_id, bytes.as_slice())
                .map_err(|err| ToolInvokeError::internal(format!("insert ck: {err}")))?;
        }
        wtx.commit()
            .map_err(|err| ToolInvokeError::internal(format!("redb seed ck commit: {err}")))?;
        Ok(())
    }
}

fn extract_checkpoint_fields_from_intent(
    durable_op_id: &str,
    intent: Option<&McpIntentRecord>,
) -> (String, String, String) {
    let fallback_client = durable_op_id
        .split_once('~')
        .map(|(_, op)| op.to_string())
        .unwrap_or_else(|| durable_op_id.to_string());
    let fallback_actor = durable_op_id
        .split_once('~')
        .map(|(a, _)| a)
        .unwrap_or("mcp");
    let fallback_ck = checkpoint_id_for(fallback_actor, &fallback_client);
    let Some(intent) = intent else {
        return (fallback_ck, fallback_client, String::new());
    };
    let Ok(val) = serde_json::from_str::<Value>(&intent.request_json) else {
        return (fallback_ck, fallback_client, String::new());
    };
    let ck_id = val["bridge_params"]["checkpoint_id"]
        .as_str()
        .map(ToString::to_string)
        .unwrap_or(fallback_ck);
    let client_op = val["client_args"]["operation_id"]
        .as_str()
        .map(ToString::to_string)
        .unwrap_or(fallback_client);
    let target_oid = val["bridge_params"]["target_oid"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    (ck_id, client_op, target_oid)
}

#[cfg(feature = "storage-sqlite")]
fn decode_sqlite_usage_row(
    row: &sea_orm::QueryResult,
    context: &str,
) -> Result<(i64, i64), ToolInvokeError> {
    let groups_type = row.try_get::<String>("", "groups_type").map_err(|err| {
        ToolInvokeError::internal(format!("{context}: decode groups_type: {err}"))
    })?;
    let payload_bytes_type = row
        .try_get::<String>("", "payload_bytes_type")
        .map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode payload_bytes_type: {err}"))
        })?;
    if groups_type != "integer" || payload_bytes_type != "integer" {
        return Err(ToolInvokeError::internal(format!(
            "{context}: corrupt agent_mcp_usage column type (groups={groups_type}, payload_bytes={payload_bytes_type}); expected integer"
        )));
    }
    let groups = row
        .try_get::<i64>("", "groups")
        .map_err(|err| ToolInvokeError::internal(format!("{context}: decode groups: {err}")))?;
    let payload_bytes = row.try_get::<i64>("", "payload_bytes").map_err(|err| {
        ToolInvokeError::internal(format!("{context}: decode payload_bytes: {err}"))
    })?;
    if groups < 0 || payload_bytes < 0 {
        return Err(ToolInvokeError::internal(format!(
            "{context}: corrupt agent_mcp_usage negative counter (groups={groups}, payload_bytes={payload_bytes})"
        )));
    }
    Ok((groups, payload_bytes))
}

#[cfg(feature = "storage-sqlite")]
fn decode_sqlite_intent_row(
    r: &sea_orm::QueryResult,
    context: &str,
) -> Result<McpIntentRecord, ToolInvokeError> {
    Ok(McpIntentRecord {
        operation_id: r.try_get::<String>("", "operation_id").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode operation_id: {err}"))
        })?,
        tool: r
            .try_get::<String>("", "tool")
            .map_err(|err| ToolInvokeError::internal(format!("{context}: decode tool: {err}")))?,
        request_json: r.try_get::<String>("", "request_json").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode request_json: {err}"))
        })?,
        created_at: r.try_get::<i64>("", "created_at").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode created_at: {err}"))
        })?,
        result_json: r
            .try_get::<Option<String>>("", "result_json")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode result_json: {err}"))
            })?,
    })
}

#[cfg(feature = "storage-sqlite")]
fn decode_sqlite_operation_row(
    row: &sea_orm::QueryResult,
    context: &str,
) -> Result<McpOperationRecord, ToolInvokeError> {
    Ok(McpOperationRecord {
        operation_id: row.try_get::<String>("", "operation_id").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode operation_id: {err}"))
        })?,
        bridge_session_id: row
            .try_get::<String>("", "bridge_session_id")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode bridge_session_id: {err}"))
            })?,
        method: row
            .try_get::<String>("", "method")
            .map_err(|err| ToolInvokeError::internal(format!("{context}: decode method: {err}")))?,
        params_digest: row.try_get::<String>("", "params_digest").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode params_digest: {err}"))
        })?,
        repository_id: row.try_get::<String>("", "repository_id").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode repository_id: {err}"))
        })?,
        workspace_id: row
            .try_get::<Option<String>>("", "workspace_id")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode workspace_id: {err}"))
            })?,
        status: row
            .try_get::<String>("", "status")
            .map_err(|err| ToolInvokeError::internal(format!("{context}: decode status: {err}")))?,
        result_digest: row
            .try_get::<Option<String>>("", "result_digest")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode result_digest: {err}"))
            })?,
        created_at: row.try_get::<i64>("", "created_at").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode created_at: {err}"))
        })?,
        completed_at: row
            .try_get::<Option<i64>>("", "completed_at")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode completed_at: {err}"))
            })?,
    })
}

#[cfg(feature = "storage-sqlite")]
fn decode_sqlite_checkpoint_row(
    row: &sea_orm::QueryResult,
    context: &str,
) -> Result<McpCheckpointEntry, ToolInvokeError> {
    Ok(McpCheckpointEntry {
        checkpoint_id: row.try_get::<String>("", "checkpoint_id").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode checkpoint_id: {err}"))
        })?,
        bridge_session_id: row
            .try_get::<String>("", "bridge_session_id")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode bridge_session_id: {err}"))
            })?,
        agent_checkpoint_id: row
            .try_get::<Option<String>>("", "agent_checkpoint_id")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode agent_checkpoint_id: {err}"))
            })?,
        target_oid: row
            .try_get::<Option<String>>("", "target_oid")
            .map_err(|err| {
                ToolInvokeError::internal(format!("{context}: decode target_oid: {err}"))
            })?,
        created_at: row.try_get::<i64>("", "created_at").map_err(|err| {
            ToolInvokeError::internal(format!("{context}: decode created_at: {err}"))
        })?,
    })
}

#[cfg(feature = "storage-sqlite")]
async fn reconcile_pending_sqlite_with_conn(
    conn: &DatabaseConnection,
    repository_id: &str,
    bridge_session_id: &str,
) -> Result<(), ToolInvokeError> {
    let txn = crate::internal::db::begin_write_transaction(conn)
        .await
        .map_err(|err| ToolInvokeError::internal(format!("begin reconcile txn: {err}")))?;
    let rows = txn
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT operation_id, method FROM agent_mcp_operation \
             WHERE bridge_session_id = ? AND repository_id = ? AND status = 'pending'",
            [bridge_session_id.into(), repository_id.into()],
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("query pending MCP ops: {err}")))?;

    if rows.is_empty() {
        let _ = txn.rollback().await;
        return Ok(());
    }

    let ts = now_ms();
    for row in rows {
        let op_id = match row.try_get::<String>("", "operation_id") {
            Ok(v) => v,
            Err(err) => {
                let _ = txn.rollback().await;
                return Err(ToolInvokeError::internal(format!(
                    "reconcile pending op: decode operation_id: {err}"
                )));
            }
        };
        let method = match row.try_get::<String>("", "method") {
            Ok(v) => v,
            Err(err) => {
                let _ = txn.rollback().await;
                return Err(ToolInvokeError::internal(format!(
                    "reconcile pending op: decode method: {err}"
                )));
            }
        };
        let intent_row = match txn
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT operation_id, tool, request_json, created_at, result_json \
                 FROM agent_mcp_intent WHERE operation_id = ?",
                [op_id.clone().into()],
            ))
            .await
        {
            Ok(v) => v,
            Err(err) => {
                let _ = txn.rollback().await;
                return Err(ToolInvokeError::internal(format!(
                    "read intent for reconcile: {err}"
                )));
            }
        };
        let intent_opt = match intent_row {
            Some(r) => match decode_sqlite_intent_row(&r, "reconcile intent") {
                Ok(rec) => Some(rec),
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(err);
                }
            },
            None => None,
        };

        if method == "checkpoint.create" {
            let (checkpoint_id, client_op_id, target_oid) =
                extract_checkpoint_fields_from_intent(&op_id, intent_opt.as_ref());
            let ck_exists = txn
                .query_one_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "SELECT checkpoint_id FROM agent_mcp_checkpoint WHERE checkpoint_id = ?",
                    [checkpoint_id.clone().into()],
                ))
                .await
                .map_err(|err| ToolInvokeError::internal(format!("check checkpoint row: {err}")))?
                .is_some();

            if ck_exists {
                bridge_storage::insert_link_for_source(
                    &txn,
                    BridgeSource::Mcp,
                    bridge_session_id,
                    "checkpoint",
                    &checkpoint_id,
                    "operation",
                    &op_id,
                    bridge_storage::LinkSingularity::ByRelation,
                    ts,
                )
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("restore checkpoint link: {err}"))
                })?;

                let result_val = checkpoint_result_value(
                    &checkpoint_id,
                    bridge_session_id,
                    &client_op_id,
                    &target_oid,
                    true,
                );
                let result_json = serde_json::to_string(&result_val).map_err(|err| {
                    ToolInvokeError::internal(format!("serialize reconciled checkpoint: {err}"))
                })?;
                txn.execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "UPDATE agent_mcp_intent SET result_json = ? WHERE operation_id = ?",
                    [result_json.clone().into(), op_id.clone().into()],
                ))
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("update intent result_json: {err}"))
                })?;
                txn.execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "UPDATE agent_mcp_operation \
                     SET status = 'applied', result_digest = ?, completed_at = ? \
                     WHERE operation_id = ?",
                    [checkpoint_id.into(), ts.into(), op_id.into()],
                ))
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("mark reconciled checkpoint applied: {err}"))
                })?;
                let delta = (result_json.len() as i64) - RESULT_RESERVATION_BYTES;
                adjust_usage_bytes_in_txn(&txn, delta).await?;
            } else {
                txn.execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "UPDATE agent_mcp_operation SET status = 'failed', completed_at = ? \
                     WHERE operation_id = ?",
                    [ts.into(), op_id.into()],
                ))
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("mark reconciled checkpoint failed: {err}"))
                })?;
                adjust_usage_bytes_in_txn(&txn, -RESULT_RESERVATION_BYTES).await?;
            }
        } else {
            txn.execute_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE agent_mcp_operation SET status = 'quarantined', completed_at = ? \
                 WHERE operation_id = ?",
                [ts.into(), op_id.into()],
            ))
            .await
            .map_err(|err| {
                ToolInvokeError::internal(format!("mark pending op quarantined: {err}"))
            })?;
            adjust_usage_bytes_in_txn(&txn, -RESULT_RESERVATION_BYTES).await?;
        }
    }

    txn.commit()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("commit reconcile txn: {err}")))?;
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
async fn adjust_usage_bytes_in_txn(
    txn: &DatabaseTransaction,
    delta: i64,
) -> Result<(), ToolInvokeError> {
    let usage_row = txn
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT groups, payload_bytes, typeof(groups) AS groups_type, \
                    typeof(payload_bytes) AS payload_bytes_type \
             FROM agent_mcp_usage WHERE id = 1",
            [],
        ))
        .await
        .map_err(|err| {
            ToolInvokeError::internal(format!("read agent_mcp_usage for adjust: {err}"))
        })?;
    let Some(row) = usage_row else {
        return Ok(());
    };
    let (_current_groups, current_bytes) = decode_sqlite_usage_row(&row, "adjust agent_mcp_usage")?;
    let next_bytes = current_bytes.saturating_add(delta).max(0);
    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE agent_mcp_usage SET payload_bytes = ? WHERE id = 1",
        [next_bytes.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("adjust agent_mcp_usage: {err}")))?;
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
async fn lookup_existing_sqlite_with_conn(
    conn: &DatabaseConnection,
    durable_op_id: &str,
) -> Result<Option<ExistingOperationAndIntent>, ToolInvokeError> {
    let op_row = conn
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT operation_id, bridge_session_id, method, params_digest, repository_id, \
                    workspace_id, status, result_digest, created_at, completed_at \
             FROM agent_mcp_operation WHERE operation_id = ?",
            [durable_op_id.into()],
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("read agent_mcp_operation: {err}")))?;
    let Some(row) = op_row else {
        return Ok(None);
    };
    let operation = decode_sqlite_operation_row(&row, "lookup agent_mcp_operation")?;

    let intent_row = conn
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT operation_id, tool, request_json, created_at, result_json \
             FROM agent_mcp_intent WHERE operation_id = ?",
            [durable_op_id.into()],
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("read agent_mcp_intent: {err}")))?;
    let intent = intent_row
        .as_ref()
        .map(|r| decode_sqlite_intent_row(r, "lookup agent_mcp_intent"))
        .transpose()?;
    Ok(Some(ExistingOperationAndIntent { operation, intent }))
}

#[cfg(feature = "storage-sqlite")]
async fn admit_fresh_sqlite_with_conn(
    conn: &DatabaseConnection,
    input: &AdmitWriteInput<'_>,
) -> Result<(), ToolInvokeError> {
    let txn = crate::internal::db::begin_write_transaction(conn)
        .await
        .map_err(|err| ToolInvokeError::internal(format!("begin admit txn: {err}")))?;

    let max_groups = max_groups_quota();
    let max_bytes = max_payload_bytes_quota();
    let reserve_bytes = (input.request_json.len() as i64).saturating_add(RESULT_RESERVATION_BYTES);

    // Single-row quota read (MC-06 AC-52).
    let usage_row = match txn
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT groups, payload_bytes, typeof(groups) AS groups_type, \
                    typeof(payload_bytes) AS payload_bytes_type \
             FROM agent_mcp_usage WHERE id = 1",
            [],
        ))
        .await
    {
        Ok(row) => row,
        Err(err) => {
            let _ = txn.rollback().await;
            return Err(ToolInvokeError::internal(format!(
                "read agent_mcp_usage: {err}"
            )));
        }
    };
    record_quota_read_rows(1);

    let (current_groups, current_bytes) = match usage_row {
        Some(row) => match decode_sqlite_usage_row(&row, "admit agent_mcp_usage") {
            Ok(pair) => pair,
            Err(err) => {
                let _ = txn.rollback().await;
                return Err(err);
            }
        },
        None => (0, 0),
    };
    let next_groups = current_groups.saturating_add(1);
    let next_bytes = current_bytes.saturating_add(reserve_bytes);
    if next_groups > max_groups || next_bytes > max_bytes {
        let _ = txn.rollback().await;
        return Err(ToolInvokeError::denied_reason(
            "write_quota",
            format!(
                "MCP repository write quota exceeded (groups {next_groups}/{max_groups}, payload bytes {next_bytes}/{max_bytes})"
            ),
        ));
    }

    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO agent_mcp_usage (id, groups, payload_bytes) VALUES (1, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET groups = excluded.groups, payload_bytes = excluded.payload_bytes",
        [next_groups.into(), next_bytes.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("update agent_mcp_usage: {err}")))?;

    bridge_storage::open_session_for_source(
        &txn,
        BridgeSource::Mcp,
        input.bridge_session_id,
        input.repository_id,
        None,
        None,
        None,
        Some(input.actor),
        input.now_ms,
    )
    .await
    .map_err(|err| ToolInvokeError::internal(format!("open MCP session: {err}")))?;

    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO agent_mcp_intent (operation_id, tool, request_json, created_at, result_json) \
         VALUES (?, ?, ?, ?, NULL)",
        [
            input.durable_op_id.into(),
            input.tool.into(),
            input.request_json.into(),
            input.now_ms.into(),
        ],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("insert agent_mcp_intent: {err}")))?;

    bridge_storage::upsert_operation_for_source(
        &txn,
        BridgeSource::Mcp,
        input.durable_op_id,
        input.bridge_session_id,
        input.method,
        input.params_digest,
        input.repository_id,
        None,
        input.now_ms,
    )
    .await
    .map_err(|err| ToolInvokeError::internal(format!("insert agent_mcp_operation: {err}")))?;

    txn.commit()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("commit admit txn: {err}")))?;
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
async fn finalize_applied_sqlite_with_conn(
    conn: &DatabaseConnection,
    durable_op_id: &str,
    result_digest: &str,
    result_json: &str,
    release_reservation: bool,
) -> Result<(), ToolInvokeError> {
    let txn = crate::internal::db::begin_write_transaction(conn)
        .await
        .map_err(|err| ToolInvokeError::internal(format!("begin finalize txn: {err}")))?;
    let ts = now_ms();
    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE agent_mcp_operation SET status = 'applied', result_digest = ?, completed_at = ? \
         WHERE operation_id = ?",
        [result_digest.into(), ts.into(), durable_op_id.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("mark MCP op applied: {err}")))?;
    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE agent_mcp_intent SET result_json = ? WHERE operation_id = ?",
        [result_json.into(), durable_op_id.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("store MCP intent result_json: {err}")))?;
    let delta = if release_reservation {
        (result_json.len() as i64) - RESULT_RESERVATION_BYTES
    } else {
        result_json.len() as i64
    };
    adjust_usage_bytes_in_txn(&txn, delta).await?;
    txn.commit()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("commit finalize txn: {err}")))?;
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
async fn finalize_failed_sqlite_with_conn(
    conn: &DatabaseConnection,
    durable_op_id: &str,
) -> Result<(), ToolInvokeError> {
    let txn = crate::internal::db::begin_write_transaction(conn)
        .await
        .map_err(|err| ToolInvokeError::internal(format!("begin fail txn: {err}")))?;
    let ts = now_ms();
    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE agent_mcp_operation SET status = 'failed', completed_at = ? \
         WHERE operation_id = ?",
        [ts.into(), durable_op_id.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("mark MCP op failed: {err}")))?;
    adjust_usage_bytes_in_txn(&txn, -RESULT_RESERVATION_BYTES).await?;
    txn.commit()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("commit fail txn: {err}")))?;
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
async fn list_actor_checkpoints_sqlite_with_conn(
    conn: &DatabaseConnection,
    repository_id: &str,
    bridge_session_id: &str,
    limit: usize,
) -> Result<Vec<McpCheckpointEntry>, ToolInvokeError> {
    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT c.checkpoint_id, c.bridge_session_id, c.agent_checkpoint_id, \
                    c.target_oid, c.created_at \
             FROM agent_mcp_checkpoint c \
             JOIN agent_mcp_session s ON s.bridge_session_id = c.bridge_session_id \
             WHERE s.repository_id = ? AND c.bridge_session_id = ? \
             ORDER BY c.created_at DESC, c.checkpoint_id ASC LIMIT ?",
            [
                repository_id.into(),
                bridge_session_id.into(),
                (limit as i64).into(),
            ],
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("list MCP checkpoints: {err}")))?;
    rows.iter()
        .map(|row| decode_sqlite_checkpoint_row(row, "list MCP checkpoints"))
        .collect()
}

#[cfg(feature = "storage-sqlite")]
async fn show_actor_checkpoint_sqlite_with_conn(
    conn: &DatabaseConnection,
    repository_id: &str,
    bridge_session_id: &str,
    checkpoint_id: &str,
) -> Result<McpCheckpointEntry, ToolInvokeError> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT c.checkpoint_id, c.bridge_session_id, c.agent_checkpoint_id, \
                    c.target_oid, c.created_at \
             FROM agent_mcp_checkpoint c \
             JOIN agent_mcp_session s ON s.bridge_session_id = c.bridge_session_id \
             WHERE s.repository_id = ? AND c.bridge_session_id = ? AND c.checkpoint_id = ?",
            [
                repository_id.into(),
                bridge_session_id.into(),
                checkpoint_id.into(),
            ],
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("show MCP checkpoint: {err}")))?;
    let Some(row) = row else {
        return Err(ToolInvokeError::scope_mismatch(format!(
            "MCP checkpoint '{checkpoint_id}' does not exist for this actor"
        )));
    };
    decode_sqlite_checkpoint_row(&row, "show MCP checkpoint")
}

#[cfg(feature = "storage-sqlite")]
async fn inspect_snapshot_sqlite_with_conn(
    conn: &DatabaseConnection,
) -> Result<McpStoreSnapshot, ToolInvokeError> {
    let mut snap = McpStoreSnapshot::default();
    let sessions = conn
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT bridge_session_id, source, repository_id, worktree_id, workspace_id, \
                    parent_session_id, agent_id, session_state, created_at, updated_at \
             FROM agent_mcp_session",
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("inspect sessions: {err}")))?;
    for r in sessions {
        snap.sessions.push(McpSessionRecord {
            bridge_session_id: r
                .try_get::<String>("", "bridge_session_id")
                .map_err(|err| {
                    ToolInvokeError::internal(format!(
                        "inspect session: decode bridge_session_id: {err}"
                    ))
                })?,
            source: r.try_get::<String>("", "source").map_err(|err| {
                ToolInvokeError::internal(format!("inspect session: decode source: {err}"))
            })?,
            repository_id: r.try_get::<String>("", "repository_id").map_err(|err| {
                ToolInvokeError::internal(format!("inspect session: decode repository_id: {err}"))
            })?,
            worktree_id: r
                .try_get::<Option<String>>("", "worktree_id")
                .map_err(|err| {
                    ToolInvokeError::internal(format!("inspect session: decode worktree_id: {err}"))
                })?,
            workspace_id: r
                .try_get::<Option<String>>("", "workspace_id")
                .map_err(|err| {
                    ToolInvokeError::internal(format!(
                        "inspect session: decode workspace_id: {err}"
                    ))
                })?,
            parent_session_id: r
                .try_get::<Option<String>>("", "parent_session_id")
                .map_err(|err| {
                    ToolInvokeError::internal(format!(
                        "inspect session: decode parent_session_id: {err}"
                    ))
                })?,
            agent_id: r.try_get::<Option<String>>("", "agent_id").map_err(|err| {
                ToolInvokeError::internal(format!("inspect session: decode agent_id: {err}"))
            })?,
            session_state: r.try_get::<String>("", "session_state").map_err(|err| {
                ToolInvokeError::internal(format!("inspect session: decode session_state: {err}"))
            })?,
            created_at: r.try_get::<i64>("", "created_at").map_err(|err| {
                ToolInvokeError::internal(format!("inspect session: decode created_at: {err}"))
            })?,
            updated_at: r.try_get::<i64>("", "updated_at").map_err(|err| {
                ToolInvokeError::internal(format!("inspect session: decode updated_at: {err}"))
            })?,
        });
    }

    let ops = conn
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT operation_id, bridge_session_id, method, params_digest, repository_id, \
                    workspace_id, status, result_digest, created_at, completed_at \
             FROM agent_mcp_operation",
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("inspect ops: {err}")))?;
    for r in ops {
        snap.operations
            .push(decode_sqlite_operation_row(&r, "inspect ops")?);
    }

    let cks = conn
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at \
             FROM agent_mcp_checkpoint",
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("inspect checkpoints: {err}")))?;
    for r in cks {
        snap.checkpoints
            .push(decode_sqlite_checkpoint_row(&r, "inspect checkpoints")?);
    }

    let links = conn
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT bridge_session_id, source_type, source_id, target_type, target_id \
             FROM agent_mcp_link",
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("inspect links: {err}")))?;
    for r in links {
        snap.links.push(McpLinkRecord {
            bridge_session_id: r
                .try_get::<String>("", "bridge_session_id")
                .map_err(|err| {
                    ToolInvokeError::internal(format!(
                        "inspect link: decode bridge_session_id: {err}"
                    ))
                })?,
            source_type: r.try_get::<String>("", "source_type").map_err(|err| {
                ToolInvokeError::internal(format!("inspect link: decode source_type: {err}"))
            })?,
            source_id: r.try_get::<String>("", "source_id").map_err(|err| {
                ToolInvokeError::internal(format!("inspect link: decode source_id: {err}"))
            })?,
            target_type: r.try_get::<String>("", "target_type").map_err(|err| {
                ToolInvokeError::internal(format!("inspect link: decode target_type: {err}"))
            })?,
            target_id: r.try_get::<String>("", "target_id").map_err(|err| {
                ToolInvokeError::internal(format!("inspect link: decode target_id: {err}"))
            })?,
        });
    }
    snap.links.sort();

    let intents = conn
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT operation_id, tool, request_json, created_at, result_json \
             FROM agent_mcp_intent",
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("inspect intents: {err}")))?;
    for r in intents {
        snap.intents
            .push(decode_sqlite_intent_row(&r, "inspect intents")?);
    }

    if let Some(u) = conn
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT groups, payload_bytes, typeof(groups) AS groups_type, \
                    typeof(payload_bytes) AS payload_bytes_type \
             FROM agent_mcp_usage WHERE id = 1",
        ))
        .await
        .map_err(|err| ToolInvokeError::internal(format!("inspect usage: {err}")))?
    {
        let (groups, payload_bytes) = decode_sqlite_usage_row(&u, "inspect agent_mcp_usage")?;
        snap.usage = Some(McpUsageRecord {
            groups,
            payload_bytes,
        });
    }
    Ok(snap)
}

#[cfg(feature = "storage-sqlite")]
async fn seed_pending_op_sqlite_with_conn(
    conn: &DatabaseConnection,
    repository_id: &str,
    actor: &str,
    client_op_id: &str,
    method: &str,
    tool: &str,
) -> Result<(), ToolInvokeError> {
    let sid = bridge_session_id_for_actor(actor);
    let op_id = durable_operation_id(actor, client_op_id);
    let ts = now_ms();
    let req_json = json!({
        "client_args": {"operation_id": client_op_id},
        "method": method,
    })
    .to_string();
    let digest = sha256_hex(req_json.as_bytes());
    let txn = crate::internal::db::begin_write_transaction(conn)
        .await
        .map_err(|err| ToolInvokeError::internal(format!("begin seed txn: {err}")))?;
    bridge_storage::open_session_for_source(
        &txn,
        BridgeSource::Mcp,
        &sid,
        repository_id,
        None,
        None,
        None,
        Some(actor),
        ts,
    )
    .await
    .map_err(|err| ToolInvokeError::internal(format!("seed session: {err}")))?;
    txn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT OR REPLACE INTO agent_mcp_intent (operation_id, tool, request_json, created_at, result_json) \
         VALUES (?, ?, ?, ?, NULL)",
        [op_id.clone().into(), tool.into(), req_json.into(), ts.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("seed intent: {err}")))?;
    bridge_storage::upsert_operation_for_source(
        &txn,
        BridgeSource::Mcp,
        &op_id,
        &sid,
        method,
        &digest,
        repository_id,
        None,
        ts,
    )
    .await
    .map_err(|err| ToolInvokeError::internal(format!("seed op: {err}")))?;
    txn.commit()
        .await
        .map_err(|err| ToolInvokeError::internal(format!("commit seed txn: {err}")))?;
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
async fn seed_usage_sqlite_with_conn(
    conn: &DatabaseConnection,
    groups: i64,
    payload_bytes: i64,
) -> Result<(), ToolInvokeError> {
    conn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO agent_mcp_usage (id, groups, payload_bytes) VALUES (1, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET groups = excluded.groups, payload_bytes = excluded.payload_bytes",
        [groups.into(), payload_bytes.into()],
    ))
    .await
    .map_err(|err| ToolInvokeError::internal(format!("seed usage: {err}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Backend dispatchers (paired StorageBackendKind::Redb / Sqlite for RB-29b)
// ---------------------------------------------------------------------------

async fn reconcile_pending_for_actor(
    storage: &Path,
    repository_id: &str,
    bridge_session_id: &str,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let repository_id = repository_id.to_string();
                let bridge_session_id = bridge_session_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::reconcile_pending(&storage, &repository_id, &bridge_session_id)
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("reconcile join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (repository_id, bridge_session_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                reconcile_pending_sqlite_with_conn(&conn, repository_id, bridge_session_id).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (repository_id, bridge_session_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn lookup_existing_operation(
    storage: &Path,
    durable_op_id: &str,
) -> Result<Option<ExistingOperationAndIntent>, ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let op_id = durable_op_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::lookup_existing(&storage, &op_id)
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("lookup join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = durable_op_id;
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                lookup_existing_sqlite_with_conn(&conn, durable_op_id).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = durable_op_id;
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn admit_fresh_write_operation(
    storage: &Path,
    input: &AdmitWriteInput<'_>,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let repository_id = input.repository_id.to_string();
                let actor = input.actor.to_string();
                let bridge_session_id = input.bridge_session_id.to_string();
                let durable_op_id = input.durable_op_id.to_string();
                let tool = input.tool.to_string();
                let method = input.method.to_string();
                let params_digest = input.params_digest.to_string();
                let request_json = input.request_json.to_string();
                let now_ms = input.now_ms;
                tokio::task::spawn_blocking(move || {
                    let owned = AdmitWriteInput {
                        repository_id: &repository_id,
                        actor: &actor,
                        bridge_session_id: &bridge_session_id,
                        durable_op_id: &durable_op_id,
                        tool: &tool,
                        method: &method,
                        params_digest: &params_digest,
                        request_json: &request_json,
                        now_ms,
                    };
                    redb_mcp_store::admit_fresh(&storage, &owned)
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("admit join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = input;
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                admit_fresh_sqlite_with_conn(&conn, input).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = input;
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn insert_checkpoint_row(
    storage: &Path,
    checkpoint_id: &str,
    bridge_session_id: &str,
    agent_checkpoint_id: Option<&str>,
    target_oid: Option<&str>,
    created_at: i64,
) -> Result<bool, ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let checkpoint_id = checkpoint_id.to_string();
                let bridge_session_id = bridge_session_id.to_string();
                let agent_checkpoint_id = agent_checkpoint_id.map(ToString::to_string);
                let target_oid = target_oid.map(ToString::to_string);
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::insert_checkpoint(
                        &storage,
                        &checkpoint_id,
                        &bridge_session_id,
                        agent_checkpoint_id.as_deref(),
                        target_oid.as_deref(),
                        created_at,
                    )
                })
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("checkpoint insert join: {err}"))
                })?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (
                    checkpoint_id,
                    bridge_session_id,
                    agent_checkpoint_id,
                    target_oid,
                    created_at,
                );
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                bridge_storage::insert_checkpoint_for_source(
                    &conn,
                    BridgeSource::Mcp,
                    checkpoint_id,
                    bridge_session_id,
                    agent_checkpoint_id,
                    target_oid,
                    created_at,
                )
                .await
                .map_err(|err| ToolInvokeError::internal(format!("insert MCP checkpoint: {err}")))
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (
                    checkpoint_id,
                    bridge_session_id,
                    agent_checkpoint_id,
                    target_oid,
                    created_at,
                );
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn insert_commit_links(
    storage: &Path,
    bridge_session_id: &str,
    commit_id: &str,
    durable_op_id: &str,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let bridge_session_id = bridge_session_id.to_string();
                let commit_id = commit_id.to_string();
                let durable_op_id = durable_op_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::insert_commit_link(
                        &storage,
                        &bridge_session_id,
                        &commit_id,
                        &durable_op_id,
                    )
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("link insert join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (bridge_session_id, commit_id, durable_op_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                bridge_storage::insert_link_for_source(
                    &conn,
                    BridgeSource::Mcp,
                    bridge_session_id,
                    "commit",
                    commit_id,
                    "operation",
                    durable_op_id,
                    bridge_storage::LinkSingularity::ByRelation,
                    now_ms(),
                )
                .await
                .map_err(|err| ToolInvokeError::internal(format!("insert MCP link: {err}")))?;
                Ok(())
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (bridge_session_id, commit_id, durable_op_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn insert_checkpoint_links(
    storage: &Path,
    bridge_session_id: &str,
    checkpoint_id: &str,
    durable_op_id: &str,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let bridge_session_id = bridge_session_id.to_string();
                let checkpoint_id = checkpoint_id.to_string();
                let durable_op_id = durable_op_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::insert_checkpoint_link(
                        &storage,
                        &bridge_session_id,
                        &checkpoint_id,
                        &durable_op_id,
                    )
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("link insert join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (bridge_session_id, checkpoint_id, durable_op_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                bridge_storage::insert_link_for_source(
                    &conn,
                    BridgeSource::Mcp,
                    bridge_session_id,
                    "checkpoint",
                    checkpoint_id,
                    "operation",
                    durable_op_id,
                    bridge_storage::LinkSingularity::ByRelation,
                    now_ms(),
                )
                .await
                .map_err(|err| ToolInvokeError::internal(format!("insert MCP link: {err}")))?;
                Ok(())
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (bridge_session_id, checkpoint_id, durable_op_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn finalize_operation_applied(
    storage: &Path,
    durable_op_id: &str,
    result_digest: &str,
    result_json: &str,
    release_reservation: bool,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let durable_op_id = durable_op_id.to_string();
                let result_digest = result_digest.to_string();
                let result_json = result_json.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::finalize_applied(
                        &storage,
                        &durable_op_id,
                        &result_digest,
                        &result_json,
                        release_reservation,
                    )
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("finalize join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (
                    durable_op_id,
                    result_digest,
                    result_json,
                    release_reservation,
                );
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                finalize_applied_sqlite_with_conn(
                    &conn,
                    durable_op_id,
                    result_digest,
                    result_json,
                    release_reservation,
                )
                .await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (
                    durable_op_id,
                    result_digest,
                    result_json,
                    release_reservation,
                );
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

async fn finalize_operation_failed(
    storage: &Path,
    durable_op_id: &str,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let durable_op_id = durable_op_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::finalize_failed(&storage, &durable_op_id)
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("finalize fail join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = durable_op_id;
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                finalize_failed_sqlite_with_conn(&conn, durable_op_id).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = durable_op_id;
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

/// Read-only list of checkpoints belonging to `mcp~<actor>` (MC-07).
pub async fn list_actor_checkpoints(
    storage: &Path,
    repository_id: &str,
    actor: &str,
    limit: usize,
) -> Result<Vec<McpCheckpointEntry>, ToolInvokeError> {
    let bridge_session_id = bridge_session_id_for_actor(actor);
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let repository_id = repository_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::list_actor_checkpoints(
                        &storage,
                        &repository_id,
                        &bridge_session_id,
                        limit,
                    )
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("list ck join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (repository_id, bridge_session_id, limit);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let db_path_text = db_path.to_str().ok_or_else(|| {
                    ToolInvokeError::internal("repository database path is not UTF-8")
                })?;
                let conn = crate::internal::db::open_connection_without_schema_management(
                    db_path_text,
                    Duration::from_millis(500),
                )
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("open repository DB read-only: {err}"))
                })?;
                list_actor_checkpoints_sqlite_with_conn(
                    &conn,
                    repository_id,
                    &bridge_session_id,
                    limit,
                )
                .await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (repository_id, bridge_session_id, limit);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

/// Read-only lookup of a single checkpoint verifying ownership by `mcp~<actor>` (MC-07).
pub async fn show_actor_checkpoint(
    storage: &Path,
    repository_id: &str,
    actor: &str,
    checkpoint_id: &str,
) -> Result<McpCheckpointEntry, ToolInvokeError> {
    let bridge_session_id = bridge_session_id_for_actor(actor);
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let repository_id = repository_id.to_string();
                let checkpoint_id = checkpoint_id.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::show_actor_checkpoint(
                        &storage,
                        &repository_id,
                        &bridge_session_id,
                        &checkpoint_id,
                    )
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("show ck join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (repository_id, bridge_session_id, checkpoint_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let db_path_text = db_path.to_str().ok_or_else(|| {
                    ToolInvokeError::internal("repository database path is not UTF-8")
                })?;
                let conn = crate::internal::db::open_connection_without_schema_management(
                    db_path_text,
                    Duration::from_millis(500),
                )
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("open repository DB read-only: {err}"))
                })?;
                show_actor_checkpoint_sqlite_with_conn(
                    &conn,
                    repository_id,
                    &bridge_session_id,
                    checkpoint_id,
                )
                .await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (repository_id, bridge_session_id, checkpoint_id);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

/// Inspect all MCP durable rows for `storage` across both SQLite and Redb.
pub async fn inspect_mcp_store(storage: &Path) -> Result<McpStoreSnapshot, ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                tokio::task::spawn_blocking(move || redb_mcp_store::inspect_snapshot(&storage))
                    .await
                    .map_err(|err| ToolInvokeError::internal(format!("inspect join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let db_path_text = db_path.to_str().ok_or_else(|| {
                    ToolInvokeError::internal("repository database path is not UTF-8")
                })?;
                let conn = crate::internal::db::open_connection_without_schema_management(
                    db_path_text,
                    Duration::from_millis(500),
                )
                .await
                .map_err(|err| {
                    ToolInvokeError::internal(format!("open repository DB read-only: {err}"))
                })?;
                inspect_snapshot_sqlite_with_conn(&conn).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

/// Seed a `pending` operation row directly into the MCP store (for integration
/// tests exercising startup quarantine reconciliation across SQLite and Redb).
#[doc(hidden)]
pub async fn seed_pending_operation_for_test(
    storage: &Path,
    actor: &str,
    client_op_id: &str,
    method: &str,
    tool: &str,
) -> Result<(), ToolInvokeError> {
    let repository_id = super::stdio::repository_id_for_storage(storage).await;
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                let actor = actor.to_string();
                let client_op_id = client_op_id.to_string();
                let method = method.to_string();
                let tool = tool.to_string();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::seed_pending_op(
                        &storage,
                        &repository_id,
                        &actor,
                        &client_op_id,
                        &method,
                        &tool,
                    )
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("seed join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (repository_id, actor, client_op_id, method, tool);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                seed_pending_op_sqlite_with_conn(
                    &conn,
                    &repository_id,
                    actor,
                    client_op_id,
                    method,
                    tool,
                )
                .await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (repository_id, actor, client_op_id, method, tool);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

/// Seed `agent_mcp_usage` directly for quota integration tests across both backends.
#[doc(hidden)]
pub async fn seed_usage_for_test(
    storage: &Path,
    groups: i64,
    payload_bytes: i64,
) -> Result<(), ToolInvokeError> {
    match crate::storage::runtime::detect_repo_backend(storage)
        .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let storage = storage.to_path_buf();
                tokio::task::spawn_blocking(move || {
                    redb_mcp_store::seed_usage(&storage, groups, payload_bytes)
                })
                .await
                .map_err(|err| ToolInvokeError::internal(format!("seed usage join: {err}")))?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (groups, payload_bytes);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-redb`",
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = storage.join(crate::utils::util::DATABASE);
                let conn = crate::internal::db::open_cached_repository(&db_path)
                    .await
                    .map_err(|err| {
                        ToolInvokeError::internal(format!("open repository DB: {err}"))
                    })?;
                seed_usage_sqlite_with_conn(&conn, groups, payload_bytes).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (groups, payload_bytes);
                Err(ToolInvokeError::internal(
                    "this Libra binary was compiled without `storage-sqlite`",
                ))
            }
        }
    }
}

/// Seed a minimal MCP session + checkpoint row for the GC-MC-10 conformance
/// fixture (`libra_checkpoint_show`) on both SQLite and Redb.
#[doc(hidden)]
pub fn seed_checkpoint_for_fixture(
    storage: &Path,
    actor: &str,
    checkpoint_id: &str,
    target_oid: &str,
) -> Result<(), ToolInvokeError> {
    let storage = storage.to_path_buf();
    let actor = actor.to_string();
    let checkpoint_id = checkpoint_id.to_string();
    let target_oid = target_oid.to_string();
    run_async_in_write_context(move || async move {
        let repository_id = super::stdio::repository_id_for_storage(&storage).await;
        let bridge_session_id = bridge_session_id_for_actor(&actor);
        let ts = now_ms();
        match crate::storage::runtime::detect_repo_backend(&storage)
            .map_err(|err| ToolInvokeError::internal(format!("detect repo backend: {err}")))?
        {
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    let storage = storage.clone();
                    tokio::task::spawn_blocking(move || {
                        redb_mcp_store::seed_checkpoint_fixture(
                            &storage,
                            &repository_id,
                            &actor,
                            &bridge_session_id,
                            &checkpoint_id,
                            &target_oid,
                            ts,
                        )
                    })
                    .await
                    .map_err(|err| ToolInvokeError::internal(format!("seed ck join: {err}")))?
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    let _ = (
                        repository_id,
                        bridge_session_id,
                        checkpoint_id,
                        target_oid,
                        ts,
                    );
                    Err(ToolInvokeError::internal(
                        "this Libra binary was compiled without `storage-redb`",
                    ))
                }
            }
            StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    let db_path = storage.join(crate::utils::util::DATABASE);
                    let conn = crate::internal::db::open_cached_repository(&db_path)
                        .await
                        .map_err(|err| {
                            ToolInvokeError::internal(format!("open repository DB: {err}"))
                        })?;
                    bridge_storage::open_session_for_source(
                        &conn,
                        BridgeSource::Mcp,
                        &bridge_session_id,
                        &repository_id,
                        None,
                        None,
                        None,
                        Some(&actor),
                        ts,
                    )
                    .await
                    .map_err(|err| ToolInvokeError::internal(format!("seed session: {err}")))?;
                    bridge_storage::insert_checkpoint_for_source(
                        &conn,
                        BridgeSource::Mcp,
                        &checkpoint_id,
                        &bridge_session_id,
                        None,
                        Some(&target_oid),
                        ts,
                    )
                    .await
                    .map_err(|err| ToolInvokeError::internal(format!("seed checkpoint: {err}")))?;
                    Ok(())
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    let _ = (
                        repository_id,
                        bridge_session_id,
                        checkpoint_id,
                        target_oid,
                        ts,
                    );
                    Err(ToolInvokeError::internal(
                        "this Libra binary was compiled without `storage-sqlite`",
                    ))
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_unsupported_off_unix() {
        assert!(!writes_supported_on_platform(false));
    }

    #[test]
    fn writes_supported_on_unix() {
        assert!(writes_supported_on_platform(true));
    }
}
