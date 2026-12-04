//! MCP workspace tools:
//! - Read-only `libra_workspace_list` & `libra_workspace_show` (MC-10)
//! - Worktree lease identity `mcp_lease_worktree_id` (MC-40)
//! - Transactional replayable lease tools `libra_workspace_claim` (MC-11),
//!   `libra_workspace_renew` (MC-38), and `libra_workspace_release` (MC-41).

use std::path::{Path, PathBuf};

#[cfg(feature = "storage-sqlite")]
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Tool, ToolContext, ToolFixture, repo::run_async_preserving_hash_kind};
use crate::internal::ai::{
    agent_bridge::{
        protocol::BridgeError,
        vcs_port::{BridgeQueryError, bridge_vcs_port},
    },
    mcp_server::{
        protocol::ToolInvokeError,
        session::{
            cleanup_mcp_leases_for_fixture, seed_mcp_lease_for_fixture,
            seed_workspace_record_for_fixture,
        },
        stdio::repository_id_for_storage,
    },
};

/// Default lease TTL for `libra_workspace_claim` (10 minutes, MC-11).
pub const DEFAULT_LEASE_TTL_MS: i64 = 600_000;

/// Minimum allowed lease TTL in milliseconds (MC-11 / MC-38).
pub const MIN_LEASE_TTL_MS: i64 = 1_000;

/// Maximum allowed lease TTL in milliseconds (MC-11 / MC-38).
pub const MAX_LEASE_TTL_MS: i64 = 3_600_000;

/// Maximum successful renews allowed per lease before `renew_limit` (MC-38).
pub const MAX_LEASE_RENEWS: usize = 16;

/// Hard cap on canonical request JSON for `renew` and `release` (MC-38 AC-15 / MC-41 AC-10).
pub const MAX_LEASE_SETTLEMENT_REQUEST_BYTES: usize = 1024;

/// Hard cap on canonical result JSON for `renew` and `release` (MC-11 / MC-41).
pub const MAX_LEASE_SETTLEMENT_RESULT_BYTES: usize = 1024;

/// Per-operation settlement budget reserved at claim time: 1 KiB request + 1 KiB result.
pub const LEASE_SETTLEMENT_SLOT_BYTES: i64 =
    (MAX_LEASE_SETTLEMENT_REQUEST_BYTES + MAX_LEASE_SETTLEMENT_RESULT_BYTES) as i64;

/// Total settlement reservation charged to `agent_mcp_usage.payload_bytes` at claim time:
/// 16 renews + 1 release = 17 * 2 KiB = 34 KiB (MC-11 / MC-38 / MC-41).
pub const LEASE_SETTLEMENT_RESERVATION_BYTES: i64 =
    (MAX_LEASE_RENEWS as i64 + 1) * LEASE_SETTLEMENT_SLOT_BYTES;

/// Server-derived worktree context for MCP lease identity resolution (MC-40).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpWorktreeContext {
    pub repository_id: String,
    pub canonical_root: PathBuf,
    /// `None` for the main worktree; `Some(raw)` for a linked worktree as read
    /// from its `worktree_id` metadata (or fallback instance id).
    pub worktree_id: Option<String>,
}

impl McpWorktreeContext {
    /// Construct a context from an explicit worktree root and its local gitdir,
    /// reading the linked worktree's `worktree_id` metadata via the production
    /// helper [`crate::utils::util::worktree_id_for_gitdir`].
    pub fn from_worktree_paths(
        repository_id: String,
        workdir: &Path,
        gitdir: &Path,
    ) -> Result<Self, BridgeError> {
        let canonical_root = std::fs::canonicalize(workdir).map_err(|err| {
            BridgeError::scope_mismatch(format!(
                "cannot canonicalize current worktree root '{}': {err}",
                workdir.display()
            ))
        })?;
        let worktree_id = crate::utils::util::worktree_id_for_gitdir(gitdir);
        Ok(Self {
            repository_id,
            canonical_root,
            worktree_id,
        })
    }

    /// Resolve the current process's worktree context from its working directory.
    pub fn from_current_worktree(repository_id: String) -> Result<Self, BridgeError> {
        let (_common_storage, workdir, gitdir) = crate::utils::util::try_get_request_paths(None)
            .map_err(|_| BridgeError::scope_mismatch("not inside a Libra repository"))?;
        Self::from_worktree_paths(repository_id, &workdir, &gitdir)
    }

    /// Canonical worktree root encoded as UTF-8.
    pub fn canonical_root_str(&self) -> Result<String, BridgeError> {
        self.canonical_root
            .to_str()
            .map(ToString::to_string)
            .ok_or_else(|| BridgeError::scope_mismatch("current worktree path is not valid UTF-8"))
    }

    /// Fixed-length SHA-256 hex digest of the canonical worktree root.
    pub fn root_sha256(&self) -> Result<String, BridgeError> {
        let root = self.canonical_root_str()?;
        Ok(sha256_hex(root.as_bytes()))
    }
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

/// Format the reserved 69-byte lease worktree identity for a repository's main
/// worktree: `main:<sha256(repository_id)>` (MC-40).
pub fn format_main_lease_worktree_id(repository_id: &str) -> String {
    format!("main:{}", sha256_hex(repository_id.as_bytes()))
}

/// Validate and normalize a linked worktree's raw metadata id (MC-40).
///
/// - Any id containing `:` (reserved for `main:`) or empty fails closed with
///   `LBR-AGENT-032`.
/// - Ids matching `^[A-Za-z0-9-]{1,64}$` are preserved verbatim.
/// - Other non-empty ids without `:` (including metadata up to 4096 bytes) are
///   deterministically hashed to `wt-<sha256_hex(raw)>` (67 bytes).
pub fn normalize_linked_lease_worktree_id(raw: &str) -> Result<String, BridgeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BridgeError::scope_mismatch(
            "linked worktree metadata worktree_id is empty",
        ));
    }
    if trimmed.contains(':') {
        return Err(BridgeError::scope_mismatch(
            "linked worktree metadata worktree_id contains reserved ':' namespace separator",
        ));
    }
    if trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Ok(trimmed.to_string());
    }
    Ok(format!("wt-{}", sha256_hex(trimmed.as_bytes())))
}

/// Resolve the bounded, collision-checked MCP lease worktree identity for `ctx`
/// against a SQLite repository connection (MC-40).
#[cfg(feature = "storage-sqlite")]
pub async fn mcp_lease_worktree_id<C: ConnectionTrait>(
    ctx: &McpWorktreeContext,
    conn: &C,
) -> Result<String, BridgeError> {
    if let Some(raw) = ctx.worktree_id.as_deref() {
        return normalize_linked_lease_worktree_id(raw);
    }
    let main_id = format_main_lease_worktree_id(&ctx.repository_id);
    let expected_root = ctx.canonical_root_str()?;
    let existing =
        crate::internal::workspace::WorkspaceStore::find_live_linked_with_conn(conn, &main_id)
            .await
            .map_err(|err| {
                BridgeError::internal(format!(
                    "failed to check workspace registry for main worktree lease identity: {err}"
                ))
            })?;
    if let Some(record) = existing
        && record.path != expected_root
    {
        return Err(BridgeError::scope_mismatch(format!(
            "reserved main worktree lease identity '{main_id}' is held by another path in the workspace registry"
        )));
    }
    Ok(main_id)
}

/// Resolve the bounded, collision-checked MCP lease worktree identity for `ctx`
/// against a [`crate::storage::GitStateStore`] (Redb parity for MC-40).
#[cfg(feature = "storage-redb")]
pub async fn mcp_lease_worktree_id_with_store(
    ctx: &McpWorktreeContext,
    store: &dyn crate::storage::GitStateStore,
) -> Result<String, BridgeError> {
    if let Some(raw) = ctx.worktree_id.as_deref() {
        return normalize_linked_lease_worktree_id(raw);
    }
    let main_id = format_main_lease_worktree_id(&ctx.repository_id);
    let expected_root = ctx.canonical_root_str()?;
    let records = store
        .list_workspace_records(&ctx.repository_id, None)
        .await
        .map_err(|err| {
            BridgeError::internal(format!(
                "failed to check workspace registry for main worktree lease identity: {err}"
            ))
        })?;
    for record in records {
        if record.kind == crate::storage::WorkspaceRecordKind::Linked
            && record.state.holds_identity()
            && record.worktree_id.as_deref() == Some(main_id.as_str())
            && record.path != expected_root
        {
            return Err(BridgeError::scope_mismatch(format!(
                "reserved main worktree lease identity '{main_id}' is held by another path in the workspace registry"
            )));
        }
    }
    Ok(main_id)
}

fn map_query_error(err: BridgeQueryError) -> ToolInvokeError {
    if err.is_usage {
        ToolInvokeError::invalid_params(err.message)
    } else {
        ToolInvokeError::with_stable_code(err.stable_code, err.message, false)
    }
}

fn workspace_record_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "workspace_id",
            "kind",
            "worktree_id",
            "path",
            "owner_kind",
            "owner_id",
            "task_id",
            "session_id",
            "base_commit",
            "branch",
            "state",
            "lease_owner",
            "lease_fence",
            "lease_expires_at",
            "created_at",
            "updated_at"
        ],
        "properties": {
            "workspace_id": {"type": "string"},
            "kind": {"type": "string"},
            "worktree_id": {"type": ["string", "null"]},
            "path": {"type": "string"},
            "owner_kind": {"type": "string"},
            "owner_id": {"type": ["string", "null"]},
            "task_id": {"type": ["string", "null"]},
            "session_id": {"type": ["string", "null"]},
            "base_commit": {"type": ["string", "null"]},
            "branch": {"type": ["string", "null"]},
            "state": {"type": "string"},
            "lease_owner": {"type": ["string", "null"]},
            "lease_fence": {"type": "integer"},
            "lease_expires_at": {"type": ["integer", "null"]},
            "created_at": {"type": "integer"},
            "updated_at": {"type": "integer"}
        }
    })
}

/// Register read-only `libra_workspace_list` (MC-10).
pub fn workspace_list_tool() -> Tool {
    Tool::declare(
        "libra_workspace_list",
        "List workspace registry records in this repository with keyset pagination (matches `libra --json agent workspace list`).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "state": {
                    "anyOf": [
                        {
                            "type": "string",
                            "enum": ["provisioning", "active", "releasing", "released", "orphaned"]
                        },
                        {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": ["provisioning", "active", "releasing", "released", "orphaned"]
                            }
                        }
                    ]
                },
                "limit": {"type": "integer"},
                "cursor": {"type": "string"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "workspaces", "next_cursor"],
            "properties": {
                "schema_version": {"type": "integer"},
                "workspaces": {
                    "type": "array",
                    "items": workspace_record_schema()
                },
                "next_cursor": {"type": ["string", "null"]}
            }
        }),
        workspace_list_fixture,
        workspace_list_invoke,
    )
}

fn workspace_list_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({}), json!({"limit": "not-an-integer"}))
}

fn parse_optional_limit(arguments: &Value) -> Result<Option<u64>, ToolInvokeError> {
    match arguments.get("limit") {
        None => Ok(None),
        Some(value) => {
            let Some(n) = value.as_i64() else {
                return Err(ToolInvokeError::invalid_params("limit must be an integer"));
            };
            if n < 0 {
                return Err(ToolInvokeError::invalid_params(
                    "limit must be a non-negative integer",
                ));
            }
            Ok(Some(n as u64))
        }
    }
}

fn workspace_list_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let limit = parse_optional_limit(arguments)?;
    let cursor = match arguments.get("cursor") {
        None => None,
        Some(value) => {
            let Some(s) = value.as_str() else {
                return Err(ToolInvokeError::invalid_params("cursor must be a string"));
            };
            Some(s.to_string())
        }
    };
    let mut states = Vec::new();
    if let Some(raw_state) = arguments.get("state") {
        if let Some(single) = raw_state.as_str() {
            states.push(single.to_string());
        } else if let Some(arr) = raw_state.as_array() {
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(ToolInvokeError::invalid_params(
                        "state entries must be strings",
                    ));
                };
                states.push(s.to_string());
            }
        } else {
            return Err(ToolInvokeError::invalid_params(
                "state must be a string or array of strings",
            ));
        }
    }
    let port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    run_async_preserving_hash_kind(move || async move {
        port.query_workspace_list(states, limit, cursor)
            .await
            .map_err(map_query_error)
    })
}

/// Register read-only `libra_workspace_show` (MC-10).
pub fn workspace_show_tool() -> Tool {
    Tool::declare(
        "libra_workspace_show",
        "Show one workspace registry record by workspace_id (matches `libra --json agent workspace show`).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["workspace_id"],
            "properties": {
                "workspace_id": {"type": "string"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "workspace"],
            "properties": {
                "schema_version": {"type": "integer"},
                "workspace": workspace_record_schema()
            }
        }),
        workspace_show_fixture,
        workspace_show_invoke,
    )
}

fn workspace_show_fixture(repo: &Path) -> ToolFixture {
    let storage = repo.join(".libra");
    let workspace_id = "conformance-ws-show-1";
    let dummy_path = repo.join(".libra-conformance-ws-show");
    let _ = seed_workspace_record_for_fixture(
        &storage,
        workspace_id,
        &dummy_path,
        "conformance-wt-show",
        true,
        Some("mcp:mcp~conformance"),
        None,
    );
    ToolFixture::new(
        json!({"workspace_id": workspace_id}),
        json!({"workspace_id": 123}),
    )
}

fn workspace_show_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let workspace_id = arguments
        .get("workspace_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolInvokeError::invalid_params("workspace_id must be a non-empty string"))?
        .to_string();
    let port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    run_async_preserving_hash_kind(move || async move {
        port.query_workspace_show(&workspace_id)
            .await
            .map_err(map_query_error)
    })
}

/// Register write tool `libra_workspace_claim` (MC-11, requires `--allow-write`).
pub fn workspace_claim_tool() -> Tool {
    Tool::declare_write(
        "libra_workspace_claim",
        "Acquire a transactional, replayable linked workspace lease for the current worktree (including the main worktree; default TTL 600000 ms).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id"],
            "properties": {
                "operation_id": {"type": "string"},
                "lease_ttl_ms": {"type": "integer"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "operation_id",
                "session_id",
                "workspace_id",
                "worktree_id",
                "lease_owner",
                "lease_fence",
                "lease_expires_at"
            ],
            "properties": {
                "operation_id": {"type": "string"},
                "session_id": {"type": "string"},
                "workspace_id": {"type": "string"},
                "worktree_id": {"type": "string"},
                "lease_owner": {"type": "string"},
                "lease_fence": {"type": "integer"},
                "lease_expires_at": {"type": "integer"}
            }
        }),
        workspace_claim_fixture,
    )
}

fn workspace_claim_fixture(repo: &Path) -> ToolFixture {
    let storage = repo.join(".libra");
    cleanup_mcp_leases_for_fixture(&storage, "conformance");
    let cleanup_storage = storage.clone();
    ToolFixture::with_cleanup(
        json!({"operation_id": "conformance-ws-claim-1", "lease_ttl_ms": DEFAULT_LEASE_TTL_MS}),
        json!({"operation_id": "bad~op"}),
        move || {
            cleanup_mcp_leases_for_fixture(&cleanup_storage, "conformance");
        },
    )
}

/// Register write tool `libra_workspace_renew` (MC-38, requires `--allow-write`).
pub fn workspace_renew_tool() -> Tool {
    Tool::declare_write(
        "libra_workspace_renew",
        "Extend a current-worktree workspace lease owned by this actor (transactional, replayable, never shortens expiry, max 16 renews per lease).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "workspace_id", "lease_fence"],
            "properties": {
                "operation_id": {"type": "string"},
                "workspace_id": {"type": "string"},
                "lease_fence": {"type": "integer"},
                "lease_ttl_ms": {"type": "integer"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "operation_id",
                "session_id",
                "workspace_id",
                "lease_owner",
                "lease_fence",
                "lease_expires_at"
            ],
            "properties": {
                "operation_id": {"type": "string"},
                "session_id": {"type": "string"},
                "workspace_id": {"type": "string"},
                "lease_owner": {"type": "string"},
                "lease_fence": {"type": "integer"},
                "lease_expires_at": {"type": "integer"}
            }
        }),
        workspace_renew_fixture,
    )
}

fn seed_live_conformance_main_lease(repo: &Path, workspace_id: &str, claim_op_id: &str) {
    let storage = repo.join(".libra");
    cleanup_mcp_leases_for_fixture(&storage, "conformance");
    let storage_clone = storage.clone();
    let repo_id = run_async_preserving_hash_kind(move || async move {
        Ok(repository_id_for_storage(&storage_clone).await)
    })
    .unwrap_or_default();
    if repo_id.is_empty() || repo_id == "unavailable" {
        return;
    }
    let main_id = format_main_lease_worktree_id(&repo_id);
    let canonical = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let _ = seed_workspace_record_for_fixture(
        &storage,
        workspace_id,
        &canonical,
        &main_id,
        false,
        Some("mcp:mcp~conformance"),
        Some(DEFAULT_LEASE_TTL_MS),
    );
    let _ = seed_mcp_lease_for_fixture(
        &storage,
        workspace_id,
        "conformance",
        claim_op_id,
        DEFAULT_LEASE_TTL_MS,
    );
}

fn workspace_renew_fixture(repo: &Path) -> ToolFixture {
    let workspace_id = "conformance-ws-renew-1";
    seed_live_conformance_main_lease(repo, workspace_id, "conformance~seed-renew");
    let cleanup_storage = repo.join(".libra");
    ToolFixture::with_cleanup(
        json!({
            "operation_id": "conformance-ws-ren-1",
            "workspace_id": workspace_id,
            "lease_fence": 1
        }),
        json!({
            "operation_id": "bad~op",
            "workspace_id": workspace_id,
            "lease_fence": 1
        }),
        move || {
            cleanup_mcp_leases_for_fixture(&cleanup_storage, "conformance");
        },
    )
}

/// Register write tool `libra_workspace_release` (MC-41, requires `--allow-write`).
pub fn workspace_release_tool() -> Tool {
    Tool::declare_write(
        "libra_workspace_release",
        "Release a current-worktree workspace lease owned by this actor (transactional, replayable, always available even at quota or renew limit).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "workspace_id", "lease_fence"],
            "properties": {
                "operation_id": {"type": "string"},
                "workspace_id": {"type": "string"},
                "lease_fence": {"type": "integer"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "operation_id",
                "session_id",
                "workspace_id",
                "lease_fence",
                "released"
            ],
            "properties": {
                "operation_id": {"type": "string"},
                "session_id": {"type": "string"},
                "workspace_id": {"type": "string"},
                "lease_fence": {"type": "integer"},
                "released": {"type": "boolean"}
            }
        }),
        workspace_release_fixture,
    )
}

fn workspace_release_fixture(repo: &Path) -> ToolFixture {
    let workspace_id = "conformance-ws-release-1";
    seed_live_conformance_main_lease(repo, workspace_id, "conformance~seed-release");
    let cleanup_storage = repo.join(".libra");
    ToolFixture::with_cleanup(
        json!({
            "operation_id": "conformance-ws-rel-1",
            "workspace_id": workspace_id,
            "lease_fence": 1
        }),
        json!({
            "operation_id": "bad~op",
            "workspace_id": workspace_id,
            "lease_fence": 1
        }),
        move || {
            cleanup_mcp_leases_for_fixture(&cleanup_storage, "conformance");
        },
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::*;

    #[cfg(feature = "storage-sqlite")]
    async fn init_sqlite_test_repo(
        dir: &Path,
        repoid: &str,
    ) -> (
        sea_orm::DatabaseConnection,
        crate::internal::workspace::RepoIdentity,
    ) {
        let storage = dir.join(".libra");
        std::fs::create_dir_all(&storage).expect("create .libra");
        let db_path = storage.join(crate::utils::util::DATABASE);
        let conn = crate::internal::db::create_database(db_path.to_str().expect("utf-8 db path"))
            .await
            .expect("create sqlite db");
        crate::internal::config::ConfigKv::set_with_conn(&conn, "libra.repoid", repoid, false)
            .await
            .expect("insert libra.repoid");
        let identity = crate::internal::workspace::RepoIdentity::resolve(&conn)
            .await
            .expect("resolve repo identity");
        (conn, identity)
    }

    #[cfg(feature = "storage-redb")]
    async fn init_redb_test_store(dir: &Path) -> crate::storage::RedbGitStateStore {
        let path = dir.join("git_state.redb");
        crate::storage::RedbGitStateStore::create(&path).expect("create redb git state store")
    }

    #[tokio::test]
    async fn main_worktree_lease_id() {
        let dir = tempdir().expect("tempdir");
        let repoid = "repo-mc40-main-001";
        let expected = format!("main:{}", sha256_hex(repoid.as_bytes()));
        assert_eq!(expected.len(), 69);

        let ctx = McpWorktreeContext {
            repository_id: repoid.to_string(),
            canonical_root: std::fs::canonicalize(dir.path()).expect("canonical"),
            worktree_id: None,
        };

        #[cfg(feature = "storage-sqlite")]
        {
            let (conn, _identity) = init_sqlite_test_repo(dir.path(), repoid).await;
            let got = mcp_lease_worktree_id(&ctx, &conn)
                .await
                .expect("main worktree lease id");
            assert_eq!(got, expected);
        }

        #[cfg(feature = "storage-redb")]
        {
            let store = init_redb_test_store(dir.path()).await;
            let got = mcp_lease_worktree_id_with_store(&ctx, &store)
                .await
                .expect("main worktree lease id (redb)");
            assert_eq!(got, expected);
        }
    }

    #[tokio::test]
    async fn linked_worktree_lease_id() {
        let dir = tempdir().expect("tempdir");
        let repoid = "repo-mc40-linked-001";
        let wt_id = "feature-wt-0123456789abcdef";
        let ctx = McpWorktreeContext {
            repository_id: repoid.to_string(),
            canonical_root: std::fs::canonicalize(dir.path()).expect("canonical"),
            worktree_id: Some(wt_id.to_string()),
        };

        #[cfg(feature = "storage-sqlite")]
        {
            let (conn, _identity) = init_sqlite_test_repo(dir.path(), repoid).await;
            let got = mcp_lease_worktree_id(&ctx, &conn)
                .await
                .expect("linked worktree lease id");
            assert_eq!(got, wt_id);
        }

        #[cfg(feature = "storage-redb")]
        {
            let store = init_redb_test_store(dir.path()).await;
            let got = mcp_lease_worktree_id_with_store(&ctx, &store)
                .await
                .expect("linked worktree lease id (redb)");
            assert_eq!(got, wt_id);
        }
    }

    #[test]
    fn linked_ids_never_contain_colon() {
        // Deterministic pseudo-random generator across 1000 varied directory names,
        // including names containing colons, unicode, spaces, and punctuation.
        let mut seed: u64 = 0x517c_c1b7_2722_0a95;
        let alphabet: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:-_ .@/~";
        for i in 0..1000u32 {
            let mut name = String::new();
            let len = ((seed >> 3) % 24) + 1;
            for _ in 0..len {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let ch = alphabet[(seed as usize) % alphabet.len()] as char;
                name.push(ch);
            }
            if i % 7 == 0 {
                name.insert_str(0, "main:");
            }
            let path = PathBuf::from("/tmp/mc40-wt-root").join(&name);
            let id = crate::utils::util::worktree_instance_id(&path);
            assert!(
                !id.contains(':'),
                "worktree_instance_id('{name}') produced id with colon: {id}"
            );
        }
    }

    #[tokio::test]
    async fn main_identity_acquire_coexists_with_linked() {
        let dir = tempdir().expect("tempdir");
        let main_dir = dir.path().join("main");
        let linked_dir = dir.path().join("linked");
        std::fs::create_dir_all(&main_dir).expect("main dir");
        std::fs::create_dir_all(&linked_dir).expect("linked dir");
        let main_canon = std::fs::canonicalize(&main_dir).expect("canon main");
        let linked_canon = std::fs::canonicalize(&linked_dir).expect("canon linked");
        let repoid = "repo-mc40-coexist-001";

        let main_ctx = McpWorktreeContext {
            repository_id: repoid.to_string(),
            canonical_root: main_canon.clone(),
            worktree_id: None,
        };
        let linked_ctx = McpWorktreeContext {
            repository_id: repoid.to_string(),
            canonical_root: linked_canon.clone(),
            worktree_id: Some("linked-wt-a1".to_string()),
        };

        #[cfg(feature = "storage-sqlite")]
        {
            use crate::internal::workspace::{AcquireRequest, WorkspaceOwnerKind, WorkspaceStore};

            let (conn, identity) = init_sqlite_test_repo(&main_dir, repoid).await;
            let linked_id = mcp_lease_worktree_id(&linked_ctx, &conn)
                .await
                .expect("linked id");
            let linked_req = AcquireRequest::linked(
                linked_id,
                linked_canon.clone(),
                "mcp:mcp~actor-a",
                DEFAULT_LEASE_TTL_MS,
            )
            .with_owner(WorkspaceOwnerKind::Agent, Some("actor-a".to_string()));
            let linked_lease =
                WorkspaceStore::acquire_with_conn(&conn, &identity, &linked_req, 1000)
                    .await
                    .expect("acquire linked");

            let main_id = mcp_lease_worktree_id(&main_ctx, &conn)
                .await
                .expect("main id");
            let main_req = AcquireRequest::linked(
                main_id,
                main_canon.clone(),
                "mcp:mcp~actor-b",
                DEFAULT_LEASE_TTL_MS,
            )
            .with_owner(WorkspaceOwnerKind::Agent, Some("actor-b".to_string()));
            let main_lease = WorkspaceStore::acquire_with_conn(&conn, &identity, &main_req, 2000)
                .await
                .expect("acquire main coexisting with linked");
            assert_ne!(linked_lease.workspace_id, main_lease.workspace_id);
        }

        #[cfg(feature = "storage-redb")]
        {
            use crate::storage::{
                GitStateStore, WorkspaceLeaseAcquireOutcome, WorkspaceRecordKind,
                WorkspaceRecordOwnerKind, WorkspaceRecordRow, WorkspaceRecordState,
            };

            let store = init_redb_test_store(dir.path()).await;
            let linked_id = mcp_lease_worktree_id_with_store(&linked_ctx, &store)
                .await
                .expect("linked id (redb)");
            let linked_row = WorkspaceRecordRow {
                workspace_id: "ws-linked-1".to_string(),
                repo_id: repoid.to_string(),
                kind: WorkspaceRecordKind::Linked,
                worktree_id: Some(linked_id),
                path: linked_canon.to_string_lossy().into_owned(),
                owner_kind: WorkspaceRecordOwnerKind::Agent,
                owner_id: Some("actor-a".to_string()),
                task_id: None,
                session_id: Some("mcp~actor-a".to_string()),
                base_commit: None,
                branch: None,
                state: WorkspaceRecordState::Active,
                lease_owner: Some("mcp:mcp~actor-a".to_string()),
                lease_fence: 1,
                lease_expires_at: Some(1000 + DEFAULT_LEASE_TTL_MS),
                created_at: 1000,
                updated_at: 1000,
            };
            assert!(matches!(
                store
                    .acquire_workspace_lease(&linked_row)
                    .await
                    .expect("redb acquire linked"),
                WorkspaceLeaseAcquireOutcome::Acquired(_)
            ));

            let main_id = mcp_lease_worktree_id_with_store(&main_ctx, &store)
                .await
                .expect("main id (redb)");
            let main_row = WorkspaceRecordRow {
                workspace_id: "ws-main-1".to_string(),
                repo_id: repoid.to_string(),
                kind: WorkspaceRecordKind::Linked,
                worktree_id: Some(main_id),
                path: main_canon.to_string_lossy().into_owned(),
                owner_kind: WorkspaceRecordOwnerKind::Agent,
                owner_id: Some("actor-b".to_string()),
                task_id: None,
                session_id: Some("mcp~actor-b".to_string()),
                base_commit: None,
                branch: None,
                state: WorkspaceRecordState::Active,
                lease_owner: Some("mcp:mcp~actor-b".to_string()),
                lease_fence: 1,
                lease_expires_at: Some(2000 + DEFAULT_LEASE_TTL_MS),
                created_at: 2000,
                updated_at: 2000,
            };
            assert!(matches!(
                store
                    .acquire_workspace_lease(&main_row)
                    .await
                    .expect("redb acquire main coexisting"),
                WorkspaceLeaseAcquireOutcome::Acquired(_)
            ));
        }
    }

    #[tokio::test]
    async fn reserved_id_in_linked_metadata_fails_closed() {
        let dir = tempdir().expect("tempdir");
        let linked_dir = dir.path().join("linked-wt");
        let gitdir = linked_dir.join(".libra");
        std::fs::create_dir_all(&gitdir).expect("linked .libra");
        let repoid = "repo-mc40-spoof-001";
        let spoofed = format_main_lease_worktree_id(repoid);
        std::fs::write(gitdir.join("commondir"), "../main/.libra\n").expect("write commondir");
        std::fs::write(gitdir.join("worktree_id"), format!("{spoofed}\n"))
            .expect("write spoofed worktree_id");

        let ctx = McpWorktreeContext::from_worktree_paths(repoid.to_string(), &linked_dir, &gitdir)
            .expect("read real worktree metadata");
        assert_eq!(ctx.worktree_id.as_deref(), Some(spoofed.as_str()));

        #[cfg(feature = "storage-sqlite")]
        {
            let (conn, _identity) = init_sqlite_test_repo(dir.path(), repoid).await;
            let err = mcp_lease_worktree_id(&ctx, &conn)
                .await
                .expect_err("reserved main: prefix in linked metadata must fail closed");
            assert_eq!(err.stable_code, "LBR-AGENT-032");
        }

        #[cfg(feature = "storage-redb")]
        {
            let store = init_redb_test_store(dir.path()).await;
            let err = mcp_lease_worktree_id_with_store(&ctx, &store)
                .await
                .expect_err("reserved main: prefix in linked metadata must fail closed (redb)");
            assert_eq!(err.stable_code, "LBR-AGENT-032");
        }
    }

    #[tokio::test]
    async fn main_identity_collision_fails_closed() {
        let dir = tempdir().expect("tempdir");
        let main_dir = dir.path().join("main");
        let linked_dir = dir.path().join("linked");
        std::fs::create_dir_all(&main_dir).expect("main dir");
        std::fs::create_dir_all(&linked_dir).expect("linked dir");
        let main_canon = std::fs::canonicalize(&main_dir).expect("canon main");
        let linked_canon = std::fs::canonicalize(&linked_dir).expect("canon linked");
        let repoid = "repo-mc40-collision-001";
        let main_id = format_main_lease_worktree_id(repoid);

        let main_ctx = McpWorktreeContext {
            repository_id: repoid.to_string(),
            canonical_root: main_canon,
            worktree_id: None,
        };

        #[cfg(feature = "storage-sqlite")]
        {
            use crate::internal::workspace::{AcquireRequest, WorkspaceOwnerKind, WorkspaceStore};

            let (conn, identity) = init_sqlite_test_repo(&main_dir, repoid).await;
            let bad_req = AcquireRequest::linked(
                main_id.clone(),
                linked_canon.clone(),
                "other:intruder",
                DEFAULT_LEASE_TTL_MS,
            )
            .with_owner(WorkspaceOwnerKind::Agent, Some("intruder".to_string()));
            WorkspaceStore::acquire_with_conn(&conn, &identity, &bad_req, 1000)
                .await
                .expect("seed colliding main id on linked path");

            let err = mcp_lease_worktree_id(&main_ctx, &conn)
                .await
                .expect_err("main identity held by another path must fail closed");
            assert_eq!(err.stable_code, "LBR-AGENT-032");
        }

        #[cfg(feature = "storage-redb")]
        {
            use crate::storage::{
                GitStateStore, WorkspaceRecordKind, WorkspaceRecordOwnerKind, WorkspaceRecordRow,
                WorkspaceRecordState,
            };

            let store = init_redb_test_store(dir.path()).await;
            let bad_row = WorkspaceRecordRow {
                workspace_id: "ws-collide-1".to_string(),
                repo_id: repoid.to_string(),
                kind: WorkspaceRecordKind::Linked,
                worktree_id: Some(main_id.clone()),
                path: linked_canon.to_string_lossy().into_owned(),
                owner_kind: WorkspaceRecordOwnerKind::Agent,
                owner_id: Some("intruder".to_string()),
                task_id: None,
                session_id: None,
                base_commit: None,
                branch: None,
                state: WorkspaceRecordState::Active,
                lease_owner: Some("other:intruder".to_string()),
                lease_fence: 1,
                lease_expires_at: Some(1000 + DEFAULT_LEASE_TTL_MS),
                created_at: 1000,
                updated_at: 1000,
            };
            store
                .acquire_workspace_lease(&bad_row)
                .await
                .expect("seed colliding redb row");

            let err = mcp_lease_worktree_id_with_store(&main_ctx, &store)
                .await
                .expect_err("main identity collision must fail closed (redb)");
            assert_eq!(err.stable_code, "LBR-AGENT-032");
        }
    }

    #[tokio::test]
    async fn long_metadata_id_is_hashed() {
        let dir = tempdir().expect("tempdir");
        let repoid = "repo-mc40-long-wt-001";
        let long_wt = "a".repeat(4000);
        let expected = format!("wt-{}", sha256_hex(long_wt.as_bytes()));
        assert_eq!(expected.len(), 67);
        assert!(expected.starts_with("wt-"));
        assert!(expected[3..].bytes().all(|b| b.is_ascii_hexdigit()));

        let ctx = McpWorktreeContext {
            repository_id: repoid.to_string(),
            canonical_root: std::fs::canonicalize(dir.path()).expect("canonical"),
            worktree_id: Some(long_wt),
        };

        #[cfg(feature = "storage-sqlite")]
        {
            let (conn, _identity) = init_sqlite_test_repo(dir.path(), repoid).await;
            let got = mcp_lease_worktree_id(&ctx, &conn)
                .await
                .expect("hashed long metadata id");
            assert_eq!(got, expected);
            assert_eq!(got.len(), 67);
        }

        #[cfg(feature = "storage-redb")]
        {
            let store = init_redb_test_store(dir.path()).await;
            let got = mcp_lease_worktree_id_with_store(&ctx, &store)
                .await
                .expect("hashed long metadata id (redb)");
            assert_eq!(got, expected);
            assert_eq!(got.len(), 67);
        }
    }

    #[tokio::test]
    async fn long_repository_id_is_hashed() {
        let dir = tempdir().expect("tempdir");
        let long_repoid = "r".repeat(3000);
        let expected = format!("main:{}", sha256_hex(long_repoid.as_bytes()));
        assert_eq!(expected.len(), 69);
        assert!(expected.starts_with("main:"));
        assert!(expected[5..].bytes().all(|b| b.is_ascii_hexdigit()));

        let ctx = McpWorktreeContext {
            repository_id: long_repoid.clone(),
            canonical_root: std::fs::canonicalize(dir.path()).expect("canonical"),
            worktree_id: None,
        };

        #[cfg(feature = "storage-sqlite")]
        {
            let (conn, _identity) = init_sqlite_test_repo(dir.path(), &long_repoid).await;
            let got = mcp_lease_worktree_id(&ctx, &conn)
                .await
                .expect("hashed long repo id");
            assert_eq!(got, expected);
            assert_eq!(got.len(), 69);
        }

        #[cfg(feature = "storage-redb")]
        {
            let store = init_redb_test_store(dir.path()).await;
            let got = mcp_lease_worktree_id_with_store(&ctx, &store)
                .await
                .expect("hashed long repo id (redb)");
            assert_eq!(got, expected);
            assert_eq!(got.len(), 69);
        }
    }
}
