//! Shared full-repository snapshot helper (SNAP ①–⑨) for `command_test` and
//! `compat_*` integration targets (`plan-20261117-commit-signing.md` CS-01a).
//!
//! Self-contained so targets can include it via `#[path = "../helpers/snapshot.rs"]`.

#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
    str::FromStr,
};

use anyhow::{Context, Result, anyhow, bail};
use flate2::read::ZlibDecoder;
use git_internal::{hash::ObjectHash, internal::index::Index};
use libra::utils::client_storage::ClientStorage;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use sha1::{Digest as _, Sha1};
use sha2::{Digest as _, Sha256};
use walkdir::WalkDir;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefRow {
    pub id: i64,
    pub name: Option<String>,
    pub kind: String,
    pub commit: Option<String>,
    pub remote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SymbolicRefRow {
    pub name: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReflogRow {
    pub id: i64,
    pub ref_name: String,
    pub old_oid: String,
    pub new_oid: String,
    pub committer_name: String,
    pub committer_email: String,
    pub timestamp: i64,
    pub action: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IndexEntrySnap {
    pub path: String,
    pub stage: u8,
    pub mode: u32,
    pub oid: String,
    pub assume_valid: bool,
    pub extended: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
    pub name_length: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexExtensionSnap {
    pub signature: [u8; 4],
    pub sha256: String,
    pub len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSnap {
    pub entries: Vec<IndexEntrySnap>,
    pub extensions: Vec<IndexExtensionSnap>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeEntrySnap {
    File {
        sha256: String,
        len: u64,
        executable: bool,
    },
    Symlink {
        target_bytes: Vec<u8>,
    },
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfoSnap {
    pub obj_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConfigKvRow {
    pub id: i64,
    pub key: String,
    pub value: String,
    pub encrypted: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LegacyConfigRow {
    pub id: i64,
    pub configuration: String,
    pub name: Option<String>,
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OperationRow {
    pub op_id: String,
    pub repo_id: String,
    pub format_version: i64,
    pub kind: String,
    pub status: String,
    pub command_name: Option<String>,
    pub description: Option<String>,
    pub args_digest: Option<String>,
    pub actor: Option<String>,
    pub worktree_id: Option<String>,
    pub scope_kind: String,
    pub pre_view_oid: String,
    pub post_view_oid: String,
    pub restores_op_id: Option<String>,
    pub reverts_op_id: Option<String>,
    pub predecessor_map_oid: Option<String>,
    pub causal_context_id: Option<String>,
    pub start_ts: i64,
    pub end_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OperationParentRow {
    pub op_id: String,
    pub parent_op_id: String,
    pub ordinal: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OperationHeadRow {
    pub repo_id: String,
    pub scope_key: String,
    pub op_id: String,
    pub generation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OperationJournalRow {
    pub journal_id: String,
    pub op_id: String,
    pub phase: String,
    pub pre_view_oid: Option<String>,
    pub target_view_oid: Option<String>,
    pub owner: String,
    pub updated_at: i64,
    pub recovery_payload: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationLogSnap {
    pub operations: Vec<OperationRow>,
    pub parents: Vec<OperationParentRow>,
    pub heads: Vec<OperationHeadRow>,
    pub journal: Vec<OperationJournalRow>,
    pub pointer_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NoteRow {
    pub id: i64,
    pub notes_ref: String,
    pub object: String,
    pub blob: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSnapshot {
    /// ① Full `reference` table + `symbolic_ref` table (includes HEAD).
    pub refs: Vec<RefRow>,
    pub symbolic_refs: Vec<SymbolicRefRow>,
    /// ② Full `reflog` table.
    pub reflog: Vec<ReflogRow>,
    /// ③ Index entries (excluding stat cache) + extensions.
    pub index: Option<IndexSnap>,
    /// ④ Worktree excluding `.libra/`, inspected via `symlink_metadata`.
    pub worktree: BTreeMap<String, WorktreeEntrySnap>,
    /// ⑤ Logical object set: OID -> (type, size) from all loose & packed objects.
    pub objects: BTreeMap<String, ObjectInfoSnap>,
    /// ⑥ Local config storage: raw `config_kv` (ciphertext intact) + legacy `config`.
    pub config_kv: Vec<ConfigKvRow>,
    pub legacy_config: Vec<LegacyConfigRow>,
    /// ⑦ Operation-log v2 tables + `.libra/info/operation-pointer.json`.
    pub operation_log: OperationLogSnap,
    /// ⑧ Object physical layout: loose relative path -> SHA-256, pack/idx filename -> SHA-256.
    pub loose_files: BTreeMap<String, String>,
    pub pack_files: BTreeMap<String, String>,
    /// ⑨ Full `notes` table.
    pub notes: Vec<NoteRow>,
}

#[derive(Debug, Clone, Default)]
pub struct SnapCompareOptions {
    /// Command name for ⑦ unified operation-log relaxation (None = strict equality, e.g. preview commands).
    pub command_name: Option<String>,
    /// Whether the tested command succeeded (controls ⑦ head/pointer advancement and ⑤ failure relaxation).
    pub command_succeeded: bool,
    /// Allow failure-path unreachable blob/tree additions in ⑤ & matching loose files in ⑧.
    pub allow_failure_unreachable_blobs_trees: bool,
    /// Allow `maintenance.last-run` additions/updates in ⑥ (unified rule for `maintenance run` exit 0).
    pub allow_maintenance_last_run: bool,
}

impl SnapCompareOptions {
    /// Strict SNAP-EQ across all 9 components (used by preview commands and selftests).
    pub fn strict() -> Self {
        Self::default()
    }

    /// Unified SNAP-EQ rule for a non-preview failing command:
    /// - ⑤/⑧ allow newly added loose blob/tree objects (no commit/tag)
    /// - ⑦ allows the command's own operation/parent/journal rows, no head/pointer change
    pub fn failed_command(command_name: impl Into<String>) -> Self {
        Self {
            command_name: Some(command_name.into()),
            command_succeeded: false,
            allow_failure_unreachable_blobs_trees: true,
            allow_maintenance_last_run: false,
        }
    }

    /// Unified SNAP-EQ rule for a non-preview succeeding command (e.g., for SNAP-Δ checks):
    /// - ⑦ allows the command's own operation/parent/journal rows and head/pointer advancement
    /// - ⑥ allows `maintenance.last-run` if `command_name == "maintenance"`
    pub fn succeeded_command(command_name: impl Into<String>) -> Self {
        let name = command_name.into();
        let allow_maintenance_last_run = name == "maintenance";
        Self {
            command_name: Some(name),
            command_succeeded: true,
            allow_failure_unreachable_blobs_trees: false,
            allow_maintenance_last_run,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn sha1_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

fn sha256_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

async fn table_exists(db: &DatabaseConnection, table: &str) -> Result<bool> {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
            [table.into()],
        ))
        .await
        .with_context(|| format!("failed to query sqlite_master for table '{table}'"))?;
    Ok(row.is_some())
}

fn query_string(row: &sea_orm::QueryResult, col: &str) -> Result<String> {
    row.try_get("", col)
        .with_context(|| format!("missing string column '{col}'"))
}

fn query_opt_string(row: &sea_orm::QueryResult, col: &str) -> Result<Option<String>> {
    row.try_get("", col)
        .with_context(|| format!("missing optional string column '{col}'"))
}

fn query_i64(row: &sea_orm::QueryResult, col: &str) -> Result<i64> {
    row.try_get("", col)
        .with_context(|| format!("missing integer column '{col}'"))
}

fn query_opt_i64(row: &sea_orm::QueryResult, col: &str) -> Result<Option<i64>> {
    row.try_get("", col)
        .with_context(|| format!("missing optional integer column '{col}'"))
}

/// Capture a full repository snapshot (SNAP ①–⑨) at `repo_root`.
pub async fn capture_snapshot(repo_root: &Path) -> Result<RepoSnapshot> {
    let storage_dir = repo_root.join(".libra");
    let db_path = storage_dir.join("libra.db");
    if !db_path.exists() {
        bail!("repository database not found at {}", db_path.display());
    }

    let db_url = format!("sqlite://{}?mode=ro", db_path.display());
    let db = Database::connect(&db_url)
        .await
        .with_context(|| format!("failed to connect read-only to {}", db_path.display()))?;

    // ① refs & symbolic_refs
    let refs = capture_refs(&db).await?;
    let symbolic_refs = capture_symbolic_refs(&db).await?;

    // ② reflog
    let reflog = capture_reflog(&db).await?;

    // ⑥ local config (raw, un-decrypted)
    let config_kv = capture_config_kv(&db).await?;
    let legacy_config = capture_legacy_config(&db).await?;

    // Determine object hash length from local config (default SHA-1 = 20 bytes).
    let hash_len = config_kv
        .iter()
        .find(|r| r.key.eq_ignore_ascii_case("core.objectformat"))
        .map(|r| {
            if r.value.eq_ignore_ascii_case("sha256") {
                32usize
            } else {
                20usize
            }
        })
        .unwrap_or(20usize);

    // ⑦ operation-log
    let operation_log = capture_operation_log(&db, &storage_dir).await?;

    // ⑨ notes
    let notes = capture_notes(&db).await?;

    let _ = db.close().await;

    // ③ index
    let index_path = storage_dir.join("index");
    let index = if index_path.exists() {
        Some(capture_index(&index_path, hash_len)?)
    } else {
        None
    };

    // ④ worktree
    let worktree = capture_worktree(repo_root)?;

    // ⑤ & ⑧ objects (loose + pack)
    let (objects, loose_files, pack_files) =
        capture_objects(&storage_dir.join("objects"), hash_len)?;

    Ok(RepoSnapshot {
        refs,
        symbolic_refs,
        reflog,
        index,
        worktree,
        objects,
        config_kv,
        legacy_config,
        operation_log,
        loose_files,
        pack_files,
        notes,
    })
}

async fn capture_refs(db: &DatabaseConnection) -> Result<Vec<RefRow>> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, name, kind, \"commit\", remote FROM reference ORDER BY id",
        ))
        .await
        .context("failed to query reference table")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(RefRow {
            id: query_i64(&row, "id")?,
            name: query_opt_string(&row, "name")?,
            kind: query_string(&row, "kind")?,
            commit: query_opt_string(&row, "commit")?,
            remote: query_opt_string(&row, "remote")?,
        });
    }
    Ok(out)
}

async fn capture_symbolic_refs(db: &DatabaseConnection) -> Result<Vec<SymbolicRefRow>> {
    if !table_exists(db, "symbolic_ref").await? {
        return Ok(Vec::new());
    }
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name, target FROM symbolic_ref ORDER BY name",
        ))
        .await
        .context("failed to query symbolic_ref table")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(SymbolicRefRow {
            name: query_string(&row, "name")?,
            target: query_string(&row, "target")?,
        });
    }
    Ok(out)
}

async fn capture_reflog(db: &DatabaseConnection) -> Result<Vec<ReflogRow>> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, ref_name, old_oid, new_oid, committer_name, committer_email, timestamp, action, message FROM reflog ORDER BY id",
        ))
        .await
        .context("failed to query reflog table")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ReflogRow {
            id: query_i64(&row, "id")?,
            ref_name: query_string(&row, "ref_name")?,
            old_oid: query_string(&row, "old_oid")?,
            new_oid: query_string(&row, "new_oid")?,
            committer_name: query_string(&row, "committer_name")?,
            committer_email: query_string(&row, "committer_email")?,
            timestamp: query_i64(&row, "timestamp")?,
            action: query_string(&row, "action")?,
            message: query_string(&row, "message")?,
        });
    }
    Ok(out)
}

async fn capture_config_kv(db: &DatabaseConnection) -> Result<Vec<ConfigKvRow>> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, key, value, encrypted FROM config_kv ORDER BY id",
        ))
        .await
        .context("failed to query config_kv table")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ConfigKvRow {
            id: query_i64(&row, "id")?,
            key: query_string(&row, "key")?,
            value: query_string(&row, "value")?,
            encrypted: query_i64(&row, "encrypted")?,
        });
    }
    Ok(out)
}

async fn capture_legacy_config(db: &DatabaseConnection) -> Result<Vec<LegacyConfigRow>> {
    if !table_exists(db, "config").await? {
        return Ok(Vec::new());
    }
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, configuration, name, key, value FROM config ORDER BY id",
        ))
        .await
        .context("failed to query legacy config table")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(LegacyConfigRow {
            id: query_i64(&row, "id")?,
            configuration: query_string(&row, "configuration")?,
            name: query_opt_string(&row, "name")?,
            key: query_string(&row, "key")?,
            value: query_string(&row, "value")?,
        });
    }
    Ok(out)
}

async fn capture_operation_log(
    db: &DatabaseConnection,
    storage_dir: &Path,
) -> Result<OperationLogSnap> {
    let operations = if table_exists(db, "operation").await? {
        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT op_id, repo_id, format_version, kind, status, command_name, description, args_digest, actor, worktree_id, scope_kind, pre_view_oid, post_view_oid, restores_op_id, reverts_op_id, predecessor_map_oid, causal_context_id, start_ts, end_ts FROM operation ORDER BY op_id",
            ))
            .await
            .context("failed to query operation table")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(OperationRow {
                op_id: query_string(&row, "op_id")?,
                repo_id: query_string(&row, "repo_id")?,
                format_version: query_i64(&row, "format_version")?,
                kind: query_string(&row, "kind")?,
                status: query_string(&row, "status")?,
                command_name: query_opt_string(&row, "command_name")?,
                description: query_opt_string(&row, "description")?,
                args_digest: query_opt_string(&row, "args_digest")?,
                actor: query_opt_string(&row, "actor")?,
                worktree_id: query_opt_string(&row, "worktree_id")?,
                scope_kind: query_string(&row, "scope_kind")?,
                pre_view_oid: query_string(&row, "pre_view_oid")?,
                post_view_oid: query_string(&row, "post_view_oid")?,
                restores_op_id: query_opt_string(&row, "restores_op_id")?,
                reverts_op_id: query_opt_string(&row, "reverts_op_id")?,
                predecessor_map_oid: query_opt_string(&row, "predecessor_map_oid")?,
                causal_context_id: query_opt_string(&row, "causal_context_id")?,
                start_ts: query_i64(&row, "start_ts")?,
                end_ts: query_opt_i64(&row, "end_ts")?,
            });
        }
        out
    } else {
        Vec::new()
    };

    let parents = if table_exists(db, "operation_parent").await? {
        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT op_id, parent_op_id, ordinal FROM operation_parent ORDER BY op_id, ordinal, parent_op_id",
            ))
            .await
            .context("failed to query operation_parent table")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(OperationParentRow {
                op_id: query_string(&row, "op_id")?,
                parent_op_id: query_string(&row, "parent_op_id")?,
                ordinal: query_i64(&row, "ordinal")?,
            });
        }
        out
    } else {
        Vec::new()
    };

    let heads = if table_exists(db, "operation_head").await? {
        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT repo_id, scope_key, op_id, generation FROM operation_head ORDER BY repo_id, scope_key, op_id, generation",
            ))
            .await
            .context("failed to query operation_head table")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(OperationHeadRow {
                repo_id: query_string(&row, "repo_id")?,
                scope_key: query_string(&row, "scope_key")?,
                op_id: query_string(&row, "op_id")?,
                generation: query_i64(&row, "generation")?,
            });
        }
        out
    } else {
        Vec::new()
    };

    let journal = if table_exists(db, "operation_journal").await? {
        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT journal_id, op_id, phase, pre_view_oid, target_view_oid, owner, updated_at, recovery_payload FROM operation_journal ORDER BY journal_id",
            ))
            .await
            .context("failed to query operation_journal table")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(OperationJournalRow {
                journal_id: query_string(&row, "journal_id")?,
                op_id: query_string(&row, "op_id")?,
                phase: query_string(&row, "phase")?,
                pre_view_oid: query_opt_string(&row, "pre_view_oid")?,
                target_view_oid: query_opt_string(&row, "target_view_oid")?,
                owner: query_string(&row, "owner")?,
                updated_at: query_i64(&row, "updated_at")?,
                recovery_payload: query_opt_string(&row, "recovery_payload")?,
            });
        }
        out
    } else {
        Vec::new()
    };

    let pointer_path = storage_dir.join("info").join("operation-pointer.json");
    let pointer_bytes = match fs::read(&pointer_path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to read operation pointer {}",
                    pointer_path.display()
                )
            });
        }
    };

    Ok(OperationLogSnap {
        operations,
        parents,
        heads,
        journal,
        pointer_bytes,
    })
}

async fn capture_notes(db: &DatabaseConnection) -> Result<Vec<NoteRow>> {
    if !table_exists(db, "notes").await? {
        return Ok(Vec::new());
    }
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, notes_ref, object, blob FROM notes ORDER BY id",
        ))
        .await
        .context("failed to query notes table")?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(NoteRow {
            id: query_i64(&row, "id")?,
            notes_ref: query_string(&row, "notes_ref")?,
            object: query_string(&row, "object")?,
            blob: query_string(&row, "blob")?,
        });
    }
    Ok(out)
}

fn capture_index(index_path: &Path, hash_len: usize) -> Result<IndexSnap> {
    let index = Index::load(index_path)
        .map_err(|e| anyhow!("failed to load index {}: {e}", index_path.display()))?;
    let mut entries = Vec::new();
    for entry in index
        .tracked_entries(0)
        .into_iter()
        .chain(index.tracked_entries(1))
        .chain(index.tracked_entries(2))
        .chain(index.tracked_entries(3))
    {
        entries.push(IndexEntrySnap {
            path: entry.name.clone(),
            stage: entry.flags.stage,
            mode: entry.mode,
            oid: entry.hash.to_string(),
            assume_valid: entry.flags.assume_valid,
            extended: entry.flags.extended,
            skip_worktree: entry.flags.skip_worktree,
            intent_to_add: entry.flags.intent_to_add,
            name_length: entry.flags.name_length,
        });
    }
    entries.sort();

    let raw = fs::read(index_path)
        .with_context(|| format!("failed to read raw index {}", index_path.display()))?;
    let extensions = parse_index_extensions(&raw, hash_len)?;

    Ok(IndexSnap {
        entries,
        extensions,
    })
}

fn parse_index_extensions(raw: &[u8], hash_len: usize) -> Result<Vec<IndexExtensionSnap>> {
    if raw.len() < 12 + hash_len {
        bail!("index file too short ({} bytes)", raw.len());
    }
    if &raw[0..4] != b"DIRC" {
        bail!("index file missing DIRC header");
    }
    let version = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let entry_count = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
    let body_end = raw.len() - hash_len;
    let mut pos = 12usize;

    for _ in 0..entry_count {
        let entry_start = pos;
        let fixed_len = 40 + hash_len + 2;
        if pos + fixed_len > body_end {
            bail!("truncated index entry header");
        }
        let flags = u16::from_be_bytes([raw[pos + 40 + hash_len], raw[pos + 40 + hash_len + 1]]);
        pos += fixed_len;
        if version >= 3 && (flags & 0x4000) != 0 {
            if pos + 2 > body_end {
                bail!("truncated index v3 extended flags");
            }
            pos += 2;
        }
        if version >= 4 {
            // Skip varint prefix strip length.
            while pos < body_end {
                let b = raw[pos];
                pos += 1;
                if (b & 0x80) == 0 {
                    break;
                }
            }
            let nul = raw[pos..body_end]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| anyhow!("unterminated index v4 entry path"))?;
            pos += nul + 1;
        } else {
            let nul = raw[pos..body_end]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| anyhow!("unterminated index entry path"))?;
            pos += nul + 1;
            let entry_len = pos - entry_start;
            let pad = (8 - (entry_len % 8)) % 8;
            pos += pad;
            if pos > body_end {
                bail!("index entry padding exceeds body");
            }
        }
    }

    let mut extensions = Vec::new();
    while pos < body_end {
        if pos + 8 > body_end {
            bail!("truncated index extension header at offset {pos}");
        }
        let signature = [raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]];
        let ext_len =
            u32::from_be_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
        pos += 8;
        if pos + ext_len > body_end {
            bail!("truncated index extension body");
        }
        let payload = &raw[pos..pos + ext_len];
        extensions.push(IndexExtensionSnap {
            signature,
            sha256: sha256_hex(payload),
            len: ext_len,
        });
        pos += ext_len;
    }

    Ok(extensions)
}

fn capture_worktree(repo_root: &Path) -> Result<BTreeMap<String, WorktreeEntrySnap>> {
    let mut entries = BTreeMap::new();
    for entry in WalkDir::new(repo_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 1 && e.file_name() == ".libra" {
                return false;
            }
            true
        })
    {
        let entry = entry.context("failed to walk worktree")?;
        if entry.depth() == 0 {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(repo_root)
            .context("failed to relativize worktree path")?;
        let rel_key = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let meta = fs::symlink_metadata(entry.path())
            .with_context(|| format!("symlink_metadata failed for {}", entry.path().display()))?;
        let ft = meta.file_type();
        let snap = if ft.is_symlink() {
            let target = fs::read_link(entry.path())
                .with_context(|| format!("read_link failed for {}", entry.path().display()))?;
            #[cfg(unix)]
            let target_bytes = {
                use std::os::unix::ffi::OsStrExt;
                target.as_os_str().as_bytes().to_vec()
            };
            #[cfg(not(unix))]
            let target_bytes = target.to_string_lossy().as_bytes().to_vec();
            WorktreeEntrySnap::Symlink { target_bytes }
        } else if ft.is_dir() {
            WorktreeEntrySnap::Dir
        } else {
            let bytes = fs::read(entry.path()).with_context(|| {
                format!("failed to read worktree file {}", entry.path().display())
            })?;
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                (meta.permissions().mode() & 0o111) != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            WorktreeEntrySnap::File {
                sha256: sha256_hex(&bytes),
                len: bytes.len() as u64,
                executable,
            }
        };
        entries.insert(rel_key, snap);
    }
    Ok(entries)
}

type CapturedObjects = (
    BTreeMap<String, ObjectInfoSnap>,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
);

fn capture_objects(objects_dir: &Path, hash_len: usize) -> Result<CapturedObjects> {
    let mut objects = BTreeMap::new();
    let mut loose_files = BTreeMap::new();
    let mut pack_files = BTreeMap::new();

    if !objects_dir.exists() {
        return Ok((objects, loose_files, pack_files));
    }

    // 1. Loose objects
    for top in fs::read_dir(objects_dir)
        .with_context(|| format!("failed to read {}", objects_dir.display()))?
    {
        let top = top?;
        let name = top.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "pack" || name_str == "info" {
            continue;
        }
        if name_str.len() != 2 || !name_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if !top.file_type()?.is_dir() {
            continue;
        }
        for leaf in fs::read_dir(top.path())? {
            let leaf = leaf?;
            if !leaf.file_type()?.is_file() {
                continue;
            }
            let leaf_name = leaf.file_name().to_string_lossy().into_owned();
            let rel_path = format!("{name_str}/{leaf_name}");
            let oid = format!("{name_str}{leaf_name}");
            let raw = fs::read(leaf.path()).with_context(|| {
                format!("failed to read loose object {}", leaf.path().display())
            })?;
            loose_files.insert(rel_path, sha256_hex(&raw));

            let (obj_type, size) = parse_loose_object_header(&raw).with_context(|| {
                format!("failed to parse loose object {}", leaf.path().display())
            })?;
            objects.insert(oid, ObjectInfoSnap { obj_type, size });
        }
    }

    // 2. Pack directory (strict parse of every .idx + checksum check of .pack & .idx)
    let pack_dir = objects_dir.join("pack");
    if pack_dir.exists() {
        let mut idx_paths = Vec::new();
        for entry in fs::read_dir(&pack_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            let raw = fs::read(entry.path()).with_context(|| {
                format!("failed to read pack dir file {}", entry.path().display())
            })?;
            pack_files.insert(fname.clone(), sha256_hex(&raw));
            if fname.ends_with(".idx") {
                idx_paths.push(entry.path());
            } else if fname.ends_with(".pack") {
                verify_pack_trailer(&raw, hash_len).with_context(|| {
                    format!("invalid pack trailer in {}", entry.path().display())
                })?;
            }
        }
        idx_paths.sort();

        if !idx_paths.is_empty() {
            let storage = ClientStorage::try_init(objects_dir.to_path_buf())
                .map_err(|e| anyhow!("failed to initialize ClientStorage for pack reads: {e}"))?;
            for idx_path in idx_paths {
                let raw_idx = fs::read(&idx_path)?;
                let oids = parse_pack_idx_strict(&raw_idx, hash_len).with_context(|| {
                    format!("failed to parse pack index {}", idx_path.display())
                })?;
                for oid in oids {
                    let hash = ObjectHash::from_str(&oid)
                        .map_err(|e| anyhow!("invalid OID '{oid}' in pack index: {e}"))?;
                    let obj_type = storage
                        .get_object_type(&hash)
                        .map_err(|e| anyhow!("failed to read packed object type {oid}: {e}"))?;
                    let data = storage
                        .get(&hash)
                        .map_err(|e| anyhow!("failed to read packed object payload {oid}: {e}"))?;
                    objects.entry(oid).or_insert(ObjectInfoSnap {
                        obj_type: obj_type.to_string(),
                        size: data.len() as u64,
                    });
                }
            }
        }
    }

    Ok((objects, loose_files, pack_files))
}

fn parse_loose_object_header(compressed: &[u8]) -> Result<(String, u64)> {
    let mut decoder = ZlibDecoder::new(compressed);
    let mut decompressed = Vec::new();
    decoder
        .read_to_end(&mut decompressed)
        .context("zlib decompression failed")?;
    let nul_pos = decompressed
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| anyhow!("missing NUL separator in loose object header"))?;
    let header =
        std::str::from_utf8(&decompressed[..nul_pos]).context("non-UTF-8 loose object header")?;
    let (obj_type, size_str) = header
        .split_once(' ')
        .ok_or_else(|| anyhow!("malformed loose object header '{header}'"))?;
    let size: u64 = size_str
        .parse()
        .with_context(|| format!("invalid loose object size '{size_str}'"))?;
    let body_len = (decompressed.len() - nul_pos - 1) as u64;
    if body_len != size {
        bail!("loose object size mismatch: header says {size}, payload has {body_len} bytes");
    }
    Ok((obj_type.to_string(), size))
}

fn verify_pack_trailer(raw: &[u8], hash_len: usize) -> Result<()> {
    if raw.len() < 12 + hash_len {
        bail!("pack file too short ({} bytes)", raw.len());
    }
    if &raw[0..4] != b"PACK" {
        bail!("pack file missing PACK magic");
    }
    let body = &raw[..raw.len() - hash_len];
    let trailer = &raw[raw.len() - hash_len..];
    let expected = if hash_len == 32 {
        sha256_bytes(body)
    } else {
        sha1_bytes(body)
    };
    if trailer != expected.as_slice() {
        bail!("pack trailer checksum mismatch");
    }
    Ok(())
}

fn parse_pack_idx_strict(raw: &[u8], hash_len: usize) -> Result<Vec<String>> {
    const V2_MAGIC: [u8; 4] = [0xff, b't', b'O', b'c'];
    let is_v2 = raw.len() >= 8 && raw[0..4] == V2_MAGIC;

    if raw.len() < hash_len * 2 {
        bail!("pack idx too short ({} bytes)", raw.len());
    }
    // Verify trailing idx checksum.
    let body = &raw[..raw.len() - hash_len];
    let trailer = &raw[raw.len() - hash_len..];
    let expected = if hash_len == 32 {
        sha256_bytes(body)
    } else {
        sha1_bytes(body)
    };
    if trailer != expected.as_slice() {
        bail!("pack idx checksum mismatch");
    }

    if is_v2 {
        let version = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != 2 {
            bail!("unsupported pack idx version {version}");
        }
        let fanout_start = 8usize;
        let fanout_end = fanout_start + 256 * 4;
        if raw.len() < fanout_end + hash_len * 2 {
            bail!("truncated v2 pack idx fanout");
        }
        let mut prev = 0u32;
        for i in 0..256 {
            let off = fanout_start + i * 4;
            let val = u32::from_be_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
            if val < prev {
                bail!("non-monotonic fanout in v2 pack idx at slot {i}");
            }
            prev = val;
        }
        let count = prev as usize;
        let names_start = fanout_end;
        let names_end = names_start + count * hash_len;
        let min_len = names_end + count * 4 + count * 4 + hash_len * 2;
        if raw.len() < min_len {
            bail!(
                "truncated v2 pack idx: expected at least {min_len} bytes, got {}",
                raw.len()
            );
        }
        let mut oids = Vec::with_capacity(count);
        for i in 0..count {
            let start = names_start + i * hash_len;
            oids.push(hex::encode(&raw[start..start + hash_len]));
        }
        Ok(oids)
    } else {
        // v1 idx (SHA-1 only)
        if hash_len != 20 {
            bail!("v1 pack idx is only valid for SHA-1 repositories");
        }
        let fanout_end = 256 * 4;
        if raw.len() < fanout_end + hash_len * 2 {
            bail!("truncated v1 pack idx fanout");
        }
        let mut prev = 0u32;
        for i in 0..256 {
            let off = i * 4;
            let val = u32::from_be_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
            if val < prev {
                bail!("non-monotonic fanout in v1 pack idx at slot {i}");
            }
            prev = val;
        }
        let count = prev as usize;
        let expected_len = fanout_end + count * 24 + hash_len * 2;
        if raw.len() != expected_len {
            bail!(
                "v1 pack idx length mismatch: expected {expected_len}, got {}",
                raw.len()
            );
        }
        let mut oids = Vec::with_capacity(count);
        for i in 0..count {
            let start = fanout_end + i * 24 + 4;
            oids.push(hex::encode(&raw[start..start + 20]));
        }
        Ok(oids)
    }
}

/// Compare two snapshots according to `opts`. Returns a list of component diffs
/// (empty means equal).
pub fn diff_snapshots(
    before: &RepoSnapshot,
    after: &RepoSnapshot,
    opts: &SnapCompareOptions,
) -> Vec<String> {
    let mut diffs = Vec::new();

    // ① refs & symbolic_refs
    if before.refs != after.refs {
        diffs.push("component ① refs changed".to_string());
    }
    if before.symbolic_refs != after.symbolic_refs {
        diffs.push("component ① symbolic_refs changed".to_string());
    }

    // ② reflog
    if before.reflog != after.reflog {
        diffs.push("component ② reflog changed".to_string());
    }

    // ③ index
    if before.index != after.index {
        diffs.push("component ③ index changed".to_string());
    }

    // ④ worktree
    if before.worktree != after.worktree {
        diffs.push("component ④ worktree changed".to_string());
    }

    // ⑤ logical objects & ⑧ physical layout
    diff_objects_and_layout(before, after, opts, &mut diffs);

    // ⑥ local config
    diff_config(before, after, opts, &mut diffs);

    // ⑦ operation-log
    diff_operation_log(before, after, opts, &mut diffs);

    // ⑨ notes
    if before.notes != after.notes {
        diffs.push("component ⑨ notes changed".to_string());
    }

    diffs
}

fn diff_objects_and_layout(
    before: &RepoSnapshot,
    after: &RepoSnapshot,
    opts: &SnapCompareOptions,
    diffs: &mut Vec<String>,
) {
    if !opts.allow_failure_unreachable_blobs_trees {
        if before.objects != after.objects {
            diffs.push("component ⑤ objects changed".to_string());
        }
        if before.loose_files != after.loose_files {
            diffs.push("component ⑧ loose_files changed".to_string());
        }
        if before.pack_files != after.pack_files {
            diffs.push("component ⑧ pack_files changed".to_string());
        }
        return;
    }

    // Failure-path unified rule:
    // - All existing objects must remain identical
    // - Newly added objects must be blob or tree only (never commit or tag)
    // - Pack files must be strictly unchanged
    // - Existing loose files must have identical SHA-256; newly added loose files
    //   must correspond 1-to-1 with newly added blob/tree OIDs
    let mut allowed_new_oids = BTreeSet::new();
    for (oid, info) in &before.objects {
        match after.objects.get(oid) {
            Some(after_info) if after_info == info => {}
            _ => {
                diffs.push(format!("component ⑤ existing object {oid} changed/removed"));
            }
        }
    }
    for (oid, info) in &after.objects {
        if !before.objects.contains_key(oid) {
            if info.obj_type == "blob" || info.obj_type == "tree" {
                allowed_new_oids.insert(oid.clone());
            } else {
                diffs.push(format!(
                    "component ⑤ disallowed new {} object {oid} on failure path",
                    info.obj_type
                ));
            }
        }
    }

    if before.pack_files != after.pack_files {
        diffs.push("component ⑧ pack_files changed on failure path".to_string());
    }
    for (rel, hash) in &before.loose_files {
        match after.loose_files.get(rel) {
            Some(after_hash) if after_hash == hash => {}
            _ => {
                diffs.push(format!(
                    "component ⑧ existing loose file {rel} changed/removed"
                ));
            }
        }
    }
    for rel in after.loose_files.keys() {
        if !before.loose_files.contains_key(rel) {
            let oid = rel.replace('/', "");
            if !allowed_new_oids.contains(&oid) {
                diffs.push(format!(
                    "component ⑧ unexpected new loose file {rel} without matching allowed blob/tree"
                ));
            }
        }
    }
}

fn diff_config(
    before: &RepoSnapshot,
    after: &RepoSnapshot,
    opts: &SnapCompareOptions,
    diffs: &mut Vec<String>,
) {
    if before.legacy_config != after.legacy_config {
        diffs.push("component ⑥ legacy config changed".to_string());
    }
    if !opts.allow_maintenance_last_run {
        if before.config_kv != after.config_kv {
            diffs.push("component ⑥ config_kv changed".to_string());
        }
        return;
    }

    let filter_rows = |rows: &[ConfigKvRow]| -> Vec<(String, String, i64)> {
        rows.iter()
            .filter(|r| !(r.key == "maintenance.last-run" && r.encrypted == 0))
            .map(|r| (r.key.clone(), r.value.clone(), r.encrypted))
            .collect()
    };
    if filter_rows(&before.config_kv) != filter_rows(&after.config_kv) {
        diffs.push("component ⑥ config_kv changed outside maintenance.last-run".to_string());
    }
}

fn diff_operation_log(
    before: &RepoSnapshot,
    after: &RepoSnapshot,
    opts: &SnapCompareOptions,
    diffs: &mut Vec<String>,
) {
    let Some(cmd) = opts.command_name.as_deref() else {
        if before.operation_log != after.operation_log {
            diffs.push("component ⑦ operation_log changed".to_string());
        }
        return;
    };

    let before_ops: BTreeMap<&str, &OperationRow> = before
        .operation_log
        .operations
        .iter()
        .map(|r| (r.op_id.as_str(), r))
        .collect();
    let after_ops: BTreeMap<&str, &OperationRow> = after
        .operation_log
        .operations
        .iter()
        .map(|r| (r.op_id.as_str(), r))
        .collect();

    let mut allowed_op_ids = BTreeSet::new();
    for (op_id, b_row) in &before_ops {
        match after_ops.get(op_id) {
            Some(a_row) if a_row == b_row => {}
            Some(a_row)
                if b_row.status == "running"
                    && b_row.command_name.as_deref() == Some(cmd)
                    && a_row.command_name.as_deref() == Some(cmd) =>
            {
                allowed_op_ids.insert((*op_id).to_string());
            }
            _ => {
                diffs.push(format!("component ⑦ existing operation {op_id} mutated"));
            }
        }
    }
    for (op_id, a_row) in &after_ops {
        if !before_ops.contains_key(op_id) {
            if a_row.command_name.as_deref() == Some(cmd) {
                allowed_op_ids.insert((*op_id).to_string());
            } else {
                diffs.push(format!(
                    "component ⑦ unexpected new operation {op_id} for command {:?}",
                    a_row.command_name
                ));
            }
        }
    }

    // operation_parent: existing unchanged, new rows only for allowed_op_ids
    let before_parents: BTreeSet<&OperationParentRow> =
        before.operation_log.parents.iter().collect();
    let after_parents: BTreeSet<&OperationParentRow> = after.operation_log.parents.iter().collect();
    for row in &before_parents {
        if !after_parents.contains(row) {
            diffs.push(format!(
                "component ⑦ operation_parent removed for {}",
                row.op_id
            ));
        }
    }
    for row in &after_parents {
        if !before_parents.contains(row) && !allowed_op_ids.contains(&row.op_id) {
            diffs.push(format!(
                "component ⑦ unexpected operation_parent added for {}",
                row.op_id
            ));
        }
    }

    // operation_journal: only rows belonging to allowed_op_ids may differ
    let before_journal: Vec<&OperationJournalRow> = before
        .operation_log
        .journal
        .iter()
        .filter(|r| !allowed_op_ids.contains(&r.op_id))
        .collect();
    let after_journal: Vec<&OperationJournalRow> = after
        .operation_log
        .journal
        .iter()
        .filter(|r| !allowed_op_ids.contains(&r.op_id))
        .collect();
    if before_journal != after_journal {
        diffs.push("component ⑦ operation_journal changed for unrelated operation".to_string());
    }

    // operation_head & operation-pointer.json
    if !opts.command_succeeded {
        if before.operation_log.heads != after.operation_log.heads {
            diffs.push("component ⑦ operation_head changed on failed command".to_string());
        }
        if before.operation_log.pointer_bytes != after.operation_log.pointer_bytes {
            diffs.push("component ⑦ operation-pointer.json changed on failed command".to_string());
        }
    } else {
        for head in &after.operation_log.heads {
            let is_scope_generation_sentinel =
                head.op_id == "__scope_generation__" && !allowed_op_ids.is_empty();
            if !before.operation_log.heads.contains(head)
                && !allowed_op_ids.contains(&head.op_id)
                && !is_scope_generation_sentinel
            {
                diffs.push(format!(
                    "component ⑦ operation_head advanced to unrelated op {}",
                    head.op_id
                ));
            }
        }
    }
}

/// Assert that two snapshots are equal under `opts`.
pub fn assert_snap_eq(before: &RepoSnapshot, after: &RepoSnapshot, opts: &SnapCompareOptions) {
    let diffs = diff_snapshots(before, after, opts);
    assert!(
        diffs.is_empty(),
        "SNAP-EQ assertion failed:\n{}",
        diffs.join("\n")
    );
}

/// Assert that two snapshots are NOT equal under `opts`.
pub fn assert_snap_ne(
    before: &RepoSnapshot,
    after: &RepoSnapshot,
    opts: &SnapCompareOptions,
    context: &str,
) {
    let diffs = diff_snapshots(before, after, opts);
    assert!(
        !diffs.is_empty(),
        "SNAP-NE assertion failed ({context}): expected difference, got equal snapshots"
    );
}
