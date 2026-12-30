//! `redb 5.0` implementation of [`GitStore`] (`RB-04`, `RB-04b`).
//!
//! Stores all 7 core repository tables (`reference`, `reflog`, `object_index`,
//! `object_obliteration`, `notes`, `revision_ordinal`, `revision_ordinal_meta`),
//! same-transaction secondary indexes (`reflog_by_ref`, `object_by_pack`,
//! `revision_ordinal_by_oid`), and atomic bridge operation bindings
//! (`agent_bridge_publication`) inside `git.redb` using the versioned
//! `[schema_ver: u16_le][postcard]` envelope (`crate::storage::codec`).
//!
//! Every read and write transaction validates `META_SCHEMA` (`Repository` role,
//! format version, and `u32::MAX` handle migration tombstone fence) as step 1
//! (`ADR-RB-03` #3). Read-only handles open via [`open_redb_read_only`] (`16 MiB`
//! cache, `MultiWriter`, zero write upgrades).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use git_internal::hash::{HashKind, ObjectHash};
use redb::{
    Database, ReadOnlyDatabase, ReadTransaction, ReadableTable, TableDefinition, TableHandle,
    WriteTransaction,
};
use serde::{Deserialize, Serialize};

use crate::{
    internal::db::schema::DatabaseRole,
    storage::{
        backend::StorageBackendKind,
        codec::{decode_versioned, encode_versioned},
        error::{StorageBackendError, StorageResult},
        git_store::{
            BatchRefState, BridgePublicationPhase, BridgePublicationRecord, FencedCommitOutcome,
            FencedCommitRequest, FencedExpectedHeadRef, FencedExpectedParent, GitStore,
            MAX_BATCH_SYMREF_DEPTH, NoteBatchOutcome, NoteCasOp, NoteRecord, NoteWriteOutcome,
            ObjectHashKind, ObjectIndexRecord, ObjectObliterationRecord, ObliterationRequest,
            ObliterationState, REFLOG_HEAD_REF_NAME, RefBatchCasOutcome, RefCasBatchOp,
            RefCasOutcome, RefKey, RefRecord, RefTarget, ReflogEntry, ReflogWrite,
            RenameBranchOutcome, RenameBranchRequest, RevisionOrdinalAppendOutcome,
            RevisionOrdinalMeta, UpdateRefBatchCommand, UpdateRefBatchOp, UpdateRefBatchOutcome,
            UpdateRefBatchRejection, UpdateRefBatchRequest, UpdateRefBatchTarget,
            UpdateRefCommandOutcome, UpdateRefExpected, UpdateRefNoteOp, UpdateRefNotesSync,
            UpdateRefSymrefExpected, head_symbolic_display_target, head_symbolic_stored_target,
            is_valid_bridge_operation_id, metadata_flag_truthy_fail_closed,
            missing_local_head_detail, obliteration_fenced_read_error,
            obliteration_fenced_write_error, remote_head_symbolic_display_target,
            remote_head_symbolic_stored_target, should_promote_object_index_type,
            update_ref_check_canonical_aliases, update_ref_check_cas,
            update_ref_check_symref_expected, update_ref_check_verify,
            update_ref_target_from_full_ref, validate_bridge_publication_binding,
            validate_fenced_commit_request, validate_hex_oid, validate_non_empty_identifier,
            validate_note_cas_op, validate_notes_ref, validate_object_index_record,
            validate_obliteration_request, validate_oid_for_hash_kind, validate_ref_key,
            validate_ref_target, validate_reflog_writes_for_key, validate_revision_ordinal_append,
            validate_revision_ordinal_entries, validate_stored_head_oid,
            validate_update_ref_batch_commands, validate_update_ref_notes_sync,
            validate_worktree_filter,
        },
        manifest::fsync_dir,
        meta::{begin_checked_read, begin_checked_write_blocking, init_meta_schema},
        opener::{
            RedbRepairContext, begin_write_bounded_blocking, create_redb_writable,
            open_redb_read_only, open_redb_writable,
        },
        redb::{
            config_store::{
                delete_metadata_target_in_wtx, read_config_value_in_wtx, read_metadata_in_rtx,
                read_metadata_in_wtx,
            },
            map_redb_commit_err, map_redb_storage_err, map_redb_table_err,
        },
    },
};

/// Current postcard codec version for `reference` table values.
pub const GIT_REF_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `reflog` table values.
pub const GIT_REFLOG_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for secondary index markers.
pub const GIT_REFLOG_INDEX_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `agent_bridge_publication` rows.
pub const GIT_BRIDGE_PUB_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for monotonic sequence counters.
pub const GIT_SEQ_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `object_index` rows.
pub const GIT_OBJECT_INDEX_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `object_by_pack` secondary index markers.
pub const GIT_OBJECT_BY_PACK_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `object_obliteration` rows.
pub const GIT_OBJECT_OBLITERATION_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `notes` rows.
pub const GIT_NOTES_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `revision_ordinal` rows.
pub const GIT_REVISION_ORDINAL_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `revision_ordinal_by_oid` secondary index rows.
pub const GIT_REVISION_ORDINAL_BY_OID_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `revision_ordinal_meta` rows.
pub const GIT_REVISION_ORDINAL_META_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for cross-store `meta_generation` ledger (`RB-06b`).
pub const GIT_META_GENERATION_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `symbolic_reference` rows (`SY-01`/`SY-02`).
pub const GIT_SYMBOLIC_REF_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `pseudo_reference` rows (`RBT-02`).
pub const GIT_PSEUDO_REF_CODEC_VERSION: u16 = 1;
/// Current postcard codec version for `generic_reference` rows (`RBT-02`).
pub const GIT_GENERIC_REF_CODEC_VERSION: u16 = 1;

/// Default bounded write-lock timeout for [`RedbGitStore`] (`30s`).
pub const DEFAULT_GIT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

const REFERENCE_TABLE_NAME: &str = "reference";
const REFLOG_TABLE_NAME: &str = "reflog";
const REFLOG_BY_REF_INDEX_NAME: &str = "reflog_by_ref";
const BRIDGE_PUBLICATION_TABLE_NAME: &str = "agent_bridge_publication";
const GIT_SEQ_TABLE_NAME: &str = "git_sequences";
const OBJECT_INDEX_TABLE_NAME: &str = "object_index";
const OBJECT_BY_PACK_INDEX_NAME: &str = "object_by_pack";
const OBJECT_OBLITERATION_TABLE_NAME: &str = "object_obliteration";
const NOTES_TABLE_NAME: &str = "notes";
const REVISION_ORDINAL_TABLE_NAME: &str = "revision_ordinal";
const REVISION_ORDINAL_BY_OID_INDEX_NAME: &str = "revision_ordinal_by_oid";
const REVISION_ORDINAL_META_TABLE_NAME: &str = "revision_ordinal_meta";
const META_GENERATION_TABLE_NAME: &str = "meta_generation";
const META_CROSS_STORE_INTENT_TABLE_NAME: &str = "meta_cross_store_intent";
const SYMBOLIC_REFERENCE_TABLE_NAME: &str = "symbolic_reference";
const PSEUDO_REFERENCE_TABLE_NAME: &str = "pseudo_reference";
const GENERIC_REFERENCE_TABLE_NAME: &str = "generic_reference";

const SEQ_KEY_REFLOG: &str = "reflog";
const SEQ_KEY_REF_GEN_PREFIX: &str = "ref_gen\0";
const META_GENERATION_SINGLETON_KEY: &str = "singleton";

const REF_TAG_LOCAL_HEAD_MAIN: u8 = 0;
const REF_TAG_LOCAL_HEAD_LINKED: u8 = 1;
const REF_TAG_REMOTE_HEAD: u8 = 2;
const REF_TAG_LOCAL_BRANCH: u8 = 3;
const REF_TAG_REMOTE_BRANCH: u8 = 4;
const REF_TAG_TAG: u8 = 5;

/// Primary table for Git references (`(kind_tag, scope_or_remote, name) -> versioned RefTarget`).
pub const REFERENCE_TABLE: TableDefinition<'static, (u8, &str, &str), &[u8]> =
    TableDefinition::new(REFERENCE_TABLE_NAME);

/// Primary table for monotonic reflog entries (`id -> versioned ReflogStoredRow`).
pub const REFLOG_TABLE: TableDefinition<'static, u64, &[u8]> =
    TableDefinition::new(REFLOG_TABLE_NAME);

/// Same-transaction secondary index for reflog queries by `(ref_name, worktree_scope, id)`.
///
/// `worktree_scope` is `""` for main worktree / shared branch reflogs and the
/// non-empty `worktree_id` string for linked-worktree `HEAD` reflogs.
pub const REFLOG_BY_REF_INDEX: TableDefinition<'static, (&str, &str, u64), &[u8]> =
    TableDefinition::new(REFLOG_BY_REF_INDEX_NAME);

/// Primary table for atomic operation-to-commit bridge publication bindings
/// (`operation_id -> versioned BridgePublicationStoredRow`).
pub const BRIDGE_PUBLICATION_TABLE: TableDefinition<'static, &str, &[u8]> =
    TableDefinition::new(BRIDGE_PUBLICATION_TABLE_NAME);

/// Monotonic sequence counters for `git.redb` tables (`name -> versioned GitSequenceValue`).
pub const GIT_SEQ_TABLE: TableDefinition<'static, &str, &[u8]> =
    TableDefinition::new(GIT_SEQ_TABLE_NAME);

/// Primary table for `object_index` (`(repo_id, o_id) -> versioned ObjectIndexStoredRow`).
pub const OBJECT_INDEX_TABLE: TableDefinition<'static, (&str, &str), &[u8]> =
    TableDefinition::new(OBJECT_INDEX_TABLE_NAME);

/// Same-transaction secondary index `OBJECT_BY_PACK` keyed by `(pack_id, repo_id, o_id)` (`RB-04b`).
pub const OBJECT_BY_PACK_TABLE: TableDefinition<'static, (&str, &str, &str), &[u8]> =
    TableDefinition::new(OBJECT_BY_PACK_INDEX_NAME);

/// Primary table for permanent compliance tombstones
/// (`(oid, hash_kind) -> versioned ObjectObliterationStoredRow`).
pub const OBJECT_OBLITERATION_TABLE: TableDefinition<'static, (&str, &str), &[u8]> =
    TableDefinition::new(OBJECT_OBLITERATION_TABLE_NAME);

/// Primary table for `notes` (`(notes_ref, object) -> versioned NoteStoredRow`).
pub const NOTES_TABLE: TableDefinition<'static, (&str, &str), &[u8]> =
    TableDefinition::new(NOTES_TABLE_NAME);

/// Primary table for `revision_ordinal` (`(ref_name, ordinal) -> versioned RevisionOrdinalStoredRow`).
pub const REVISION_ORDINAL_TABLE: TableDefinition<'static, (&str, i64), &[u8]> =
    TableDefinition::new(REVISION_ORDINAL_TABLE_NAME);

/// Same-transaction reverse index for `revision_ordinal` (`(ref_name, oid) -> versioned ordinal`).
pub const REVISION_ORDINAL_BY_OID_TABLE: TableDefinition<'static, (&str, &str), &[u8]> =
    TableDefinition::new(REVISION_ORDINAL_BY_OID_INDEX_NAME);

/// Primary table for `revision_ordinal_meta` (`ref_name -> versioned RevisionOrdinalMetaStoredRow`).
pub const REVISION_ORDINAL_META_TABLE: TableDefinition<'static, &str, &[u8]> =
    TableDefinition::new(REVISION_ORDINAL_META_TABLE_NAME);

/// Cross-store monotonic generation ledger (`ADR-RB-06`, `RB-06b`).
///
/// Created lazily inside the first cross-store write transaction so freshly
/// created `git.redb` files keep exact 61-table repository manifest parity and
/// pre-`RB-06b` stores open read-only with generation `0`.
pub const META_GENERATION_TABLE: TableDefinition<'static, &str, &[u8]> =
    TableDefinition::new(META_GENERATION_TABLE_NAME);

/// Cross-store durable intent outbox keyed by monotonic `generation: u64`
/// (`ADR-RB-06`, `RB-06b`).
pub const META_CROSS_STORE_INTENT_TABLE: TableDefinition<'static, u64, &[u8]> =
    TableDefinition::new(META_CROSS_STORE_INTENT_TABLE_NAME);

/// Generic symbolic references (`(name, worktree_scope) -> versioned SymbolicRefStoredRow`,
/// Issue #556 / SY-01..SY-05).
///
/// Created lazily on first symbolic reference write so freshly created
/// `git.redb` files keep exact 61-table repository manifest parity and stores
/// without generic symbolic refs open cleanly with zero table creation.
pub const SYMBOLIC_REFERENCE_TABLE: TableDefinition<'static, (&str, &str), &[u8]> =
    TableDefinition::new(SYMBOLIC_REFERENCE_TABLE_NAME);

/// Worktree-scoped writable pseudo-references (`(name, worktree_scope) -> versioned
/// PseudoRefStoredRow`, Issue #541 / RBT-02).
///
/// Created lazily on first pseudo-reference write so freshly created `git.redb`
/// files keep exact 61-table repository manifest parity.
pub const PSEUDO_REFERENCE_TABLE: TableDefinition<'static, (&str, &str), &[u8]> =
    TableDefinition::new(PSEUDO_REFERENCE_TABLE_NAME);

/// Generic `refs/*` references outside `refs/heads/*`, `refs/remotes/*`, and `refs/tags/*`
/// (`name -> versioned GenericRefStoredRow`, Issue #541 / RBT-02).
///
/// Stored in its own lazy table so generic refs like `refs/foo` never collide with
/// local branches literally named `refs/foo` (`refs/heads/refs/foo`) in `REFERENCE_TABLE`,
/// while keeping exact 61-table repository manifest parity on freshly created stores.
pub const GENERIC_REFERENCE_TABLE: TableDefinition<'static, &str, &[u8]> =
    TableDefinition::new(GENERIC_REFERENCE_TABLE_NAME);

/// Outcome of an atomic symbolic mutation on `refs/remotes/<remote>/HEAD` (`SY-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedbRemoteHeadSymbolicOutcome {
    /// Symbolic remote HEAD row was created, updated, or deleted.
    Applied,
    /// Existing row is a direct (detached OID) remote HEAD and was left untouched.
    BlockedByDirect,
    /// No remote HEAD row existed.
    NotFound,
}

/// Result of resolving a symbolic ref inside one Redb `ReadTransaction` snapshot (`SY-07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedbResolvedSymbolicRef {
    pub immediate_target: String,
    pub final_target: String,
    pub hops: usize,
    pub target_is_direct: bool,
}

/// Typed resolution failure from [`RedbGitStore::resolve_symbolic_ref_snapshot`] (`SY-07`).
#[derive(Debug)]
pub enum RedbSymbolicResolveError {
    NotSymbolic { name: String },
    Cycle { start: String, repeated: String },
    MaxDepthExceeded { start: String, max_depth: usize },
    DetachedHeadTarget { start: String, target: String },
    Corrupt(String),
    Storage(StorageBackendError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SymbolicRefStoredRow {
    target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PseudoRefStoredRow {
    target_oid: String,
}

fn decode_pseudo_ref_row(bytes: &[u8]) -> StorageResult<PseudoRefStoredRow> {
    decode_versioned(bytes, GIT_PSEUDO_REF_CODEC_VERSION)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GenericRefStoredRow {
    target_oid: String,
}

fn decode_generic_ref_row(bytes: &[u8]) -> StorageResult<GenericRefStoredRow> {
    decode_versioned(bytes, GIT_GENERIC_REF_CODEC_VERSION)
}

static GIT_STORE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct GitMetaGenerationValue {
    cross_store_gen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RefTargetStored {
    target: RefTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReflogStoredRow {
    ref_name: String,
    old_oid: String,
    new_oid: String,
    timestamp: i64,
    committer_name: String,
    committer_email: String,
    action: String,
    message: String,
    worktree_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ReflogIndexMarker;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BridgePublicationStoredRow {
    commit_oid: String,
    phase: BridgePublicationPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct GitSequenceValue {
    last_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ObjectIndexStoredRow {
    o_type: String,
    o_size: i64,
    created_at: i64,
    is_synced: bool,
    pack_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ObjectByPackMarker;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ObjectObliterationStoredRow {
    state: ObliterationState,
    reason: Option<String>,
    actor: Option<String>,
    approval_source: Option<String>,
    requested_at: String,
    tombstone_written_at: String,
    payload_deleted_at: Option<String>,
    updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NoteStoredRow {
    blob: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RevisionOrdinalStoredRow {
    oid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct RevisionOrdinalByOidStoredRow {
    ordinal: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RevisionOrdinalMetaStoredRow {
    tip_oid: String,
    replace_sig: String,
    max_ordinal: i64,
    built_at: String,
}

fn encode_ref_key(key: &RefKey) -> (u8, &str, &str) {
    match key {
        RefKey::LocalHead { worktree_id: None } => (REF_TAG_LOCAL_HEAD_MAIN, "", ""),
        RefKey::LocalHead {
            worktree_id: Some(wt),
        } => (REF_TAG_LOCAL_HEAD_LINKED, wt.as_str(), ""),
        RefKey::RemoteHead { remote } => (REF_TAG_REMOTE_HEAD, remote.as_str(), ""),
        RefKey::LocalBranch { name } => (REF_TAG_LOCAL_BRANCH, "", name.as_str()),
        RefKey::RemoteBranch { remote, name } => {
            (REF_TAG_REMOTE_BRANCH, remote.as_str(), name.as_str())
        }
        RefKey::Tag { name } => (REF_TAG_TAG, "", name.as_str()),
    }
}

fn decode_ref_key(raw: (u8, &str, &str)) -> StorageResult<RefKey> {
    let (tag, p1, p2) = raw;
    match tag {
        REF_TAG_LOCAL_HEAD_MAIN => Ok(RefKey::LocalHead { worktree_id: None }),
        REF_TAG_LOCAL_HEAD_LINKED => {
            if p1.is_empty() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt redb linked LocalHead key with empty worktree_id".to_string(),
                });
            }
            Ok(RefKey::LocalHead {
                worktree_id: Some(p1.to_string()),
            })
        }
        REF_TAG_REMOTE_HEAD => {
            if p1.is_empty() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt redb RemoteHead key with empty remote".to_string(),
                });
            }
            Ok(RefKey::RemoteHead {
                remote: p1.to_string(),
            })
        }
        REF_TAG_LOCAL_BRANCH => {
            if p2.is_empty() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt redb LocalBranch key with empty name".to_string(),
                });
            }
            Ok(RefKey::LocalBranch {
                name: p2.to_string(),
            })
        }
        REF_TAG_REMOTE_BRANCH => {
            if p1.is_empty() || p2.is_empty() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt redb RemoteBranch key with empty remote or name".to_string(),
                });
            }
            Ok(RefKey::RemoteBranch {
                remote: p1.to_string(),
                name: p2.to_string(),
            })
        }
        REF_TAG_TAG => {
            if p2.is_empty() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt redb Tag key with empty name".to_string(),
                });
            }
            Ok(RefKey::Tag {
                name: p2.to_string(),
            })
        }
        _ => Err(StorageBackendError::BackendInternal {
            detail: format!("corrupt redb reference key tag {tag}"),
        }),
    }
}

fn decode_ref_target(bytes: &[u8]) -> StorageResult<RefTarget> {
    let row: RefTargetStored = decode_versioned(bytes, GIT_REF_CODEC_VERSION)?;
    Ok(row.target)
}

fn decode_reflog_row(id: u64, bytes: &[u8]) -> StorageResult<ReflogEntry> {
    let row: ReflogStoredRow = decode_versioned(bytes, GIT_REFLOG_CODEC_VERSION)?;
    let id_i64 = i64::try_from(id).map_err(|_| StorageBackendError::BackendInternal {
        detail: "reflog sequence id exceeded i64::MAX".to_string(),
    })?;
    Ok(ReflogEntry {
        id: id_i64,
        ref_name: row.ref_name,
        old_oid: row.old_oid,
        new_oid: row.new_oid,
        timestamp: row.timestamp,
        committer_name: row.committer_name,
        committer_email: row.committer_email,
        action: row.action,
        message: row.message,
        worktree_id: row.worktree_id,
    })
}

fn decode_bridge_pub_row(
    operation_id: String,
    bytes: &[u8],
) -> StorageResult<BridgePublicationRecord> {
    let row: BridgePublicationStoredRow = decode_versioned(bytes, GIT_BRIDGE_PUB_CODEC_VERSION)?;
    Ok(BridgePublicationRecord {
        operation_id,
        commit_oid: row.commit_oid,
        phase: row.phase,
    })
}

fn decode_seq_value(bytes: &[u8]) -> StorageResult<u64> {
    let seq: GitSequenceValue = decode_versioned(bytes, GIT_SEQ_CODEC_VERSION)?;
    Ok(seq.last_id)
}

fn decode_object_index_row(bytes: &[u8]) -> StorageResult<ObjectIndexStoredRow> {
    decode_versioned(bytes, GIT_OBJECT_INDEX_CODEC_VERSION)
}

fn object_index_record_from_stored(
    repo_id: String,
    o_id: String,
    row: ObjectIndexStoredRow,
) -> ObjectIndexRecord {
    ObjectIndexRecord {
        repo_id,
        o_id,
        o_type: row.o_type,
        o_size: row.o_size,
        created_at: row.created_at,
        is_synced: row.is_synced,
    }
}

fn decode_obliteration_row(
    oid: String,
    hash_kind_str: &str,
    bytes: &[u8],
) -> StorageResult<ObjectObliterationRecord> {
    let row: ObjectObliterationStoredRow =
        decode_versioned(bytes, GIT_OBJECT_OBLITERATION_CODEC_VERSION)?;
    Ok(ObjectObliterationRecord {
        oid,
        hash_kind: ObjectHashKind::parse(hash_kind_str)?,
        state: row.state,
        reason: row.reason,
        actor: row.actor,
        approval_source: row.approval_source,
        requested_at: row.requested_at,
        tombstone_written_at: row.tombstone_written_at,
        payload_deleted_at: row.payload_deleted_at,
        updated_at: row.updated_at,
    })
}

fn decode_note_row(bytes: &[u8]) -> StorageResult<String> {
    let row: NoteStoredRow = decode_versioned(bytes, GIT_NOTES_CODEC_VERSION)?;
    Ok(row.blob)
}

fn decode_revision_ordinal_row(bytes: &[u8]) -> StorageResult<String> {
    let row: RevisionOrdinalStoredRow =
        decode_versioned(bytes, GIT_REVISION_ORDINAL_CODEC_VERSION)?;
    Ok(row.oid)
}

fn decode_revision_ordinal_by_oid(bytes: &[u8]) -> StorageResult<i64> {
    let row: RevisionOrdinalByOidStoredRow =
        decode_versioned(bytes, GIT_REVISION_ORDINAL_BY_OID_CODEC_VERSION)?;
    Ok(row.ordinal)
}

fn decode_revision_ordinal_meta(
    ref_name: String,
    bytes: &[u8],
) -> StorageResult<RevisionOrdinalMeta> {
    let row: RevisionOrdinalMetaStoredRow =
        decode_versioned(bytes, GIT_REVISION_ORDINAL_META_CODEC_VERSION)?;
    Ok(RevisionOrdinalMeta {
        ref_name,
        tip_oid: row.tip_oid,
        replace_sig: row.replace_sig,
        max_ordinal: row.max_ordinal,
        built_at: row.built_at,
    })
}

fn lookup_obliteration_in_table<T: ReadableTable<(&'static str, &'static str), &'static [u8]>>(
    table: &T,
    oid: &str,
) -> StorageResult<Option<ObjectObliterationRecord>> {
    let mut range = table
        .range((oid, "")..)
        .map_err(|err| map_redb_storage_err(err, "range scan object_obliteration by oid"))?;
    if let Some(entry) = range.next() {
        let (k, v) =
            entry.map_err(|err| map_redb_storage_err(err, "read object_obliteration entry"))?;
        let (found_oid, found_kind) = k.value();
        if found_oid == oid {
            return decode_obliteration_row(found_oid.to_string(), found_kind, v.value()).map(Some);
        }
    }
    Ok(None)
}

fn initialize_rb04b_git_tables(wtx: &WriteTransaction) -> StorageResult<()> {
    let _ = wtx
        .open_table(OBJECT_INDEX_TABLE)
        .map_err(|err| map_redb_table_err(err, "init object_index table"))?;
    let _ = wtx
        .open_table(OBJECT_BY_PACK_TABLE)
        .map_err(|err| map_redb_table_err(err, "init object_by_pack index"))?;
    let _ = wtx
        .open_table(OBJECT_OBLITERATION_TABLE)
        .map_err(|err| map_redb_table_err(err, "init object_obliteration table"))?;
    let _ = wtx
        .open_table(NOTES_TABLE)
        .map_err(|err| map_redb_table_err(err, "init notes table"))?;
    let _ = wtx
        .open_table(REVISION_ORDINAL_TABLE)
        .map_err(|err| map_redb_table_err(err, "init revision_ordinal table"))?;
    let _ = wtx
        .open_table(REVISION_ORDINAL_BY_OID_TABLE)
        .map_err(|err| map_redb_table_err(err, "init revision_ordinal_by_oid index"))?;
    let _ = wtx
        .open_table(REVISION_ORDINAL_META_TABLE)
        .map_err(|err| map_redb_table_err(err, "init revision_ordinal_meta table"))?;
    Ok(())
}

pub(crate) fn initialize_core_git_tables(wtx: &WriteTransaction) -> StorageResult<()> {
    let _ = wtx
        .open_table(REFERENCE_TABLE)
        .map_err(|err| map_redb_table_err(err, "init reference table"))?;
    let _ = wtx
        .open_table(REFLOG_TABLE)
        .map_err(|err| map_redb_table_err(err, "init reflog table"))?;
    let _ = wtx
        .open_table(REFLOG_BY_REF_INDEX)
        .map_err(|err| map_redb_table_err(err, "init reflog_by_ref index"))?;
    let _ = wtx
        .open_table(BRIDGE_PUBLICATION_TABLE)
        .map_err(|err| map_redb_table_err(err, "init agent_bridge_publication table"))?;
    let mut seq = wtx
        .open_table(GIT_SEQ_TABLE)
        .map_err(|err| map_redb_table_err(err, "init git_sequences table"))?;
    let zero = encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id: 0 })?;
    seq.insert(SEQ_KEY_REFLOG, zero.as_slice())
        .map_err(|err| map_redb_storage_err(err, "seed reflog sequence"))?;
    drop(seq);
    initialize_rb04b_git_tables(wtx)
}

fn required_base_table_names() -> [&'static str; 5] {
    [
        REFERENCE_TABLE_NAME,
        REFLOG_TABLE_NAME,
        REFLOG_BY_REF_INDEX_NAME,
        BRIDGE_PUBLICATION_TABLE_NAME,
        GIT_SEQ_TABLE_NAME,
    ]
}

fn rb04b_extended_table_names() -> [&'static str; 7] {
    [
        OBJECT_INDEX_TABLE_NAME,
        OBJECT_BY_PACK_INDEX_NAME,
        OBJECT_OBLITERATION_TABLE_NAME,
        NOTES_TABLE_NAME,
        REVISION_ORDINAL_TABLE_NAME,
        REVISION_ORDINAL_BY_OID_INDEX_NAME,
        REVISION_ORDINAL_META_TABLE_NAME,
    ]
}

/// Inspect existing table names against the RB-04 (5 base tables) and RB-04b
/// (+7 extended tables) schema generations.
///
/// Returns `Ok(true)` if all 12 tables exist, `Ok(false)` if this is a clean
/// legacy RB-04 store with only the 5 base tables, or `Err` if any required
/// base table is missing or only a corrupt partial subset of RB-04b tables exists.
fn classify_table_layout(existing: &[String]) -> StorageResult<bool> {
    for required in required_base_table_names() {
        if !existing.iter().any(|name| name == required) {
            return Err(StorageBackendError::BackendInternal {
                detail: format!("redb git store is missing required table `{required}`"),
            });
        }
    }
    let extended = rb04b_extended_table_names();
    let present_extended = extended
        .iter()
        .filter(|name| existing.iter().any(|e| e == *name))
        .count();
    if present_extended == extended.len() {
        Ok(true)
    } else if present_extended == 0 {
        Ok(false)
    } else {
        let missing = extended
            .iter()
            .find(|name| !existing.iter().any(|e| e == *name))
            .copied()
            .unwrap_or("unknown");
        Err(StorageBackendError::BackendInternal {
            detail: format!(
                "redb git store has incomplete RB-04b schema; missing table `{missing}`"
            ),
        })
    }
}

fn verify_required_tables_read(rtx: &ReadTransaction) -> StorageResult<bool> {
    let existing: Vec<String> = rtx
        .list_tables()
        .map_err(|err| map_redb_storage_err(err, "list redb git store tables"))?
        .map(|handle| handle.name().to_string())
        .collect();
    let extended = classify_table_layout(&existing)?;
    let seq = rtx
        .open_table(GIT_SEQ_TABLE)
        .map_err(|e| map_redb_table_err(e, "verify v1 git sequences"))?;
    verify_v1(&seq, &existing)?;
    Ok(extended)
}

fn verify_v1(
    seq: &impl ReadableTable<&'static str, &'static [u8]>,
    existing: &[String],
) -> StorageResult<()> {
    if existing
        .iter()
        .any(|name| name == NAMESPACE_TABLE.name() || name == NAMESPACE_BY_ID.name())
        || sequence_value(seq, BASE)?.is_some()
        || sequence_value(seq, WATERMARK)?.is_some()
    {
        return Err(invalid_namespace_state());
    }
    Ok(())
}

fn begin_git_write(db: &Database, timeout: Duration) -> StorageResult<WriteTransaction> {
    let tx = begin_checked_write_blocking(db, DatabaseRole::Repository, timeout)?;
    verify_required_tables_write(&tx)?;
    Ok(tx)
}

fn verify_required_tables_write(wtx: &WriteTransaction) -> StorageResult<()> {
    let existing: Vec<String> = wtx
        .list_tables()
        .map_err(|err| map_redb_storage_err(err, "list redb git store tables for write"))?
        .map(|handle| handle.name().to_string())
        .collect();
    if !classify_table_layout(&existing)? {
        return Err(StorageBackendError::BackendInternal {
            detail: "redb git store requires RB-04b schema upgrade before write".to_string(),
        });
    }
    let seq = wtx
        .open_table(GIT_SEQ_TABLE)
        .map_err(|e| map_redb_table_err(e, "verify v1 git sequences"))?;
    verify_v1(&seq, &existing)?;
    Ok(())
}

fn upgrade_rb04_tables_if_needed(db: &Database, timeout: Duration) -> StorageResult<()> {
    let rtx = begin_checked_read(db, DatabaseRole::Repository)?;
    let has_extended = verify_required_tables_read(&rtx)?;
    drop(rtx);
    if has_extended {
        return Ok(());
    }
    let wtx = begin_checked_write_blocking(db, DatabaseRole::Repository, timeout)?;
    let existing: Vec<String> = wtx
        .list_tables()
        .map_err(|err| map_redb_storage_err(err, "list redb git store tables for upgrade"))?
        .map(|handle| handle.name().to_string())
        .collect();
    if !classify_table_layout(&existing)? {
        initialize_rb04b_git_tables(&wtx)?;
        wtx.commit()
            .map_err(|err| map_redb_commit_err(err, "commit RB-04b redb git schema upgrade"))?;
    }
    Ok(())
}

fn open_optional_read_table<K: redb::Key + 'static, V: redb::Value + 'static>(
    rtx: &ReadTransaction,
    definition: TableDefinition<'_, K, V>,
    context: &'static str,
) -> StorageResult<Option<redb::ReadOnlyTable<K, V>>> {
    match rtx.open_table(definition) {
        Ok(table) => Ok(Some(table)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(err) => Err(map_redb_table_err(err, context)),
    }
}

fn next_reflog_id(wtx: &WriteTransaction) -> StorageResult<u64> {
    let mut seq_table = wtx
        .open_table(GIT_SEQ_TABLE)
        .map_err(|err| map_redb_table_err(err, "open git_sequences table"))?;
    let current = seq_table
        .get(SEQ_KEY_REFLOG)
        .map_err(|err| map_redb_storage_err(err, "read reflog sequence"))?
        .ok_or_else(|| StorageBackendError::BackendInternal {
            detail: "redb git store is missing reflog sequence counter".to_string(),
        })?;
    let prev = decode_seq_value(current.value())?;
    drop(current);
    let next = prev
        .checked_add(1)
        .ok_or_else(|| StorageBackendError::BackendInternal {
            detail: "reflog sequence counter overflow".to_string(),
        })?;
    // Every writer shares this counter, but public readers identify rows by i64.
    i64::try_from(next).map_err(|_| StorageBackendError::BackendInternal {
        detail: "reflog id exceeds i64 capacity; preserve the repository and use a compatible Libra version".to_string(),
    })?;
    let encoded = encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id: next })?;
    seq_table
        .insert(SEQ_KEY_REFLOG, encoded.as_slice())
        .map_err(|err| map_redb_storage_err(err, "advance reflog sequence"))?;
    Ok(next)
}

fn encode_ref_gen_seq_key(key: &RefKey) -> String {
    let (tag, p1, p2) = encode_ref_key(key);
    format!("{SEQ_KEY_REF_GEN_PREFIX}{tag}\0{p1}\0{p2}")
}

const BASE: &str = "ref_gen_base";
const WATERMARK: &str = "namespace_seq";
const NAMESPACE_BY_ID: TableDefinition<(&str, i64), &[u8]> =
    TableDefinition::new("namespace_by_id");
const NAMESPACE_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("namespace_reference");

fn invalid_namespace_state() -> StorageBackendError {
    StorageBackendError::BackendInternal {
        detail: "Invalid repository namespace or generation state. Preserve the repository and verify the migration snapshot.".into(),
    }
}

fn sequence_value(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> StorageResult<Option<u64>> {
    table
        .get(key)
        .map_err(|e| map_redb_storage_err(e, "read git sequence"))?
        .map(|v| decode_seq_value(v.value()))
        .transpose()
}

fn read_ref_gen_in_wtx(wtx: &WriteTransaction, key: &RefKey) -> StorageResult<u64> {
    use crate::storage::meta;
    let record = meta::ledger_in_write_tx(wtx, DatabaseRole::Repository)?;
    let v2 = record.repository_version() == Some(meta::RepositoryMetaVersion::V2);
    if !v2
        || !cfg!(all(test, feature = "test-bridge-hooks"))
        || std::env::var("LIBRA_TEST").as_deref() != Ok("1")
    {
        meta::validate_meta_schema(&record, DatabaseRole::Repository)?;
    }
    let seq = wtx
        .open_table(GIT_SEQ_TABLE)
        .map_err(|e| map_redb_table_err(e, "read git sequences"))?;
    let base = match (v2, sequence_value(&seq, BASE)?) {
        (false, None) => 0,
        (true, Some(base)) => base,
        _ => return Err(invalid_namespace_state()),
    };
    match sequence_value(&seq, &encode_ref_gen_seq_key(key))? {
        None => Ok(base),
        Some(value) if value > base => Ok(value),
        _ => Err(invalid_namespace_state()),
    }
}

fn bump_ref_gen_in_wtx(wtx: &WriteTransaction, key: &RefKey) -> StorageResult<u64> {
    let prev = read_ref_gen_in_wtx(wtx, key)?;
    let mut seq_table = wtx
        .open_table(GIT_SEQ_TABLE)
        .map_err(|err| map_redb_table_err(err, "open git_sequences table for ref_gen bump"))?;
    let seq_key = encode_ref_gen_seq_key(key);
    let next = prev
        .checked_add(1)
        .ok_or_else(|| StorageBackendError::BackendInternal {
            detail: "per-ref generation counter overflow".to_string(),
        })?;
    let encoded = encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id: next })?;
    seq_table
        .insert(seq_key.as_str(), encoded.as_slice())
        .map_err(|err| map_redb_storage_err(err, "advance per-ref generation counter"))?;
    Ok(next)
}

fn read_scoped_head_opt_in_ref_table<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &T,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<Option<RefTarget>, UpdateRefBatchRejection>> {
    let head_key = RefKey::LocalHead {
        worktree_id: worktree_id.map(str::to_string),
    };
    let Some(guard) = ref_table
        .get(encode_ref_key(&head_key))
        .map_err(|err| map_redb_storage_err(err, "read scoped HEAD in batch"))?
    else {
        return Ok(Ok(None));
    };
    let target = decode_ref_target(guard.value())?;
    match target {
        RefTarget::Symbolic(name) => {
            if name.trim().is_empty() {
                return Ok(Err(UpdateRefBatchRejection::Storage(
                    "corrupt reference 'HEAD': symbolic HEAD branch name is empty".to_string(),
                )));
            }
            Ok(Ok(Some(RefTarget::Symbolic(name))))
        }
        RefTarget::Direct(oid) => {
            if let Err(rej) = validate_stored_head_oid(
                &oid,
                hash_kind,
                REFLOG_HEAD_REF_NAME,
                "detached HEAD commit hash",
            ) {
                return Ok(Err(rej));
            }
            Ok(Ok(Some(RefTarget::Direct(oid))))
        }
    }
}

fn read_scoped_head_in_ref_table<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &T,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<RefTarget, UpdateRefBatchRejection>> {
    match read_scoped_head_opt_in_ref_table(ref_table, worktree_id, hash_kind)? {
        Ok(Some(head)) => Ok(Ok(head)),
        Ok(None) => Ok(Err(UpdateRefBatchRejection::Storage(
            missing_local_head_detail(worktree_id),
        ))),
        Err(rej) => Ok(Err(rej)),
    }
}

fn find_checked_out_elsewhere_in_ref_table<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &T,
    branch_name: &str,
    own_worktree_id: Option<&str>,
) -> StorageResult<Option<String>> {
    let range = ref_table
        .range((REF_TAG_LOCAL_HEAD_MAIN, "", "")..(REF_TAG_REMOTE_HEAD, "", ""))
        .map_err(|err| map_redb_storage_err(err, "scan local HEAD rows for worktree guard"))?;
    for entry in range {
        let (k, v) = entry
            .map_err(|err| map_redb_storage_err(err, "read local HEAD row for worktree guard"))?;
        let head_key = decode_ref_key(k.value())?;
        if head_key.worktree_id() == own_worktree_id {
            continue;
        }
        let target = decode_ref_target(v.value())?;
        if matches!(target, RefTarget::Symbolic(ref b) if b == branch_name) {
            return Ok(Some(head_key.worktree_id().unwrap_or("(main)").to_string()));
        }
    }
    Ok(None)
}

fn check_branch_policy_in_rtx(
    rtx: &ReadTransaction,
    branch_name: &str,
) -> Result<(), UpdateRefBatchRejection> {
    let protected = read_metadata_in_rtx(rtx, "branch", branch_name, "protect")
        .map_err(|err| UpdateRefBatchRejection::Storage(err.to_string()))?
        .is_some_and(|entry| metadata_flag_truthy_fail_closed(&entry.value));
    if protected {
        return Err(UpdateRefBatchRejection::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "protected".to_string(),
        });
    }
    let archived = read_metadata_in_rtx(rtx, "branch", branch_name, "archive")
        .map_err(|err| UpdateRefBatchRejection::Storage(err.to_string()))?
        .is_some_and(|entry| metadata_flag_truthy_fail_closed(&entry.value));
    if archived {
        return Err(UpdateRefBatchRejection::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "archived".to_string(),
        });
    }
    Ok(())
}

fn check_branch_policy_in_wtx(
    wtx: &WriteTransaction,
    branch_name: &str,
) -> Result<(), UpdateRefBatchRejection> {
    let protected = read_metadata_in_wtx(wtx, "branch", branch_name, "protect")
        .map_err(|err| UpdateRefBatchRejection::Storage(err.to_string()))?
        .is_some_and(|entry| metadata_flag_truthy_fail_closed(&entry.value));
    if protected {
        return Err(UpdateRefBatchRejection::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "protected".to_string(),
        });
    }
    let archived = read_metadata_in_wtx(wtx, "branch", branch_name, "archive")
        .map_err(|err| UpdateRefBatchRejection::Storage(err.to_string()))?
        .is_some_and(|entry| metadata_flag_truthy_fail_closed(&entry.value));
    if archived {
        return Err(UpdateRefBatchRejection::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "archived".to_string(),
        });
    }
    Ok(())
}

fn read_local_branch_oid_in_ref_table<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &T,
    branch_name: &str,
) -> StorageResult<Result<Option<String>, UpdateRefBatchRejection>> {
    let key = RefKey::LocalBranch {
        name: branch_name.to_string(),
    };
    let Some(guard) = ref_table
        .get(encode_ref_key(&key))
        .map_err(|err| map_redb_storage_err(err, "read local branch ref in batch"))?
    else {
        return Ok(Ok(None));
    };
    match decode_ref_target(guard.value())? {
        RefTarget::Direct(oid) => Ok(Ok(Some(oid))),
        RefTarget::Symbolic(_) => Ok(Err(UpdateRefBatchRejection::Storage(format!(
            "corrupt ref store: local branch 'refs/heads/{branch_name}' stored symbolic target"
        )))),
    }
}

fn resolve_remote_branch_in_ref_table<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &T,
    remote: &str,
    short_name: &str,
) -> StorageResult<Result<(RefKey, Option<String>), UpdateRefBatchRejection>> {
    let full_ref = format!("refs/remotes/{remote}/{short_name}");
    let full_key = RefKey::RemoteBranch {
        remote: remote.to_string(),
        name: full_ref.clone(),
    };
    let short_key = RefKey::RemoteBranch {
        remote: remote.to_string(),
        name: short_name.to_string(),
    };
    let full_val = match ref_table
        .get(encode_ref_key(&full_key))
        .map_err(|err| map_redb_storage_err(err, "read canonical remote branch ref in batch"))?
    {
        Some(g) => Some(decode_ref_target(g.value())?),
        None => None,
    };
    let short_val = match ref_table
        .get(encode_ref_key(&short_key))
        .map_err(|err| map_redb_storage_err(err, "read legacy remote branch ref in batch"))?
    {
        Some(g) => Some(decode_ref_target(g.value())?),
        None => None,
    };
    if full_val.is_some() && short_val.is_some() {
        return Ok(Err(UpdateRefBatchRejection::Storage(format!(
            "corrupt ref store: duplicate remote branch entries for '{full_ref}'"
        ))));
    }
    match (full_val, short_val) {
        (Some(RefTarget::Direct(oid)), None) => Ok(Ok((full_key, Some(oid)))),
        (None, Some(RefTarget::Direct(oid))) => Ok(Ok((short_key, Some(oid)))),
        (Some(RefTarget::Symbolic(_)), _) | (_, Some(RefTarget::Symbolic(_))) => {
            Ok(Err(UpdateRefBatchRejection::Storage(format!(
                "corrupt ref store: remote branch '{full_ref}' stored symbolic target"
            ))))
        }
        (Some(RefTarget::Direct(_)), Some(RefTarget::Direct(_))) => {
            Ok(Err(UpdateRefBatchRejection::Storage(format!(
                "corrupt ref store: duplicate remote branch entries for '{full_ref}'"
            ))))
        }
        (None, None) => Ok(Ok((full_key, None))),
    }
}

fn read_symbolic_ref_in_opt_table<
    TSym: ReadableTable<(&'static str, &'static str), &'static [u8]>,
>(
    sym_table: Option<&TSym>,
    name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<Option<String>> {
    let Some(table) = sym_table else {
        return Ok(None);
    };
    let scope_key = symbolic_scope_key(name, worktree_id);
    let Some(guard) = table
        .get((name, scope_key))
        .map_err(|err| map_redb_storage_err(err, "read symbolic_reference row in batch"))?
    else {
        return Ok(None);
    };
    Ok(Some(decode_symbolic_ref_row(guard.value())?.target))
}

fn read_pseudo_ref_in_opt_table<
    TPseudo: ReadableTable<(&'static str, &'static str), &'static [u8]>,
>(
    pseudo_table: Option<&TPseudo>,
    name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<Option<String>> {
    let Some(table) = pseudo_table else {
        return Ok(None);
    };
    let scope_key = worktree_id.unwrap_or("");
    let Some(guard) = table
        .get((name, scope_key))
        .map_err(|err| map_redb_storage_err(err, "read pseudo_reference row in batch"))?
    else {
        return Ok(None);
    };
    Ok(Some(decode_pseudo_ref_row(guard.value())?.target_oid))
}

fn read_generic_ref_in_opt_table<TGen: ReadableTable<&'static str, &'static [u8]>>(
    generic_table: Option<&TGen>,
    name: &str,
) -> StorageResult<Option<String>> {
    let Some(table) = generic_table else {
        return Ok(None);
    };
    let Some(guard) = table
        .get(name)
        .map_err(|err| map_redb_storage_err(err, "read generic_reference row"))?
    else {
        return Ok(None);
    };
    Ok(Some(decode_generic_ref_row(guard.value())?.target_oid))
}

fn apply_notes_sync_in_wtx(
    wtx: &WriteTransaction,
    syncs: &[UpdateRefNotesSync],
) -> StorageResult<Result<(), UpdateRefBatchRejection>> {
    let mut table = wtx
        .open_table(NOTES_TABLE)
        .map_err(|err| map_redb_table_err(err, "open notes table for atomic batch sync"))?;
    for sync in syncs {
        match sync {
            UpdateRefNotesSync::ReplaceAll { notes_ref, entries } => {
                let mut existing_objects: Vec<String> = Vec::new();
                {
                    let range = table
                        .range((notes_ref.as_str(), "")..)
                        .map_err(|err| map_redb_storage_err(err, "scan notes table for sync"))?;
                    for entry in range {
                        let (k, _) = entry.map_err(|err| {
                            map_redb_storage_err(err, "read note key during batch sync")
                        })?;
                        let (found_ref, found_obj) = k.value();
                        if found_ref != notes_ref.as_str() {
                            break;
                        }
                        existing_objects.push(found_obj.to_string());
                    }
                }
                for obj in &existing_objects {
                    let _ = table
                        .remove((notes_ref.as_str(), obj.as_str()))
                        .map_err(|err| {
                            map_redb_storage_err(err, "remove old note row during batch sync")
                        })?;
                }
                for (object, blob) in entries {
                    let encoded = encode_versioned(
                        GIT_NOTES_CODEC_VERSION,
                        &NoteStoredRow { blob: blob.clone() },
                    )?;
                    table
                        .insert((notes_ref.as_str(), object.as_str()), encoded.as_slice())
                        .map_err(|err| {
                            map_redb_storage_err(err, "insert synced note row in atomic batch")
                        })?;
                }
            }
            UpdateRefNotesSync::CasBatch {
                notes_ref,
                ops,
                best_effort_deletes,
            } => {
                for op in ops {
                    match op {
                        UpdateRefNoteOp::Upsert { object, blob } => {
                            let encoded = encode_versioned(
                                GIT_NOTES_CODEC_VERSION,
                                &NoteStoredRow { blob: blob.clone() },
                            )?;
                            table
                                .insert((notes_ref.as_str(), object.as_str()), encoded.as_slice())
                                .map_err(|err| {
                                    map_redb_storage_err(err, "upsert note row in atomic batch")
                                })?;
                        }
                        UpdateRefNoteOp::InsertIfAbsent { object, blob } => {
                            let actual = match table
                                .get((notes_ref.as_str(), object.as_str()))
                                .map_err(|err| {
                                    map_redb_storage_err(err, "read note for insert CAS in batch")
                                })? {
                                Some(guard) => Some(decode_note_row(guard.value())?),
                                None => None,
                            };
                            if let Some(actual_blob) = actual {
                                return Ok(Err(UpdateRefBatchRejection::NotesConflict {
                                    notes_ref: notes_ref.clone(),
                                    object: object.clone(),
                                    actual_blob: Some(actual_blob),
                                }));
                            }
                            let encoded = encode_versioned(
                                GIT_NOTES_CODEC_VERSION,
                                &NoteStoredRow { blob: blob.clone() },
                            )?;
                            table
                                .insert((notes_ref.as_str(), object.as_str()), encoded.as_slice())
                                .map_err(|err| {
                                    map_redb_storage_err(err, "insert note CAS in atomic batch")
                                })?;
                        }
                        UpdateRefNoteOp::UpdateIfMatches {
                            object,
                            expected_blob,
                            new_blob,
                        } => {
                            let actual = match table
                                .get((notes_ref.as_str(), object.as_str()))
                                .map_err(|err| {
                                    map_redb_storage_err(err, "read note for update CAS in batch")
                                })? {
                                Some(guard) => Some(decode_note_row(guard.value())?),
                                None => None,
                            };
                            if actual.as_deref() != Some(expected_blob.as_str()) {
                                return Ok(Err(UpdateRefBatchRejection::NotesConflict {
                                    notes_ref: notes_ref.clone(),
                                    object: object.clone(),
                                    actual_blob: actual,
                                }));
                            }
                            let encoded = encode_versioned(
                                GIT_NOTES_CODEC_VERSION,
                                &NoteStoredRow {
                                    blob: new_blob.clone(),
                                },
                            )?;
                            table
                                .insert((notes_ref.as_str(), object.as_str()), encoded.as_slice())
                                .map_err(|err| {
                                    map_redb_storage_err(err, "update note CAS in atomic batch")
                                })?;
                        }
                        UpdateRefNoteOp::DeleteIfMatches {
                            object,
                            expected_blob,
                        } => {
                            let actual = match table
                                .get((notes_ref.as_str(), object.as_str()))
                                .map_err(|err| {
                                    map_redb_storage_err(err, "read note for delete CAS in batch")
                                })? {
                                Some(guard) => Some(decode_note_row(guard.value())?),
                                None => None,
                            };
                            if actual.as_deref() != Some(expected_blob.as_str()) {
                                if !*best_effort_deletes {
                                    return Ok(Err(UpdateRefBatchRejection::NotesConflict {
                                        notes_ref: notes_ref.clone(),
                                        object: object.clone(),
                                        actual_blob: actual,
                                    }));
                                }
                            } else {
                                let _ = table
                                    .remove((notes_ref.as_str(), object.as_str()))
                                    .map_err(|err| {
                                        map_redb_storage_err(err, "delete note CAS in atomic batch")
                                    })?;
                            }
                        }
                        UpdateRefNoteOp::Delete { object } => {
                            let _ = table
                                .remove((notes_ref.as_str(), object.as_str()))
                                .map_err(|err| {
                                    map_redb_storage_err(err, "delete note in atomic batch")
                                })?;
                        }
                    }
                }
            }
        }
    }
    Ok(Ok(()))
}

fn read_ref_state_in_tables<
    TRef: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
    TSym: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    TPseudo: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    TGen: ReadableTable<&'static str, &'static [u8]>,
>(
    ref_table: &TRef,
    sym_table: Option<&TSym>,
    pseudo_table: Option<&TPseudo>,
    generic_table: Option<&TGen>,
    target: &UpdateRefBatchTarget,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<BatchRefState, UpdateRefBatchRejection>> {
    match target {
        UpdateRefBatchTarget::Head => {
            match read_scoped_head_opt_in_ref_table(ref_table, worktree_id, hash_kind)? {
                Ok(None) => Ok(Ok(BatchRefState::Absent)),
                Ok(Some(RefTarget::Direct(oid))) => Ok(Ok(BatchRefState::Direct(oid))),
                Ok(Some(RefTarget::Symbolic(sym))) => Ok(Ok(BatchRefState::Symbolic(
                    head_symbolic_display_target(&sym),
                ))),
                Err(rej) => Ok(Err(rej)),
            }
        }
        UpdateRefBatchTarget::RemoteHead { remote } => {
            let full_ref = target.full_ref_name();
            let key = RefKey::RemoteHead {
                remote: remote.clone(),
            };
            let Some(guard) = ref_table
                .get(encode_ref_key(&key))
                .map_err(|err| map_redb_storage_err(err, "read remote HEAD in batch"))?
            else {
                return Ok(Ok(BatchRefState::Absent));
            };
            match decode_ref_target(guard.value())? {
                RefTarget::Symbolic(sym) if sym.trim().is_empty() => {
                    Ok(Err(UpdateRefBatchRejection::Storage(format!(
                        "corrupt reference '{full_ref}': symbolic remote HEAD branch name is empty"
                    ))))
                }
                RefTarget::Symbolic(sym) => Ok(Ok(BatchRefState::Symbolic(
                    remote_head_symbolic_display_target(remote, &sym),
                ))),
                RefTarget::Direct(oid) => {
                    if let Err(rej) = validate_stored_head_oid(
                        &oid,
                        hash_kind,
                        &full_ref,
                        "detached remote HEAD commit hash",
                    ) {
                        return Ok(Err(rej));
                    }
                    Ok(Ok(BatchRefState::Direct(oid)))
                }
            }
        }
        UpdateRefBatchTarget::PseudoRef { name } => {
            match read_pseudo_ref_in_opt_table(pseudo_table, name, worktree_id)? {
                Some(oid) => Ok(Ok(BatchRefState::Direct(oid))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
        UpdateRefBatchTarget::RootSymref { name } => {
            match read_symbolic_ref_in_opt_table(sym_table, name, worktree_id)? {
                Some(sym) => Ok(Ok(BatchRefState::Symbolic(sym))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
        UpdateRefBatchTarget::LocalBranch { name } => {
            let full_ref = target.full_ref_name();
            if let Some(sym) = read_symbolic_ref_in_opt_table(sym_table, &full_ref, None)? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            match read_local_branch_oid_in_ref_table(ref_table, name)? {
                Ok(Some(oid)) => Ok(Ok(BatchRefState::Direct(oid))),
                Ok(None) => Ok(Ok(BatchRefState::Absent)),
                Err(rej) => Ok(Err(rej)),
            }
        }
        UpdateRefBatchTarget::RemoteBranch { remote, name } => {
            let full_ref = target.full_ref_name();
            if let Some(sym) = read_symbolic_ref_in_opt_table(sym_table, &full_ref, None)? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            match resolve_remote_branch_in_ref_table(ref_table, remote, name)? {
                Ok((_, Some(oid))) => Ok(Ok(BatchRefState::Direct(oid))),
                Ok((_, None)) => Ok(Ok(BatchRefState::Absent)),
                Err(rej) => Ok(Err(rej)),
            }
        }
        UpdateRefBatchTarget::Tag { .. } => {
            let full_ref = target.full_ref_name();
            if let Some(sym) = read_symbolic_ref_in_opt_table(sym_table, &full_ref, None)? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            let key = RefKey::Tag { name: full_ref };
            let Some(guard) = ref_table
                .get(encode_ref_key(&key))
                .map_err(|err| map_redb_storage_err(err, "read tag ref in batch"))?
            else {
                return Ok(Ok(BatchRefState::Absent));
            };
            match decode_ref_target(guard.value())? {
                RefTarget::Direct(oid) | RefTarget::Symbolic(oid) => {
                    Ok(Ok(BatchRefState::Direct(oid)))
                }
            }
        }
        UpdateRefBatchTarget::Generic { name } => {
            if let Some(sym) = read_symbolic_ref_in_opt_table(sym_table, name, None)? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            match read_generic_ref_in_opt_table(generic_table, name)? {
                Some(oid) => Ok(Ok(BatchRefState::Direct(oid))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
    }
}

type DerefTargetOutcome =
    Result<(UpdateRefBatchTarget, Option<String>, bool), UpdateRefBatchRejection>;

fn deref_target_in_tables<
    TRef: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
    TSym: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    TPseudo: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    TGen: ReadableTable<&'static str, &'static [u8]>,
>(
    ref_table: &TRef,
    sym_table: Option<&TSym>,
    pseudo_table: Option<&TPseudo>,
    generic_table: Option<&TGen>,
    target: &UpdateRefBatchTarget,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<DerefTargetOutcome> {
    let mut cur_target = target.clone();
    let mut via_head = false;
    let mut visited: HashSet<String> = HashSet::new();
    for _ in 0..=MAX_BATCH_SYMREF_DEPTH {
        let cur_name = cur_target.full_ref_name();
        if !visited.insert(cur_name.clone()) {
            return Ok(Err(UpdateRefBatchRejection::Storage(format!(
                "symbolic ref loop detected at '{cur_name}'"
            ))));
        }
        let state = match read_ref_state_in_tables(
            ref_table,
            sym_table,
            pseudo_table,
            generic_table,
            &cur_target,
            worktree_id,
            hash_kind,
        )? {
            Ok(s) => s,
            Err(rej) => return Ok(Err(rej)),
        };
        match state {
            BatchRefState::Absent => return Ok(Ok((cur_target, None, via_head))),
            BatchRefState::Direct(oid) => return Ok(Ok((cur_target, Some(oid), via_head))),
            BatchRefState::Symbolic(next_full) => {
                if cur_target == UpdateRefBatchTarget::Head {
                    via_head = true;
                }
                let Some(next_target) = update_ref_target_from_full_ref(&next_full) else {
                    return Ok(Err(UpdateRefBatchRejection::Storage(format!(
                        "symbolic ref '{cur_name}' points to unsupported target '{next_full}'"
                    ))));
                };
                cur_target = next_target;
            }
        }
    }
    Ok(Err(UpdateRefBatchRejection::Storage(format!(
        "symbolic ref depth exceeded for '{}'",
        target.full_ref_name()
    ))))
}

fn load_remote_heads_in_ref_table<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &T,
    commands: &[UpdateRefBatchCommand],
) -> StorageResult<HashMap<String, RefTarget>> {
    let mut map = HashMap::new();
    for cmd in commands {
        if let UpdateRefBatchTarget::RemoteHead { remote } = &cmd.target
            && !map.contains_key(remote)
        {
            let key = RefKey::RemoteHead {
                remote: remote.clone(),
            };
            if let Some(guard) = ref_table
                .get(encode_ref_key(&key))
                .map_err(|err| map_redb_storage_err(err, "read remote HEAD for alias check"))?
            {
                map.insert(remote.clone(), decode_ref_target(guard.value())?);
            }
        }
    }
    Ok(map)
}

#[allow(clippy::too_many_arguments)]
fn read_target_current_in_tables<
    TRef: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
    TSym: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    TPseudo: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    TGen: ReadableTable<&'static str, &'static [u8]>,
>(
    ref_table: &TRef,
    sym_table: Option<&TSym>,
    pseudo_table: Option<&TPseudo>,
    generic_table: Option<&TGen>,
    target: &UpdateRefBatchTarget,
    no_deref: bool,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<Option<String>, UpdateRefBatchRejection>> {
    if !no_deref {
        if *target == UpdateRefBatchTarget::Head {
            match read_scoped_head_opt_in_ref_table(ref_table, worktree_id, hash_kind)? {
                Ok(None) => {
                    return Ok(Err(UpdateRefBatchRejection::Storage(
                        missing_local_head_detail(worktree_id),
                    )));
                }
                Ok(Some(_)) => {}
                Err(rej) => return Ok(Err(rej)),
            }
        }
        return match deref_target_in_tables(
            ref_table,
            sym_table,
            pseudo_table,
            generic_table,
            target,
            worktree_id,
            hash_kind,
        )? {
            Ok((_, oid, _)) => Ok(Ok(oid)),
            Err(rej) => Ok(Err(rej)),
        };
    }
    match read_ref_state_in_tables(
        ref_table,
        sym_table,
        pseudo_table,
        generic_table,
        target,
        worktree_id,
        hash_kind,
    )? {
        Ok(BatchRefState::Absent) => Ok(Ok(None)),
        Ok(BatchRefState::Direct(oid)) => Ok(Ok(Some(oid))),
        Ok(BatchRefState::Symbolic(_)) => match deref_target_in_tables(
            ref_table,
            sym_table,
            pseudo_table,
            generic_table,
            target,
            worktree_id,
            hash_kind,
        )? {
            Ok((_, oid, _)) => Ok(Ok(oid)),
            Err(rej) => Ok(Err(rej)),
        },
        Err(rej) => Ok(Err(rej)),
    }
}

fn direct_ref_key_for_target<
    TRef: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    ref_table: &TRef,
    target: &UpdateRefBatchTarget,
    worktree_id: Option<&str>,
) -> StorageResult<Option<RefKey>> {
    match target {
        UpdateRefBatchTarget::Head => Ok(Some(RefKey::LocalHead {
            worktree_id: worktree_id.map(str::to_string),
        })),
        UpdateRefBatchTarget::RemoteHead { remote } => Ok(Some(RefKey::RemoteHead {
            remote: remote.clone(),
        })),
        UpdateRefBatchTarget::LocalBranch { name } => {
            Ok(Some(RefKey::LocalBranch { name: name.clone() }))
        }
        UpdateRefBatchTarget::RemoteBranch { remote, name } => {
            match resolve_remote_branch_in_ref_table(ref_table, remote, name)? {
                Ok((key, _)) => Ok(Some(key)),
                Err(_) => Ok(Some(RefKey::RemoteBranch {
                    remote: remote.clone(),
                    name: name.clone(),
                })),
            }
        }
        UpdateRefBatchTarget::Tag { .. } => Ok(Some(RefKey::Tag {
            name: target.full_ref_name(),
        })),
        UpdateRefBatchTarget::Generic { .. }
        | UpdateRefBatchTarget::PseudoRef { .. }
        | UpdateRefBatchTarget::RootSymref { .. } => Ok(None),
    }
}

#[derive(Clone)]
enum RedbGitHandle {
    ReadWrite(Arc<Database>),
    ReadOnly(Arc<ReadOnlyDatabase>),
}

/// `redb 5.0` implementation of [`GitStore`] (`ADR-RB-03`, `ADR-RB-04`, `RB-04`).
#[derive(Clone)]
pub struct RedbGitStore {
    handle: RedbGitHandle,
    #[cfg(all(test, feature = "test-bridge-hooks"))]
    candidate_kind: Option<ObjectHashKind>,
    write_timeout: Duration,
}

impl std::fmt::Debug for RedbGitStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedbGitStore")
            .field("read_only", &self.is_read_only())
            .field("write_timeout", &self.write_timeout)
            .finish()
    }
}

struct TempPathGuard(Option<PathBuf>);

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl RedbGitStore {
    /// Atomically create a brand-new `git.redb` store at `path` (`0600` on
    /// Unix, `MultiWriter`, `META_SCHEMA(Repository)`, core tables initialized).
    ///
    /// Fails closed with `Io { kind: AlreadyExists }` if `path` already exists.
    /// Stages into a unique sibling `.tmp` file, commits initial schema, then
    /// publishes via non-overwriting `hard_link` + `unlink(.tmp)` + `fsync_dir`
    /// so partially initialized database files are never exposed at `path`.
    pub fn create(path: impl AsRef<Path>) -> StorageResult<Self> {
        let path = path.as_ref();
        crate::utils::util::check_protected_repository_path(path)
            .map_err(|err| StorageBackendError::io("create redb git store", err))?;
        if fs::symlink_metadata(path).is_ok() {
            return Err(StorageBackendError::Io {
                context: "create redb git store",
                kind: io::ErrorKind::AlreadyExists,
                raw_os_error: None,
            });
        }
        let parent = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "redb git store path must end with a valid UTF-8 filename".to_string(),
            })?;

        let seq = GIT_STORE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
        let mut tmp_guard = TempPathGuard(Some(tmp_path.clone()));

        {
            // Pre-create the temp staging file with strict `0600` (`O_CREAT | O_EXCL`)
            // before opening with `redb` so permissive umasks never expose a wider mode.
            let mut opts = fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                opts.mode(crate::storage::config_store::REPOSITORY_CONFIG_FILE_MODE)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                let file = opts.open(&tmp_path).map_err(|err| {
                    StorageBackendError::io("stage redb git store temp file", err)
                })?;
                file.set_permissions(fs::Permissions::from_mode(
                    crate::storage::config_store::REPOSITORY_CONFIG_FILE_MODE,
                ))
                .map_err(|err| {
                    StorageBackendError::io("fchmod staged redb git store to 0600", err)
                })?;
                drop(file);
            }
            #[cfg(not(unix))]
            {
                let file = opts.open(&tmp_path).map_err(|err| {
                    StorageBackendError::io("stage redb git store temp file", err)
                })?;
                drop(file);
            }
            let tmp_db = create_redb_writable(
                &tmp_path,
                DatabaseRole::Repository,
                RedbRepairContext::WriteCommand,
            )?;
            let wtx = begin_write_bounded_blocking(
                &tmp_db,
                DatabaseRole::Repository,
                DEFAULT_GIT_WRITE_TIMEOUT,
            )?;
            init_meta_schema(&wtx, DatabaseRole::Repository)?;
            initialize_core_git_tables(&wtx)?;
            wtx.commit()
                .map_err(|err| map_redb_commit_err(err, "commit initial redb git schema"))?;
        }

        // Non-overwriting publication into `path`.
        fs::hard_link(&tmp_path, path)
            .map_err(|err| StorageBackendError::io("publish staged redb git store", err))?;
        fs::remove_file(&tmp_path)
            .map_err(|err| StorageBackendError::io("unlink staged redb git store alias", err))?;
        tmp_guard.0 = None;
        fsync_dir(parent)?;

        Self::open_read_write(path)
    }

    /// Open an existing `git.redb` store writable under [`RedbRepairContext::WriteCommand`].
    pub fn open_read_write(path: impl AsRef<Path>) -> StorageResult<Self> {
        Self::open_read_write_with_context(path, RedbRepairContext::WriteCommand)
    }

    /// Open an existing `git.redb` store writable under an explicit
    /// [`RedbRepairContext`] (`32 MiB` or `64 MiB` cache, `MultiWriter`).
    ///
    /// Clean RB-04 stores containing only the original 5 core tables are safely
    /// upgraded in one transaction to initialize the 7 RB-04b tables without
    /// touching existing reference/reflog/bridge data.
    pub fn open_read_write_with_context(
        path: impl AsRef<Path>,
        context: RedbRepairContext,
    ) -> StorageResult<Self> {
        let db = open_redb_writable(path, DatabaseRole::Repository, context)?;
        upgrade_rb04_tables_if_needed(&db, DEFAULT_GIT_WRITE_TIMEOUT)?;
        Ok(Self {
            handle: RedbGitHandle::ReadWrite(Arc::new(db)),
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            candidate_kind: None,
            write_timeout: DEFAULT_GIT_WRITE_TIMEOUT,
        })
    }

    /// Open an existing `git.redb` store strictly read-only (`open_read_only`,
    /// `16 MiB` cache, `MultiWriter`, zero write upgrades).
    ///
    /// Accepts both full 12-table RB-04b stores and legacy 5-table RB-04 stores
    /// without mutating disk; fails closed if base tables are missing or only a
    /// partial corrupt subset of RB-04b tables exists.
    pub fn open_read_only(path: impl AsRef<Path>) -> StorageResult<Self> {
        let db = open_redb_read_only(path, DatabaseRole::Repository)?;
        let rtx = begin_checked_read(&db, DatabaseRole::Repository)?;
        let _ = verify_required_tables_read(&rtx)?;
        drop(rtx);
        Ok(Self {
            handle: RedbGitHandle::ReadOnly(Arc::new(db)),
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            candidate_kind: None,
            write_timeout: DEFAULT_GIT_WRITE_TIMEOUT,
        })
    }

    /// Wrap an already-opened writable `Arc<Database>` whose `META_SCHEMA` and
    /// core Git tables are initialized for [`DatabaseRole::Repository`].
    pub fn from_database(db: Arc<Database>) -> StorageResult<Self> {
        upgrade_rb04_tables_if_needed(db.as_ref(), DEFAULT_GIT_WRITE_TIMEOUT)?;
        Ok(Self {
            handle: RedbGitHandle::ReadWrite(db),
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            candidate_kind: None,
            write_timeout: DEFAULT_GIT_WRITE_TIMEOUT,
        })
    }

    /// Return a cloned handle using a custom bounded write-lock timeout.
    #[must_use]
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Returns `true` if this handle was opened strictly read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        matches!(self.handle, RedbGitHandle::ReadOnly(_))
    }

    fn writable_db(&self) -> StorageResult<Arc<Database>> {
        match &self.handle {
            RedbGitHandle::ReadWrite(db) => Ok(Arc::clone(db)),
            RedbGitHandle::ReadOnly(_) => Err(StorageBackendError::BackendInternal {
                detail: "cannot mutate a read-only git store".to_string(),
            }),
        }
    }

    /// Begin a `META_SCHEMA`-verified read transaction on this `git.redb` handle
    /// without upgrading read-only handles (`RB-06b` cross-store snapshots).
    pub fn begin_checked_read_tx(&self) -> StorageResult<ReadTransaction> {
        let rtx = match &self.handle {
            RedbGitHandle::ReadWrite(db) => {
                begin_checked_read(db.as_ref(), DatabaseRole::Repository)?
            }
            RedbGitHandle::ReadOnly(db) => {
                begin_checked_read(db.as_ref(), DatabaseRole::Repository)?
            }
        };
        let _ = verify_required_tables_read(&rtx)?;
        Ok(rtx)
    }

    /// Begin a `META_SCHEMA`-verified bounded write transaction on this
    /// `git.redb` handle (`RB-06b` cross-store coordinator).
    pub fn begin_checked_write_tx(&self) -> StorageResult<WriteTransaction> {
        let db = self.writable_db()?;
        let wtx = begin_checked_write_blocking(&db, DatabaseRole::Repository, self.write_timeout)?;
        verify_required_tables_write(&wtx)?;
        Ok(wtx)
    }

    /// Read a reference inside an existing read transaction (used by frozen
    /// cross-store consistent snapshots).
    pub(crate) fn read_ref_in_rtx(
        rtx: &ReadTransaction,
        key: &RefKey,
    ) -> StorageResult<Option<RefTarget>> {
        validate_ref_key(key)?;
        let ref_table = rtx
            .open_table(REFERENCE_TABLE)
            .map_err(|err| map_redb_table_err(err, "open reference table for snapshot read"))?;
        match ref_table
            .get(encode_ref_key(key))
            .map_err(|err| map_redb_storage_err(err, "read reference in snapshot"))?
        {
            Some(guard) => Ok(Some(decode_ref_target(guard.value())?)),
            None => Ok(None),
        }
    }

    /// Read the persisted cross-store `META_GENERATION` inside a read transaction.
    ///
    /// Returns `0` only when neither `meta_generation` nor `meta_cross_store_intent`
    /// has been initialized yet (preserving fresh 61-table repository parity and
    /// pre-`RB-06b` read-only compatibility). Fails closed if `meta_generation`
    /// exists without its singleton entry or if `meta_cross_store_intent` exists
    /// without `meta_generation`.
    pub(crate) fn read_cross_store_generation_in_rtx(rtx: &ReadTransaction) -> StorageResult<u64> {
        let Some(table) =
            open_optional_read_table(rtx, META_GENERATION_TABLE, "open git meta_generation table")?
        else {
            if open_optional_read_table(
                rtx,
                META_CROSS_STORE_INTENT_TABLE,
                "check git meta_cross_store_intent consistency",
            )?
            .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: "git redb database has meta_cross_store_intent without meta_generation"
                        .to_string(),
                });
            }
            return Ok(0);
        };
        match table
            .get(META_GENERATION_SINGLETON_KEY)
            .map_err(|err| map_redb_storage_err(err, "read git meta_generation"))?
        {
            Some(guard) => {
                let decoded: GitMetaGenerationValue =
                    decode_versioned(guard.value(), GIT_META_GENERATION_CODEC_VERSION)?;
                Ok(decoded.cross_store_gen)
            }
            None => Err(StorageBackendError::BackendInternal {
                detail: "git redb database is missing required meta_generation singleton"
                    .to_string(),
            }),
        }
    }

    /// Read the persisted cross-store `META_GENERATION` inside a write transaction
    /// without eagerly creating `meta_generation` on an uninitialized store.
    pub fn read_cross_store_generation_in_wtx(wtx: &WriteTransaction) -> StorageResult<u64> {
        let mut has_meta_gen = false;
        let mut has_intent_table = false;
        for handle in wtx
            .list_tables()
            .map_err(|err| map_redb_storage_err(err, "list git tables for meta_generation check"))?
        {
            let name = handle.name();
            if name == META_GENERATION_TABLE_NAME {
                has_meta_gen = true;
            } else if name == META_CROSS_STORE_INTENT_TABLE_NAME {
                has_intent_table = true;
            }
        }
        if !has_meta_gen {
            if has_intent_table {
                return Err(StorageBackendError::BackendInternal {
                    detail: "git redb database has meta_cross_store_intent without meta_generation"
                        .to_string(),
                });
            }
            return Ok(0);
        }
        let table = wtx
            .open_table(META_GENERATION_TABLE)
            .map_err(|err| map_redb_table_err(err, "open git meta_generation for write"))?;
        match table
            .get(META_GENERATION_SINGLETON_KEY)
            .map_err(|err| map_redb_storage_err(err, "read git meta_generation in write tx"))?
        {
            Some(guard) => {
                let decoded: GitMetaGenerationValue =
                    decode_versioned(guard.value(), GIT_META_GENERATION_CODEC_VERSION)?;
                Ok(decoded.cross_store_gen)
            }
            None => Err(StorageBackendError::BackendInternal {
                detail: "git redb database is missing required meta_generation singleton"
                    .to_string(),
            }),
        }
    }

    /// Persist `META_GENERATION = generation` inside an active `git.redb` write transaction.
    pub fn write_cross_store_generation_in_wtx(
        wtx: &WriteTransaction,
        generation: u64,
    ) -> StorageResult<()> {
        let mut table = wtx
            .open_table(META_GENERATION_TABLE)
            .map_err(|err| map_redb_table_err(err, "open git meta_generation for write"))?;
        let encoded = encode_versioned(
            GIT_META_GENERATION_CODEC_VERSION,
            &GitMetaGenerationValue {
                cross_store_gen: generation,
            },
        )?;
        table
            .insert(META_GENERATION_SINGLETON_KEY, encoded.as_slice())
            .map_err(|err| map_redb_storage_err(err, "write git meta_generation"))?;
        Ok(())
    }

    /// Read all pending cross-store intent entries strictly greater than
    /// `after_gen` in strictly ascending generation order inside a write transaction.
    pub fn read_pending_cross_store_intents_in_wtx(
        wtx: &WriteTransaction,
        after_gen: u64,
    ) -> StorageResult<Vec<(u64, Vec<u8>)>> {
        let Some(start) = after_gen.checked_add(1) else {
            return Ok(Vec::new());
        };
        let has_intent_table = wtx
            .list_tables()
            .map_err(|err| {
                map_redb_storage_err(err, "list git tables for meta_cross_store_intent check")
            })?
            .any(|h| h.name() == META_CROSS_STORE_INTENT_TABLE_NAME);
        if !has_intent_table {
            return Ok(Vec::new());
        }
        let table = wtx
            .open_table(META_CROSS_STORE_INTENT_TABLE)
            .map_err(|err| map_redb_table_err(err, "open meta_cross_store_intent for read"))?;
        let mut out = Vec::new();
        for entry in table
            .range(start..)
            .map_err(|err| map_redb_storage_err(err, "range meta_cross_store_intent"))?
        {
            let (k, v) =
                entry.map_err(|err| map_redb_storage_err(err, "iter meta_cross_store_intent"))?;
            out.push((k.value(), v.value().to_vec()));
        }
        Ok(out)
    }

    /// Verify that `META_CROSS_STORE_INTENT` contains no orphan entries with
    /// generation strictly greater than `git_gen`.
    pub fn ensure_no_orphan_cross_store_intents_in_wtx(
        wtx: &WriteTransaction,
        git_gen: u64,
    ) -> StorageResult<()> {
        let Some(start) = git_gen.checked_add(1) else {
            return Ok(());
        };
        let has_intent_table = wtx
            .list_tables()
            .map_err(|err| {
                map_redb_storage_err(err, "list git tables for orphan cross-store intent check")
            })?
            .any(|h| h.name() == META_CROSS_STORE_INTENT_TABLE_NAME);
        if !has_intent_table {
            return Ok(());
        }
        let table = wtx
            .open_table(META_CROSS_STORE_INTENT_TABLE)
            .map_err(|err| {
                map_redb_table_err(err, "open meta_cross_store_intent for orphan check")
            })?;
        if let Some(entry) = table
            .range(start..)
            .map_err(|err| map_redb_storage_err(err, "range orphan meta_cross_store_intent"))?
            .next()
        {
            let (k, _) = entry
                .map_err(|err| map_redb_storage_err(err, "read orphan meta_cross_store_intent"))?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "cross-store outbox contains orphan intent generation {} beyond git generation {git_gen}",
                    k.value()
                ),
            });
        }
        Ok(())
    }

    /// Prune all already-reconciled cross-store intent entries with generation
    /// `<= up_to_gen` inside an active `git.redb` write transaction (`ADR-RB-06`,
    /// `RB-06e`).
    ///
    /// Returns the number of entries removed without creating
    /// `META_CROSS_STORE_INTENT` on stores that have never written intents.
    pub fn prune_reconciled_cross_store_intents_in_wtx(
        wtx: &WriteTransaction,
        up_to_gen: u64,
    ) -> StorageResult<usize> {
        let has_intent_table = wtx
            .list_tables()
            .map_err(|err| {
                map_redb_storage_err(err, "list git tables for cross-store intent pruning")
            })?
            .any(|h| h.name() == META_CROSS_STORE_INTENT_TABLE_NAME);
        if !has_intent_table {
            return Ok(0);
        }
        let mut table = wtx
            .open_table(META_CROSS_STORE_INTENT_TABLE)
            .map_err(|err| map_redb_table_err(err, "open meta_cross_store_intent for prune"))?;
        let mut keys_to_prune = Vec::new();
        {
            let range = table.range(..=up_to_gen).map_err(|err| {
                map_redb_storage_err(err, "range meta_cross_store_intent for prune")
            })?;
            for entry in range {
                let (k, _) = entry.map_err(|err| {
                    map_redb_storage_err(err, "read meta_cross_store_intent key for prune")
                })?;
                keys_to_prune.push(k.value());
            }
        }
        let mut pruned = 0usize;
        for key in keys_to_prune {
            if table
                .remove(key)
                .map_err(|err| map_redb_storage_err(err, "remove pruned meta_cross_store_intent"))?
                .is_some()
            {
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// Persist a serialized cross-store intent payload under `META_CROSS_STORE_INTENT[generation]`
    /// inside an active `git.redb` write transaction.
    pub fn write_cross_store_intent_in_wtx(
        wtx: &WriteTransaction,
        generation: u64,
        encoded_intent: &[u8],
    ) -> StorageResult<()> {
        let mut table = wtx
            .open_table(META_CROSS_STORE_INTENT_TABLE)
            .map_err(|err| map_redb_table_err(err, "open meta_cross_store_intent for write"))?;
        if table
            .get(generation)
            .map_err(|err| map_redb_storage_err(err, "check existing meta_cross_store_intent"))?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "cross-store intent generation {generation} already exists; refusing to overwrite outbox entry"
                ),
            });
        }
        table
            .insert(generation, encoded_intent)
            .map_err(|err| map_redb_storage_err(err, "insert meta_cross_store_intent"))?;
        Ok(())
    }

    /// Read the current `git.redb` cross-store generation synchronously.
    pub fn read_cross_store_generation(&self) -> StorageResult<u64> {
        let rtx = self.begin_checked_read_tx()?;
        Self::read_cross_store_generation_in_rtx(&rtx)
    }

    /// List all generation keys currently stored in `META_CROSS_STORE_INTENT`
    /// in ascending order.
    pub fn list_cross_store_intent_generations(&self) -> StorageResult<Vec<u64>> {
        let rtx = self.begin_checked_read_tx()?;
        let Some(table) = open_optional_read_table(
            &rtx,
            META_CROSS_STORE_INTENT_TABLE,
            "open meta_cross_store_intent for listing",
        )?
        else {
            return Ok(Vec::new());
        };
        let mut gens = Vec::new();
        for entry in table
            .iter()
            .map_err(|err| map_redb_storage_err(err, "iter meta_cross_store_intent"))?
        {
            let (k, _) = entry
                .map_err(|err| map_redb_storage_err(err, "read meta_cross_store_intent key"))?;
            gens.push(k.value());
        }
        Ok(gens)
    }

    /// Advance the monotonic per-ref generation counter stored in `GIT_SEQ_TABLE`
    /// inside an existing `git.redb` [`WriteTransaction`]. Callers that mutate
    /// [`REFERENCE_TABLE`] directly inside a raw write transaction MUST invoke
    /// this helper so ABA-safe CAS generation checks never miss a write.
    pub fn bump_ref_gen_in_wtx(wtx: &WriteTransaction, key: &RefKey) -> StorageResult<u64> {
        validate_ref_key(key)?;
        bump_ref_gen_in_wtx(wtx, key)
    }

    /// Execute a reference CAS + optional reflog + optional `agent_bridge_publication`
    /// binding inside an existing `git.redb` [`WriteTransaction`].
    pub(crate) fn apply_ref_cas_in_wtx(
        wtx: &WriteTransaction,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        reflogs: &[ReflogWrite],
        publication: Option<&BridgePublicationRecord>,
    ) -> StorageResult<(bool, RefCasOutcome)> {
        let (applied, outcome, _written_ids, _ref_gen) =
            Self::apply_ref_cas_with_reflog_ops_in_wtx(
                wtx,
                key,
                expected,
                None,
                new_target,
                None,
                reflogs,
                publication,
            )?;
        Ok((applied, outcome))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_ref_cas_with_reflog_ops_in_wtx(
        wtx: &WriteTransaction,
        key: &RefKey,
        expected: Option<&RefTarget>,
        expected_ref_gen: Option<u64>,
        new_target: Option<&RefTarget>,
        delete_reflogs: Option<(&str, Option<&str>, &[i64])>,
        reflogs: &[ReflogWrite],
        publication: Option<&BridgePublicationRecord>,
    ) -> StorageResult<(bool, RefCasOutcome, Vec<i64>, Option<u64>)> {
        validate_ref_key(key)?;
        if let Some(exp) = expected {
            validate_ref_target(key, exp)?;
        }
        if let Some(new_t) = new_target {
            validate_ref_target(key, new_t)?;
        }
        if let Some((del_ref_name, del_wt, _)) = delete_reflogs {
            if del_ref_name.is_empty() || del_ref_name.contains('\0') {
                return Err(StorageBackendError::BackendInternal {
                    detail: "reflog ref_name must be non-empty".to_string(),
                });
            }
            validate_worktree_filter(del_wt)?;
            if del_ref_name != REFLOG_HEAD_REF_NAME && del_wt.is_some() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "non-HEAD reflog mutations must not specify a worktree_id".to_string(),
                });
            }
        }
        validate_reflog_writes_for_key(key, reflogs)?;
        if let Some(pub_rec) = publication {
            validate_bridge_publication_binding(key, expected, new_target, pub_rec)?;
        }

        let mut ref_table = wtx
            .open_table(REFERENCE_TABLE)
            .map_err(|err| map_redb_table_err(err, "open reference table for write"))?;
        let encoded_key = encode_ref_key(key);
        let actual = match ref_table
            .get(encoded_key)
            .map_err(|err| map_redb_storage_err(err, "read reference for CAS"))?
        {
            Some(guard) => Some(decode_ref_target(guard.value())?),
            None => None,
        };

        let current_ref_gen = read_ref_gen_in_wtx(wtx, key)?;
        if actual.as_ref() != expected
            || expected_ref_gen.is_some_and(|want_gen| current_ref_gen != want_gen)
        {
            return Ok((
                false,
                RefCasOutcome::CasConflict { actual },
                Vec::new(),
                None,
            ));
        }

        // Resolve symbolic `HEAD` when binding a bridge publication so switching
        // `Symbolic(branch -> X)` to `Direct(X)` cannot publish a record without
        // actually moving `HEAD` to a new commit OID.
        if let (Some(pub_rec), Some(RefTarget::Symbolic(sym_branch))) = (publication, &actual) {
            let branch_key = RefKey::LocalBranch {
                name: sym_branch.clone(),
            };
            if let Some(branch_guard) =
                ref_table.get(encode_ref_key(&branch_key)).map_err(|err| {
                    map_redb_storage_err(err, "resolve symbolic HEAD target for bridge publication")
                })?
                && let RefTarget::Direct(resolved_oid) = decode_ref_target(branch_guard.value())?
                && resolved_oid == pub_rec.commit_oid
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: "bridge publication requires HEAD to move to a new commit OID"
                        .to_string(),
                });
            }
        }

        // When updating a `LocalBranch`, verify any accompanying `"HEAD"`
        // reflog entries belong to a worktree whose `LocalHead` points
        // symbolically to this branch, and when binding a bridge publication
        // verify the branch is checked out symbolically by a worktree HEAD.
        if let RefKey::LocalBranch { name: branch_name } = key {
            for entry in reflogs {
                if entry.ref_name == REFLOG_HEAD_REF_NAME {
                    let head_key = RefKey::LocalHead {
                        worktree_id: entry.worktree_id.clone(),
                    };
                    let head_target =
                        match ref_table.get(encode_ref_key(&head_key)).map_err(|err| {
                            map_redb_storage_err(err, "verify LocalHead for branch HEAD reflog")
                        })? {
                            Some(g) => Some(decode_ref_target(g.value())?),
                            None => None,
                        };
                    if head_target.as_ref() != Some(&RefTarget::Symbolic(branch_name.clone())) {
                        return Err(StorageBackendError::BackendInternal {
                            detail: "HEAD reflog worktree_id does not point symbolically to the LocalBranch being updated"
                                .to_string(),
                        });
                    }
                }
            }
            if publication.is_some() {
                let mut checked_out = false;
                let range = ref_table
                    .range((REF_TAG_LOCAL_HEAD_MAIN, "", "")..(REF_TAG_REMOTE_HEAD, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(
                            err,
                            "scan local HEAD rows for bridge publication verification",
                        )
                    })?;
                for entry in range {
                    let (_, v) = entry.map_err(|err| {
                        map_redb_storage_err(
                            err,
                            "read local HEAD row during bridge publication verification",
                        )
                    })?;
                    let target = decode_ref_target(v.value())?;
                    if matches!(target, RefTarget::Symbolic(ref b) if b == branch_name) {
                        checked_out = true;
                        break;
                    }
                }
                if !checked_out {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "bridge publication requires the updated LocalBranch to be checked out by HEAD"
                            .to_string(),
                    });
                }
            }
        }

        // Enforce duplicate symbolic HEAD exclusivity across worktrees,
        // matching SQLite's `idx_name_kind`.
        if let (
            RefKey::LocalHead {
                worktree_id: target_wt,
            },
            Some(RefTarget::Symbolic(branch_name)),
        ) = (key, new_target)
        {
            let mut conflict = false;
            let range = ref_table
                .range((REF_TAG_LOCAL_HEAD_MAIN, "", "")..(REF_TAG_REMOTE_HEAD, "", ""))
                .map_err(|err| {
                    map_redb_storage_err(err, "scan local HEAD rows for symbolic exclusivity")
                })?;
            for entry in range {
                let (k, v) = entry.map_err(|err| {
                    map_redb_storage_err(err, "read local HEAD row during exclusivity check")
                })?;
                let other_key = decode_ref_key(k.value())?;
                if other_key.worktree_id() == target_wt.as_deref() {
                    continue;
                }
                let other_target = decode_ref_target(v.value())?;
                if matches!(other_target, RefTarget::Symbolic(ref b) if b == branch_name) {
                    conflict = true;
                    break;
                }
            }
            if conflict {
                return Err(StorageBackendError::BackendInternal {
                    detail: "branch is already checked out as symbolic HEAD in another worktree"
                        .to_string(),
                });
            }
        }

        // Enforce D/F namespace exclusivity for local branches inside the same
        // WriteTransaction so concurrent `branch a` + `branch a/b` cannot both
        // succeed.
        if let (RefKey::LocalBranch { name: branch_name }, Some(_)) = (key, new_target) {
            let mut existing_names = Vec::new();
            let range = ref_table
                .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
                .map_err(|err| {
                    map_redb_storage_err(err, "scan local branches for D/F conflict check")
                })?;
            for entry in range {
                let (k, _) = entry.map_err(|err| {
                    map_redb_storage_err(err, "read local branch key during D/F conflict check")
                })?;
                existing_names.push(k.value().2.to_string());
            }
            if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                branch_name,
                existing_names.iter().map(String::as_str),
                Some(branch_name.as_str()),
            ) {
                return Err(StorageBackendError::RefNamespaceConflict {
                    target: branch_name.clone(),
                    conflicting,
                });
            }
        }

        // Enforce D/F namespace exclusivity for `refs/tags/*` inside the same
        // WriteTransaction so `refs/tags/foo` and `refs/tags/foo/bar` cannot
        // both succeed.
        if let (RefKey::Tag { name: tag_name }, Some(_)) = (key, new_target) {
            let full_tag = if tag_name.starts_with("refs/tags/") {
                tag_name.clone()
            } else {
                format!("refs/tags/{tag_name}")
            };
            let mut existing_tags = Vec::new();
            let range = ref_table
                .range((REF_TAG_TAG, "", "")..(REF_TAG_TAG + 1, "", ""))
                .map_err(|err| map_redb_storage_err(err, "scan tags for D/F conflict check"))?;
            for entry in range {
                let (k, _) = entry.map_err(|err| {
                    map_redb_storage_err(err, "read tag key during D/F conflict check")
                })?;
                let stored = k.value().2;
                let normalized = if stored.starts_with("refs/tags/") {
                    stored.to_string()
                } else {
                    format!("refs/tags/{stored}")
                };
                existing_tags.push(normalized);
            }
            if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                &full_tag,
                existing_tags.iter().map(String::as_str),
                Some(full_tag.as_str()),
            ) {
                return Err(StorageBackendError::RefNamespaceConflict {
                    target: full_tag,
                    conflicting,
                });
            }
        }

        // Enforce SY-14 duplicate short/full remote Branch exclusivity inside
        // the same WriteTransaction (non-canonical/Git-invalid Branch names are
        // already rejected up front by `validate_ref_key` before lookup/delete).
        if let (RefKey::RemoteBranch { remote, name }, Some(_)) = (key, new_target) {
            let (short, full) = crate::internal::branch::remote_branch_name_variants(name, remote)
                .map_err(|detail| StorageBackendError::BackendInternal { detail })?;
            let alt = if name == &short {
                full.as_str()
            } else {
                short.as_str()
            };
            if ref_table
                .get((REF_TAG_REMOTE_BRANCH, remote.as_str(), alt))
                .map_err(|err| {
                    map_redb_storage_err(err, "check duplicate short/full remote branch conflict")
                })?
                .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: "SY-14 guard: duplicate short and full remote Branch rows are forbidden in reference"
                        .to_string(),
                });
            }
        }

        // Enforce SY-14 cross-table occupancy & `/` hierarchy exclusivity
        // against `SYMBOLIC_REFERENCE_TABLE` inside the same WriteTransaction.
        if new_target.is_some() {
            check_ref_key_against_symbolic_table_in_wtx(wtx, key)?;
        }

        // Apply reference mutation and advance per-ref generation counter when
        // the stored reference target actually changes.
        let ref_changed = actual.as_ref() != new_target;
        if ref_changed {
            match new_target {
                Some(target) => {
                    let encoded_val = encode_versioned(
                        GIT_REF_CODEC_VERSION,
                        &RefTargetStored {
                            target: target.clone(),
                        },
                    )?;
                    ref_table
                        .insert(encoded_key, encoded_val.as_slice())
                        .map_err(|err| map_redb_storage_err(err, "write reference entry"))?;
                }
                None => {
                    let _ = ref_table
                        .remove(encoded_key)
                        .map_err(|err| map_redb_storage_err(err, "delete reference entry"))?;
                }
            }
        }
        drop(ref_table);
        let final_ref_gen = if ref_changed {
            bump_ref_gen_in_wtx(wtx, key)?
        } else {
            current_ref_gen
        };

        // Delete specific reflog entries atomically inside the same WriteTransaction.
        if let Some((del_ref_name, del_wt, del_ids)) = delete_reflogs
            && !del_ids.is_empty()
        {
            let wt_scope = del_wt.unwrap_or_default();
            let mut idx_table = wtx
                .open_table(REFLOG_BY_REF_INDEX)
                .map_err(|err| map_redb_table_err(err, "open reflog_by_ref index for delete"))?;
            let mut reflog_table = wtx
                .open_table(REFLOG_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reflog table for delete"))?;
            for &raw_id in del_ids {
                if let Ok(id) = u64::try_from(raw_id) {
                    let removed_idx = idx_table
                        .remove((del_ref_name, wt_scope, id))
                        .map_err(|err| {
                            map_redb_storage_err(err, "remove reflog_by_ref index entry")
                        })?
                        .is_some();
                    if removed_idx {
                        let _ = reflog_table.remove(id).map_err(|err| {
                            map_redb_storage_err(err, "remove reflog primary row")
                        })?;
                    }
                }
            }
        }

        // Append reflog entries atomically inside the same WriteTransaction.
        let mut written_reflog_ids = Vec::with_capacity(reflogs.len());
        if !reflogs.is_empty() {
            let marker = encode_versioned(GIT_REFLOG_INDEX_CODEC_VERSION, &ReflogIndexMarker)?;
            let mut reflog_table = wtx
                .open_table(REFLOG_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reflog table for write"))?;
            let mut idx_table = wtx
                .open_table(REFLOG_BY_REF_INDEX)
                .map_err(|err| map_redb_table_err(err, "open reflog_by_ref index"))?;
            for entry in reflogs {
                let id = next_reflog_id(wtx)?;
                let id_i64 =
                    i64::try_from(id).map_err(|_| StorageBackendError::BackendInternal {
                        detail: "reflog id overflowed i64".to_string(),
                    })?;
                let wt_scope = entry.worktree_id.clone().unwrap_or_default();
                let ref_name_idx = entry.ref_name.clone();
                let encoded = encode_versioned(
                    GIT_REFLOG_CODEC_VERSION,
                    &ReflogStoredRow {
                        ref_name: entry.ref_name.clone(),
                        old_oid: entry.old_oid.clone(),
                        new_oid: entry.new_oid.clone(),
                        timestamp: entry.timestamp,
                        committer_name: entry.committer_name.clone(),
                        committer_email: entry.committer_email.clone(),
                        action: entry.action.clone(),
                        message: entry.message.clone(),
                        worktree_id: entry.worktree_id.clone(),
                    },
                )?;
                reflog_table
                    .insert(id, encoded.as_slice())
                    .map_err(|err| map_redb_storage_err(err, "insert reflog entry"))?;
                idx_table
                    .insert(
                        (ref_name_idx.as_str(), wt_scope.as_str(), id),
                        marker.as_slice(),
                    )
                    .map_err(|err| map_redb_storage_err(err, "insert reflog_by_ref index"))?;
                written_reflog_ids.push(id_i64);
            }
        }

        // Atomically bind `agent_bridge_publication` inside the same WriteTransaction.
        if let Some(pub_rec) = publication {
            let mut pub_table = wtx.open_table(BRIDGE_PUBLICATION_TABLE).map_err(|err| {
                map_redb_table_err(err, "open agent_bridge_publication table for write")
            })?;
            let existing = match pub_table
                .get(pub_rec.operation_id.as_str())
                .map_err(|err| map_redb_storage_err(err, "read agent_bridge_publication"))?
            {
                Some(guard) => Some(decode_bridge_pub_row(
                    pub_rec.operation_id.clone(),
                    guard.value(),
                )?),
                None => None,
            };
            if let Some(prev) = existing
                && prev.commit_oid != pub_rec.commit_oid
            {
                return Err(StorageBackendError::BackendInternal {
                    detail:
                        "bridge operation is already bound to a different commit; refusing to publish"
                            .to_string(),
                });
            }
            let encoded = encode_versioned(
                GIT_BRIDGE_PUB_CODEC_VERSION,
                &BridgePublicationStoredRow {
                    commit_oid: pub_rec.commit_oid.clone(),
                    phase: pub_rec.phase,
                },
            )?;
            pub_table
                .insert(pub_rec.operation_id.as_str(), encoded.as_slice())
                .map_err(|err| {
                    map_redb_storage_err(err, "insert agent_bridge_publication entry")
                })?;
        }

        Ok((
            true,
            RefCasOutcome::Applied {
                previous: actual,
                current: new_target.cloned(),
            },
            written_reflog_ids,
            Some(final_ref_gen),
        ))
    }

    async fn run_read<T, F>(&self, op: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&ReadTransaction) -> StorageResult<T> + Send + 'static,
    {
        #[cfg(all(test, feature = "test-bridge-hooks"))]
        if self.candidate_kind.is_some() {
            let db = self.writable_db()?;
            return tokio::task::spawn_blocking(move || op(&candidate::snapshot(&db)?))
                .await
                .map_err(|_| invalid_namespace_state())?;
        }
        let handle = self.handle.clone();
        tokio::task::spawn_blocking(move || {
            let rtx = match &handle {
                RedbGitHandle::ReadWrite(db) => {
                    begin_checked_read(db.as_ref(), DatabaseRole::Repository)?
                }
                RedbGitHandle::ReadOnly(db) => {
                    begin_checked_read(db.as_ref(), DatabaseRole::Repository)?
                }
            };
            let _ = verify_required_tables_read(&rtx)?;
            op(&rtx)
        })
        .await
        .map_err(|err| StorageBackendError::BackendInternal {
            detail: format!("redb git read task failed: {err}"),
        })?
    }

    async fn run_write_conditional<T, F>(&self, op: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&WriteTransaction) -> StorageResult<(bool, T)> + Send + 'static,
    {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum CancelState {
            Pending,
            Cancelled,
            Committing,
        }

        struct CancelOnDrop {
            state: Arc<Mutex<CancelState>>,
            armed: bool,
        }

        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                if self.armed
                    && let Ok(mut guard) = self.state.lock()
                    && *guard == CancelState::Pending
                {
                    *guard = CancelState::Cancelled;
                }
            }
        }

        let db = self.writable_db()?;
        let timeout = self.write_timeout;
        let state = Arc::new(Mutex::new(CancelState::Pending));
        let mut guard = CancelOnDrop {
            state: Arc::clone(&state),
            armed: true,
        };
        let worker_state = Arc::clone(&state);

        #[cfg(all(test, feature = "test-bridge-hooks"))]
        let isolated = self.candidate_kind.is_some();
        let result = tokio::task::spawn_blocking(move || {
            let is_cancelled = || -> bool {
                worker_state
                    .lock()
                    .map(|s| *s == CancelState::Cancelled)
                    .unwrap_or(true)
            };
            if is_cancelled() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "redb git write cancelled before starting".to_string(),
                });
            }
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            let wtx = if isolated {
                candidate::begin(&db, timeout)?
            } else {
                begin_git_write(&db, timeout)?
            };
            #[cfg(not(all(test, feature = "test-bridge-hooks")))]
            let wtx = begin_git_write(&db, timeout)?;
            if is_cancelled() {
                drop(wtx);
                return Err(StorageBackendError::BackendInternal {
                    detail: "redb git write cancelled after acquiring write lock".to_string(),
                });
            }
            let (should_commit, value) = op(&wtx)?;
            if !should_commit {
                drop(wtx);
                return Ok(value);
            }
            {
                let mut st =
                    worker_state
                        .lock()
                        .map_err(|_| StorageBackendError::BackendInternal {
                            detail: "redb git write cancellation state poisoned".to_string(),
                        })?;
                if *st == CancelState::Cancelled {
                    drop(wtx);
                    return Err(StorageBackendError::BackendInternal {
                        detail: "redb git write cancelled before commit".to_string(),
                    });
                }
                *st = CancelState::Committing;
            }
            wtx.commit()
                .map_err(|err| map_redb_commit_err(err, "commit redb git write transaction"))?;
            Ok(value)
        })
        .await
        .map_err(|err| StorageBackendError::BackendInternal {
            detail: format!("redb git write task failed: {err}"),
        })?;

        guard.armed = false;
        result
    }

    async fn update_ref_cas_inner(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        reflogs: &[ReflogWrite],
        publication: Option<&BridgePublicationRecord>,
        abort_before_commit_for_test: bool,
    ) -> StorageResult<RefCasOutcome> {
        validate_ref_key(key)?;
        if let Some(exp) = expected {
            validate_ref_target(key, exp)?;
        }
        if let Some(new_t) = new_target {
            validate_ref_target(key, new_t)?;
        }
        validate_reflog_writes_for_key(key, reflogs)?;
        if let Some(pub_rec) = publication {
            validate_bridge_publication_binding(key, expected, new_target, pub_rec)?;
        }

        let key_owned = key.clone();
        let expected_owned = expected.cloned();
        let new_target_owned = new_target.cloned();
        let reflogs_owned = reflogs.to_vec();
        let publication_owned = publication.cloned();

        self.run_write_conditional(move |wtx| {
            let (applied, outcome) = Self::apply_ref_cas_in_wtx(
                wtx,
                &key_owned,
                expected_owned.as_ref(),
                new_target_owned.as_ref(),
                &reflogs_owned,
                publication_owned.as_ref(),
            )?;
            if !applied {
                return Ok((false, outcome));
            }
            if abort_before_commit_for_test {
                return Err(StorageBackendError::BackendInternal {
                    detail: "injected pre-commit abort for rollback verification".to_string(),
                });
            }
            Ok((true, outcome))
        })
        .await
    }

    #[cfg(all(test, feature = "storage-sqlite"))]
    pub(crate) async fn update_ref_cas_with_bridge_publication_abort_before_commit_for_test(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        reflogs: &[ReflogWrite],
        publication: &BridgePublicationRecord,
    ) -> StorageResult<RefCasOutcome> {
        self.update_ref_cas_inner(key, expected, new_target, reflogs, Some(publication), true)
            .await
    }

    /// Construct a genuine RB-04-format 5-table `git.redb` (pre-RB-04b schema)
    /// containing one seeded `main` branch and reflog row, or a corrupt 6-table
    /// partial-schema variant when `add_corrupt_partial_object_index` is `true`.
    #[cfg(all(test, feature = "storage-sqlite"))]
    pub(crate) fn create_legacy_rb04_five_table_store_for_test(
        path: impl AsRef<Path>,
        seed_oid: &str,
        add_corrupt_partial_object_index: bool,
    ) -> StorageResult<()> {
        let db = create_redb_writable(
            path.as_ref(),
            DatabaseRole::Repository,
            RedbRepairContext::WriteCommand,
        )?;
        let wtx =
            begin_write_bounded_blocking(&db, DatabaseRole::Repository, DEFAULT_GIT_WRITE_TIMEOUT)?;
        init_meta_schema(&wtx, DatabaseRole::Repository)?;

        let mut ref_table = wtx
            .open_table(REFERENCE_TABLE)
            .map_err(|err| map_redb_table_err(err, "seed legacy reference table"))?;
        let branch_key = RefKey::LocalBranch {
            name: "main".to_string(),
        };
        let target_bytes = encode_versioned(
            GIT_REF_CODEC_VERSION,
            &RefTargetStored {
                target: RefTarget::Direct(seed_oid.to_string()),
            },
        )?;
        ref_table
            .insert(encode_ref_key(&branch_key), target_bytes.as_slice())
            .map_err(|err| map_redb_storage_err(err, "insert legacy main branch"))?;
        drop(ref_table);

        let mut reflog_table = wtx
            .open_table(REFLOG_TABLE)
            .map_err(|err| map_redb_table_err(err, "seed legacy reflog table"))?;
        let reflog_bytes = encode_versioned(
            GIT_REFLOG_CODEC_VERSION,
            &ReflogStoredRow {
                ref_name: "refs/heads/main".to_string(),
                old_oid: "0".repeat(40),
                new_oid: seed_oid.to_string(),
                timestamp: 1_795_360_001,
                committer_name: "Legacy Author".to_string(),
                committer_email: "legacy@example.com".to_string(),
                action: "commit".to_string(),
                message: "rb04 legacy commit".to_string(),
                worktree_id: None,
            },
        )?;
        reflog_table
            .insert(1u64, reflog_bytes.as_slice())
            .map_err(|err| map_redb_storage_err(err, "insert legacy reflog"))?;
        drop(reflog_table);

        let mut idx_table = wtx
            .open_table(REFLOG_BY_REF_INDEX)
            .map_err(|err| map_redb_table_err(err, "seed legacy reflog index"))?;
        let marker = encode_versioned(GIT_REFLOG_INDEX_CODEC_VERSION, &ReflogIndexMarker)?;
        idx_table
            .insert(("refs/heads/main", "", 1u64), marker.as_slice())
            .map_err(|err| map_redb_storage_err(err, "insert legacy reflog index"))?;
        drop(idx_table);

        let _ = wtx
            .open_table(BRIDGE_PUBLICATION_TABLE)
            .map_err(|err| map_redb_table_err(err, "seed legacy bridge table"))?;
        let mut seq_table = wtx
            .open_table(GIT_SEQ_TABLE)
            .map_err(|err| map_redb_table_err(err, "seed legacy sequence table"))?;
        let one = encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id: 1 })?;
        seq_table
            .insert(SEQ_KEY_REFLOG, one.as_slice())
            .map_err(|err| map_redb_storage_err(err, "seed legacy reflog sequence"))?;
        drop(seq_table);

        if add_corrupt_partial_object_index {
            let _ = wtx
                .open_table(OBJECT_INDEX_TABLE)
                .map_err(|err| map_redb_table_err(err, "seed partial object_index table"))?;
        }

        wtx.commit()
            .map_err(|err| map_redb_commit_err(err, "commit legacy RB-04 fixture"))?;
        Ok(())
    }

    async fn upsert_object_index_batch_inner(
        &self,
        records: &[ObjectIndexRecord],
        pack_override: Option<Option<&str>>,
    ) -> StorageResult<()> {
        for rec in records {
            validate_object_index_record(rec)?;
        }
        if let Some(Some(pack_id)) = pack_override {
            validate_non_empty_identifier(pack_id, "object_by_pack pack_id")?;
        }
        if records.is_empty() {
            // Still enforce writable check even on empty batch.
            let _ = self.writable_db()?;
            return Ok(());
        }

        let records_owned = records.to_vec();
        let pack_override_owned = pack_override.map(|opt| opt.map(str::to_string));

        self.run_write_conditional(move |wtx| {
            // Step 1: enforce the `object_obliteration` write fence across the
            // entire batch BEFORE mutating any table so rejection is atomic.
            {
                let ob_table = wtx.open_table(OBJECT_OBLITERATION_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open object_obliteration table for write fence")
                })?;
                let mut checked = HashSet::with_capacity(records_owned.len());
                for rec in &records_owned {
                    if checked.insert(rec.o_id.as_str())
                        && let Some(tomb) = lookup_obliteration_in_table(&ob_table, &rec.o_id)?
                    {
                        return Err(obliteration_fenced_write_error(tomb.state));
                    }
                }
            }

            let mut obj_table = wtx
                .open_table(OBJECT_INDEX_TABLE)
                .map_err(|err| map_redb_table_err(err, "open object_index table for write"))?;
            let mut pack_table = wtx
                .open_table(OBJECT_BY_PACK_TABLE)
                .map_err(|err| map_redb_table_err(err, "open object_by_pack index for write"))?;
            let pack_marker =
                encode_versioned(GIT_OBJECT_BY_PACK_CODEC_VERSION, &ObjectByPackMarker)?;

            for rec in records_owned {
                let existing = match obj_table
                    .get((rec.repo_id.as_str(), rec.o_id.as_str()))
                    .map_err(|err| map_redb_storage_err(err, "read object_index entry"))?
                {
                    Some(guard) => Some(decode_object_index_row(guard.value())?),
                    None => None,
                };

                let (old_pack_id, next_row) = match existing {
                    Some(prev) => {
                        let old_pack = prev.pack_id.clone();
                        let next_pack = match &pack_override_owned {
                            Some(override_val) => override_val.clone(),
                            None => prev.pack_id,
                        };
                        let (o_type, o_size, is_synced) =
                            if should_promote_object_index_type(&prev.o_type, &rec.o_type) {
                                (rec.o_type, rec.o_size, false)
                            } else {
                                (prev.o_type, prev.o_size, prev.is_synced)
                            };
                        (
                            old_pack,
                            ObjectIndexStoredRow {
                                o_type,
                                o_size,
                                created_at: prev.created_at,
                                is_synced,
                                pack_id: next_pack,
                            },
                        )
                    }
                    None => {
                        let next_pack = match &pack_override_owned {
                            Some(override_val) => override_val.clone(),
                            None => None,
                        };
                        (
                            None,
                            ObjectIndexStoredRow {
                                o_type: rec.o_type,
                                o_size: rec.o_size,
                                created_at: rec.created_at,
                                is_synced: rec.is_synced,
                                pack_id: next_pack,
                            },
                        )
                    }
                };

                if old_pack_id != next_row.pack_id {
                    if let Some(old_pack) = old_pack_id.as_deref() {
                        let _ = pack_table
                            .remove((old_pack, rec.repo_id.as_str(), rec.o_id.as_str()))
                            .map_err(|err| {
                                map_redb_storage_err(err, "remove stale object_by_pack entry")
                            })?;
                    }
                    if let Some(new_pack) = next_row.pack_id.as_deref() {
                        pack_table
                            .insert(
                                (new_pack, rec.repo_id.as_str(), rec.o_id.as_str()),
                                pack_marker.as_slice(),
                            )
                            .map_err(|err| {
                                map_redb_storage_err(err, "insert object_by_pack entry")
                            })?;
                    }
                }

                let encoded = encode_versioned(GIT_OBJECT_INDEX_CODEC_VERSION, &next_row)?;
                obj_table
                    .insert(
                        (rec.repo_id.as_str(), rec.o_id.as_str()),
                        encoded.as_slice(),
                    )
                    .map_err(|err| map_redb_storage_err(err, "upsert object_index entry"))?;
            }

            Ok((true, ()))
        })
        .await
    }

    /// Atomically upsert `object_index` records together with same-transaction
    /// `OBJECT_BY_PACK` secondary index maintenance (`RB-04b`).
    ///
    /// Pass `Some(pack_id)` to bind/rebind every object in `records` to `pack_id`,
    /// or `None` to clear their pack binding (loose objects), removing any stale
    /// `(old_pack_id, repo_id, o_id)` index rows inside the same `WriteTransaction`.
    pub async fn upsert_object_index_batch_with_pack(
        &self,
        records: &[ObjectIndexRecord],
        pack_id: Option<&str>,
    ) -> StorageResult<()> {
        self.upsert_object_index_batch_inner(records, Some(pack_id))
            .await
    }

    /// List live `object_index` records indexed under `pack_id` via the
    /// same-transaction `OBJECT_BY_PACK` secondary index (`RB-04b`), optionally
    /// scoped to `repo_id` and excluding any OID fenced by `object_obliteration`.
    pub async fn list_object_index_by_pack(
        &self,
        pack_id: &str,
        repo_id: Option<&str>,
    ) -> StorageResult<Vec<ObjectIndexRecord>> {
        validate_non_empty_identifier(pack_id, "object_by_pack pack_id")?;
        if let Some(rid) = repo_id {
            validate_non_empty_identifier(rid, "object_index repo_id")?;
        }
        let pack_owned = pack_id.to_string();
        let repo_owned = repo_id.map(str::to_string);

        self.run_read(move |rtx| {
            let Some(pack_table) =
                open_optional_read_table(rtx, OBJECT_BY_PACK_TABLE, "open object_by_pack index")?
            else {
                return Ok(Vec::new());
            };
            let Some(obj_table) =
                open_optional_read_table(rtx, OBJECT_INDEX_TABLE, "open object_index table")?
            else {
                return Ok(Vec::new());
            };
            let Some(ob_table) = open_optional_read_table(
                rtx,
                OBJECT_OBLITERATION_TABLE,
                "open object_obliteration table",
            )?
            else {
                return Ok(Vec::new());
            };

            let start_repo = repo_owned.as_deref().unwrap_or("");
            let range = pack_table
                .range((pack_owned.as_str(), start_repo, "")..)
                .map_err(|err| map_redb_storage_err(err, "range scan object_by_pack"))?;
            let mut out = Vec::new();
            for entry in range {
                let (k, _) =
                    entry.map_err(|err| map_redb_storage_err(err, "read object_by_pack entry"))?;
                let (found_pack, found_repo, found_oid) = k.value();
                if found_pack != pack_owned {
                    break;
                }
                if let Some(expected_repo) = repo_owned.as_deref()
                    && found_repo != expected_repo
                {
                    break;
                }
                if lookup_obliteration_in_table(&ob_table, found_oid)?.is_some() {
                    continue;
                }
                let row_guard = obj_table
                    .get((found_repo, found_oid))
                    .map_err(|err| {
                        map_redb_storage_err(err, "read object_index via object_by_pack")
                    })?
                    .ok_or_else(|| StorageBackendError::BackendInternal {
                        detail: "object_by_pack index references missing object_index primary row"
                            .to_string(),
                    })?;
                let stored = decode_object_index_row(row_guard.value())?;
                out.push(object_index_record_from_stored(
                    found_repo.to_string(),
                    found_oid.to_string(),
                    stored,
                ));
            }
            Ok(out)
        })
        .await
    }

    fn run_checked_read_sync<T>(
        &self,
        op: impl FnOnce(&ReadTransaction) -> StorageResult<T>,
    ) -> StorageResult<T> {
        let rtx = match &self.handle {
            RedbGitHandle::ReadWrite(db) => {
                begin_checked_read(db.as_ref(), DatabaseRole::Repository)?
            }
            RedbGitHandle::ReadOnly(db) => {
                begin_checked_read(db.as_ref(), DatabaseRole::Repository)?
            }
        };
        let _ = verify_required_tables_read(&rtx)?;
        op(&rtx)
    }

    /// Synchronously list local branch names (excluding custom `refs/...` entries) matching
    /// `prefix` using a bounded B-tree range scan with cooperative deadline checks.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_local_branches_prefix_bounded_sync(
        &self,
        prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<Vec<String>>> {
        self.run_checked_read_sync(|rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            scan_local_branches_bounded(&table, prefix, limit, deadline)
        })
    }

    /// Synchronously list short tag names matching `prefix` using bounded B-tree range scans
    /// across both bare and `refs/tags/`-prefixed rows with cooperative deadline checks.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_tags_prefix_bounded_sync(
        &self,
        prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<Vec<String>>> {
        self.run_checked_read_sync(|rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            scan_tags_bounded(&table, prefix, limit, deadline)
        })
    }

    /// Synchronously list `(remote, short_branch)` remote-tracking pairs whose `<remote>/<short>`
    /// starts with `qual_prefix`, using bounded B-tree range scans and cooperative deadline checks.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_remote_branches_qualified_bounded_sync(
        &self,
        qual_prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<Vec<(String, String)>>> {
        self.run_checked_read_sync(|rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            scan_remote_branches_qualified_bounded(&table, qual_prefix, limit, deadline)
        })
    }

    /// Synchronously list cached remote-tracking branch short names for a single `remote`
    /// matching `prefix`, using bounded B-tree range scans and cooperative deadline checks.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_remote_branches_for_remote_bounded_sync(
        &self,
        remote: &str,
        prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<Vec<String>>> {
        self.run_checked_read_sync(|rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            Ok(
                scan_remote_branches_for_remote_bounded(&table, remote, prefix, limit, deadline)?
                    .map(|(branches, _)| branches),
            )
        })
    }

    /// Synchronously list `(short_branch, sole_remote)` DWIM remote-tracking branches matching
    /// `prefix` that exist on exactly one remote, using remote-jumping B-tree seeks and
    /// point-lookup collision verification for any remote whose scan hit its bound.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_unique_dwim_remote_branches_bounded_sync(
        &self,
        prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<Vec<(String, String)>>> {
        self.run_checked_read_sync(|rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            scan_unique_dwim_remote_branches_bounded(&table, prefix, limit, deadline)
        })
    }

    /// Synchronously list local branches and tags matching `prefix` inside a single checked
    /// read transaction with bounded B-tree range scans and cooperative deadline checks.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_local_branches_and_tags_bounded_sync(
        &self,
        prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<(Vec<String>, Vec<String>)>> {
        self.run_checked_read_sync(|rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            let Some(branches) = scan_local_branches_bounded(&table, prefix, limit, deadline)?
            else {
                return Ok(None);
            };
            let Some(tags) = scan_tags_bounded(&table, prefix, limit, deadline)? else {
                return Ok(None);
            };
            Ok(Some((branches, tags)))
        })
    }

    /// Synchronously list distinct notes reference names from `NOTES_TABLE` matching `prefix`
    /// by jumping between distinct `notes_ref` B-tree key prefixes (O(limit * log N)).
    ///
    /// When `prefix` starts with `"refs/"`, emits full canonical `notes_ref` names.
    /// Otherwise normalizes canonical `"refs/notes/<short>"` names to `<short>` BEFORE
    /// deduplicating and capping across both the canonical `"refs/notes/"` namespace and any
    /// bare non-canonical ranges, so bare/canonical aliases or a saturated canonical prefix can
    /// never crowd out valid lower-sorting bare or later distinct candidates.
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn list_distinct_notes_refs_bounded_sync(
        &self,
        prefix: &str,
        limit: usize,
        deadline: Instant,
    ) -> StorageResult<Option<Vec<String>>> {
        if limit == 0 {
            return Ok(Some(Vec::new()));
        }
        let want_full = prefix.starts_with("refs/");
        self.run_checked_read_sync(|rtx| {
            let table = match rtx.open_table(NOTES_TABLE) {
                Ok(t) => t,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Some(Vec::new())),
                Err(err) => return Err(map_redb_table_err(err, "open notes table")),
            };
            // Each stream is already sorted ascending by its emitted candidate value:
            // - Canonical `"refs/notes/<short>"` rows sort ascending by `<short>`.
            // - Bare rows `< "refs/notes/"` sort ascending by `<short>`.
            // - Bare rows `>= "refs/notes0"` sort ascending by `<short>`.
            // Collecting up to `limit` distinct normalized candidates independently from each
            // stream and merging in a `BTreeSet` before taking `limit` guarantees that every
            // member of the global top-`limit` distinct candidates is included.
            let jump_range = |pfx: &str,
                              start_key: &str,
                              end_exclusive: Option<&str>,
                              strip_canonical_prefix: bool,
                              out: &mut BTreeSet<String>|
             -> StorageResult<Option<()>> {
                let mut cursor: Option<String> = None;
                let mut collected_in_range = 0usize;
                while collected_in_range < limit {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    let next_ref = match cursor.as_deref() {
                        None => {
                            let mut iter = table
                                .range((start_key, "")..)
                                .map_err(|err| map_redb_storage_err(err, "range notes table"))?;
                            match iter.next() {
                                Some(entry) => {
                                    let (k, _) = entry.map_err(|err| {
                                        map_redb_storage_err(err, "read notes table entry")
                                    })?;
                                    Some(k.value().0.to_string())
                                }
                                None => None,
                            }
                        }
                        Some(prev) => {
                            let start = format!("{prev}\0");
                            let mut iter = table
                                .range((start.as_str(), "")..)
                                .map_err(|err| map_redb_storage_err(err, "jump notes table"))?;
                            match iter.next() {
                                Some(entry) => {
                                    let (k, _) = entry.map_err(|err| {
                                        map_redb_storage_err(err, "read jumped notes table entry")
                                    })?;
                                    Some(k.value().0.to_string())
                                }
                                None => None,
                            }
                        }
                    };
                    let Some(notes_ref) = next_ref else {
                        break;
                    };
                    if let Some(upper) = end_exclusive
                        && notes_ref.as_str() >= upper
                    {
                        break;
                    }
                    if !pfx.is_empty() && !notes_ref.starts_with(pfx) {
                        break;
                    }
                    cursor = Some(notes_ref.clone());
                    let emitted = if strip_canonical_prefix {
                        notes_ref
                            .strip_prefix("refs/notes/")
                            .unwrap_or(&notes_ref)
                            .to_string()
                    } else {
                        notes_ref
                    };
                    out.insert(emitted);
                    collected_in_range += 1;
                }
                Ok(Some(()))
            };

            let mut out = BTreeSet::new();
            if want_full {
                if jump_range(prefix, prefix, None, false, &mut out)?.is_none() {
                    return Ok(None);
                }
            } else {
                // Stream 1: canonical `refs/notes/<prefix>...` normalized to `<short>`.
                let canonical = format!("refs/notes/{prefix}");
                if jump_range(&canonical, &canonical, Some("refs/notes0"), true, &mut out)?
                    .is_none()
                {
                    return Ok(None);
                }
                // Streams 2 & 3: bare non-canonical rows matching `prefix`, skipping the
                // canonical ASCII interval `["refs/notes/", "refs/notes0")` in O(log N)
                // whenever `prefix` is empty or overlaps `"refs/notes/"`.
                if "refs/notes/".starts_with(prefix) {
                    if jump_range(prefix, prefix, Some("refs/notes/"), false, &mut out)?.is_none() {
                        return Ok(None);
                    }
                    if jump_range(prefix, "refs/notes0", None, false, &mut out)?.is_none() {
                        return Ok(None);
                    }
                } else if jump_range(prefix, prefix, None, false, &mut out)?.is_none() {
                    return Ok(None);
                }
            }
            Ok(Some(out.into_iter().take(limit).collect()))
        })
    }

    /// Synchronously load a bounded completion snapshot of refs and symbolic refs inside a single
    /// checked read transaction with B-tree range scans and cooperative deadline checks.
    ///
    /// Returns `Ok(None)` if `deadline` expires before the bounded scan completes.
    pub fn load_completion_refs_snapshot_bounded_sync(
        &self,
        query: &RedbCompletionRefsQuery<'_>,
        deadline: Instant,
    ) -> StorageResult<Option<RedbCompletionRefsSnapshot>> {
        self.run_checked_read_sync(|rtx| {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            let mut snap = RedbCompletionRefsSnapshot::default();

            let head_key = RefKey::LocalHead {
                worktree_id: query.worktree_id.map(str::to_string),
            };
            snap.has_head = table
                .get(encode_ref_key(&head_key))
                .map_err(|err| map_redb_storage_err(err, "lookup local HEAD"))?
                .is_some();

            if let Some(pfx) = query.branch_prefix {
                let Some(branches) =
                    scan_local_branches_bounded(&table, pfx, query.ref_limit, deadline)?
                else {
                    return Ok(None);
                };
                snap.local_branches = branches;
            }
            if let Some(pfx) = query.tag_prefix {
                let Some(tags) = scan_tags_bounded(&table, pfx, query.ref_limit, deadline)? else {
                    return Ok(None);
                };
                snap.tags = tags;
            }
            if let Some(pfx) = query.remote_prefix {
                let Some(remotes) =
                    scan_remote_branches_qualified_bounded(&table, pfx, query.ref_limit, deadline)?
                else {
                    return Ok(None);
                };
                snap.remote_branches = remotes;
            }
            let Some(remote_heads) = scan_remote_heads_bounded(&table, query.aux_limit, deadline)?
            else {
                return Ok(None);
            };
            snap.remote_heads = remote_heads;

            let Some(custom_refs) =
                scan_custom_refs_bounded(&table, query.custom_prefix, query.aux_limit, deadline)?
            else {
                return Ok(None);
            };
            snap.custom_refs = custom_refs;

            let Some(symbolic_refs) = scan_symbolic_refs_bounded(
                rtx,
                query.worktree_id.unwrap_or(""),
                query.symbolic_prefix,
                query.aux_limit,
                deadline,
            )?
            else {
                return Ok(None);
            };
            snap.symbolic_refs = symbolic_refs;

            Ok(Some(snap))
        })
    }
}

/// Bounded prefix-scoped query parameters for
/// [`RedbGitStore::load_completion_refs_snapshot_bounded_sync`].
#[derive(Debug, Clone, Copy)]
pub struct RedbCompletionRefsQuery<'a> {
    pub worktree_id: Option<&'a str>,
    pub branch_prefix: Option<&'a str>,
    pub tag_prefix: Option<&'a str>,
    pub remote_prefix: Option<&'a str>,
    pub custom_prefix: Option<&'a str>,
    pub symbolic_prefix: Option<&'a str>,
    pub ref_limit: usize,
    pub aux_limit: usize,
}

/// Bounded read-only snapshot of Git references collected from `git.redb` for shell completion.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RedbCompletionRefsSnapshot {
    pub has_head: bool,
    pub local_branches: Vec<String>,
    pub tags: Vec<String>,
    pub remote_branches: Vec<(String, String)>,
    pub remote_heads: Vec<String>,
    pub custom_refs: Vec<String>,
    pub symbolic_refs: Vec<String>,
}

fn normalize_remote_branch_short_ref(remote: &str, raw_name: &str) -> String {
    let legacy_prefix = format!("refs/remotes/{remote}/");
    raw_name
        .strip_prefix(&legacy_prefix)
        .unwrap_or(raw_name)
        .to_string()
}

fn scan_local_branches_bounded<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    table: &T,
    prefix: &str,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<String>>> {
    if limit == 0 || prefix.starts_with("refs/") {
        return Ok(Some(Vec::new()));
    }
    let mut out = Vec::with_capacity(limit.min(64));
    // ASCII `'/' == 0x2f`, `'0' == 0x30`, so `"refs/"..="refs/..."` lies strictly in
    // `["refs/", "refs0")`. Splitting around that interval skips any number of custom
    // `refs/...` rows in O(log N) time.
    if "refs/".starts_with(prefix) {
        let iter1 = table
            .range((REF_TAG_LOCAL_BRANCH, "", prefix)..(REF_TAG_LOCAL_BRANCH, "", "refs/"))
            .map_err(|err| map_redb_storage_err(err, "range local branches before refs/"))?;
        for entry in iter1 {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read local branch key"))?;
            let (_, _, name) = k.value();
            if !name.starts_with(prefix) {
                break;
            }
            out.push(name.to_string());
            if out.len() >= limit {
                return Ok(Some(out));
            }
        }
        let iter2 = table
            .range((REF_TAG_LOCAL_BRANCH, "", "refs0")..(REF_TAG_REMOTE_BRANCH, "", ""))
            .map_err(|err| map_redb_storage_err(err, "range local branches after refs/"))?;
        for entry in iter2 {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read local branch key"))?;
            let (_, _, name) = k.value();
            if !name.starts_with(prefix) {
                break;
            }
            out.push(name.to_string());
            if out.len() >= limit {
                break;
            }
        }
    } else {
        let iter = table
            .range((REF_TAG_LOCAL_BRANCH, "", prefix)..(REF_TAG_REMOTE_BRANCH, "", ""))
            .map_err(|err| map_redb_storage_err(err, "range local branches"))?;
        for entry in iter {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read local branch key"))?;
            let (_, _, name) = k.value();
            if !name.starts_with(prefix) {
                break;
            }
            out.push(name.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(Some(out))
}

fn scan_tags_bounded<T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>>(
    table: &T,
    tag_prefix: &str,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<String>>> {
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    let tag_upper = REF_TAG_TAG + 1;
    let mut set = BTreeSet::new();

    // Stream 1: canonical `refs/tags/<tag_prefix>...` rows, normalized by stripping
    // `"refs/tags/"`, independently capped at `limit` before merging with bare rows.
    let full_pfx = format!("refs/tags/{tag_prefix}");
    let mut canonical_seen = 0usize;
    let iter_full = table
        .range((REF_TAG_TAG, "", full_pfx.as_str())..(REF_TAG_TAG, "", "refs/tags0"))
        .map_err(|err| map_redb_storage_err(err, "range canonical refs/tags/"))?;
    for entry in iter_full {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read canonical tag key"))?;
        let (_, _, name) = k.value();
        if !name.starts_with(&full_pfx) {
            break;
        }
        let short = name.strip_prefix("refs/tags/").unwrap_or(name);
        set.insert(short.to_string());
        canonical_seen += 1;
        if canonical_seen >= limit {
            break;
        }
    }

    // Streams 2 & 3: bare non-canonical tag rows matching `tag_prefix`, independently
    // capped at `limit` (tracked separately from `set.len()` so canonical saturation
    // never suppresses lower-sorting bare tags after normalization).
    if !tag_prefix.starts_with("refs/tags/") {
        let mut bare_seen = 0usize;
        if "refs/tags/".starts_with(tag_prefix) {
            let iter_before = table
                .range((REF_TAG_TAG, "", tag_prefix)..(REF_TAG_TAG, "", "refs/tags/"))
                .map_err(|err| map_redb_storage_err(err, "range short tags before refs/tags/"))?;
            for entry in iter_before {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read tag key"))?;
                let (_, _, name) = k.value();
                if !name.starts_with(tag_prefix) {
                    break;
                }
                set.insert(name.to_string());
                bare_seen += 1;
                if bare_seen >= limit {
                    break;
                }
            }
            if bare_seen < limit {
                let iter_after = table
                    .range((REF_TAG_TAG, "", "refs/tags0")..(tag_upper, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "range short tags after refs/tags/")
                    })?;
                for entry in iter_after {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read tag key"))?;
                    let (_, _, name) = k.value();
                    if !name.starts_with(tag_prefix) {
                        break;
                    }
                    set.insert(name.to_string());
                    bare_seen += 1;
                    if bare_seen >= limit {
                        break;
                    }
                }
            }
        } else {
            let iter = table
                .range((REF_TAG_TAG, "", tag_prefix)..(tag_upper, "", ""))
                .map_err(|err| map_redb_storage_err(err, "range short tags"))?;
            for entry in iter {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read tag key"))?;
                let (_, _, name) = k.value();
                if !name.starts_with(tag_prefix) {
                    break;
                }
                set.insert(name.to_string());
                bare_seen += 1;
                if bare_seen >= limit {
                    break;
                }
            }
        }
    }

    Ok(Some(set.into_iter().take(limit).collect()))
}

fn scan_remote_branches_for_remote_bounded<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    table: &T,
    remote: &str,
    branch_prefix: &str,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<(Vec<String>, bool)>> {
    if limit == 0 {
        return Ok(Some((Vec::new(), false)));
    }
    let mut set = BTreeSet::new();
    let mut truncated = false;
    let legacy_root = format!("refs/remotes/{remote}/");
    let legacy_root_end = format!("refs/remotes/{remote}0");

    // Stream 1: legacy/canonical `refs/remotes/<remote>/<branch_prefix>...` rows,
    // independently bounded to `limit` before merging with bare rows.
    let full_pfx = format!("{legacy_root}{branch_prefix}");
    let iter_full = table
        .range(
            (REF_TAG_REMOTE_BRANCH, remote, full_pfx.as_str())
                ..(REF_TAG_REMOTE_BRANCH, remote, legacy_root_end.as_str()),
        )
        .map_err(|err| map_redb_storage_err(err, "range legacy remote branches"))?;
    for (canonical_seen, entry) in iter_full.enumerate() {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read legacy remote branch"))?;
        let (_, r, name) = k.value();
        if r != remote || !name.starts_with(&full_pfx) {
            break;
        }
        if canonical_seen >= limit {
            truncated = true;
            break;
        }
        let short = normalize_remote_branch_short_ref(r, name);
        set.insert(short);
    }

    // Streams 2 & 3: bare short remote branch names for `remote`, independently
    // bounded to `limit` so canonical saturation never hides lower-sorting bare rows.
    if !branch_prefix.starts_with(&legacy_root) {
        let mut bare_seen = 0usize;
        let mut bare_truncated = false;
        if legacy_root.starts_with(branch_prefix) {
            let iter1 = table
                .range(
                    (REF_TAG_REMOTE_BRANCH, remote, branch_prefix)
                        ..(REF_TAG_REMOTE_BRANCH, remote, legacy_root.as_str()),
                )
                .map_err(|err| map_redb_storage_err(err, "range remote branches before legacy"))?;
            for entry in iter1 {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let (k, _) =
                    entry.map_err(|err| map_redb_storage_err(err, "read remote branch"))?;
                let (_, r, name) = k.value();
                if r != remote || !name.starts_with(branch_prefix) {
                    break;
                }
                if bare_seen >= limit {
                    bare_truncated = true;
                    break;
                }
                set.insert(name.to_string());
                bare_seen += 1;
            }
            if !bare_truncated {
                let iter2 = table
                    .range(
                        (REF_TAG_REMOTE_BRANCH, remote, legacy_root_end.as_str())
                            ..(REF_TAG_TAG, "", ""),
                    )
                    .map_err(|err| {
                        map_redb_storage_err(err, "range remote branches after legacy")
                    })?;
                for entry in iter2 {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    let (k, _) =
                        entry.map_err(|err| map_redb_storage_err(err, "read remote branch"))?;
                    let (_, r, name) = k.value();
                    if r != remote || !name.starts_with(branch_prefix) {
                        break;
                    }
                    if bare_seen >= limit {
                        bare_truncated = true;
                        break;
                    }
                    set.insert(name.to_string());
                    bare_seen += 1;
                }
            }
        } else {
            let iter = table
                .range((REF_TAG_REMOTE_BRANCH, remote, branch_prefix)..(REF_TAG_TAG, "", ""))
                .map_err(|err| map_redb_storage_err(err, "range remote branches by prefix"))?;
            for entry in iter {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let (k, _) =
                    entry.map_err(|err| map_redb_storage_err(err, "read remote branch"))?;
                let (_, r, name) = k.value();
                if r != remote || !name.starts_with(branch_prefix) {
                    break;
                }
                if bare_seen >= limit {
                    bare_truncated = true;
                    break;
                }
                set.insert(name.to_string());
                bare_seen += 1;
            }
        }
        truncated |= bare_truncated;
    }

    if set.len() > limit {
        truncated = true;
    }
    Ok(Some((set.into_iter().take(limit).collect(), truncated)))
}

fn scan_remote_branches_qualified_bounded<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    table: &T,
    qual_prefix: &str,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<(String, String)>>> {
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    if qual_prefix.is_empty() {
        let mut out = Vec::with_capacity(limit.min(64));
        let iter = table
            .range((REF_TAG_REMOTE_BRANCH, "", "")..(REF_TAG_TAG, "", ""))
            .map_err(|err| map_redb_storage_err(err, "range all remote branches"))?;
        for entry in iter {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read remote branch"))?;
            let (_, r, name) = k.value();
            out.push((r.to_string(), normalize_remote_branch_short_ref(r, name)));
            if out.len() >= limit {
                break;
            }
        }
        return Ok(Some(out));
    }

    if let Some((rem, branch_pfx)) = qual_prefix.split_once('/') {
        let Some((branches, _)) =
            scan_remote_branches_for_remote_bounded(table, rem, branch_pfx, limit, deadline)?
        else {
            return Ok(None);
        };
        return Ok(Some(
            branches
                .into_iter()
                .map(|short| (rem.to_string(), short))
                .collect(),
        ));
    }

    let mut out = Vec::with_capacity(limit.min(64));
    let iter = table
        .range((REF_TAG_REMOTE_BRANCH, qual_prefix, "")..(REF_TAG_TAG, "", ""))
        .map_err(|err| map_redb_storage_err(err, "range remote branches by remote prefix"))?;
    for entry in iter {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read remote branch"))?;
        let (_, r, name) = k.value();
        if !r.starts_with(qual_prefix) {
            break;
        }
        out.push((r.to_string(), normalize_remote_branch_short_ref(r, name)));
        if out.len() >= limit {
            break;
        }
    }
    Ok(Some(out))
}

fn remote_has_branch<T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>>(
    table: &T,
    remote: &str,
    short: &str,
) -> StorageResult<bool> {
    if table
        .get((REF_TAG_REMOTE_BRANCH, remote, short))
        .map_err(|err| map_redb_storage_err(err, "point-check remote branch"))?
        .is_some()
    {
        return Ok(true);
    }
    let legacy = format!("refs/remotes/{remote}/{short}");
    Ok(table
        .get((REF_TAG_REMOTE_BRANCH, remote, legacy.as_str()))
        .map_err(|err| map_redb_storage_err(err, "point-check legacy remote branch"))?
        .is_some())
}

fn scan_unique_dwim_remote_branches_bounded<
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
>(
    table: &T,
    branch_prefix: &str,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<(String, String)>>> {
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    let per_remote_limit = (limit * 2) + 16;
    let max_remotes = limit.max(512);
    let mut counts: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut truncated_remotes: Vec<String> = Vec::new();
    let mut cursor_remote: Option<String> = None;
    let mut remotes_scanned = 0usize;

    loop {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let next_remote = match cursor_remote.as_deref() {
            None => {
                let mut iter = table
                    .range((REF_TAG_REMOTE_BRANCH, "", "")..(REF_TAG_TAG, "", ""))
                    .map_err(|err| map_redb_storage_err(err, "seek first remote"))?;
                match iter.next() {
                    Some(entry) => {
                        let (k, _) =
                            entry.map_err(|err| map_redb_storage_err(err, "read remote key"))?;
                        Some(k.value().1.to_string())
                    }
                    None => None,
                }
            }
            Some(prev) => {
                let next_start = format!("{prev}\0");
                let mut iter = table
                    .range((REF_TAG_REMOTE_BRANCH, next_start.as_str(), "")..(REF_TAG_TAG, "", ""))
                    .map_err(|err| map_redb_storage_err(err, "jump next remote"))?;
                match iter.next() {
                    Some(entry) => {
                        let (k, _) =
                            entry.map_err(|err| map_redb_storage_err(err, "read next remote"))?;
                        Some(k.value().1.to_string())
                    }
                    None => None,
                }
            }
        };
        let Some(remote) = next_remote else {
            break;
        };
        remotes_scanned += 1;
        if remotes_scanned > max_remotes {
            // Uniqueness cannot be established when more than `max_remotes` remotes exist
            // without inspecting every remaining remote; fail closed and suppress DWIM guesses.
            return Ok(Some(Vec::new()));
        }
        let Some((branches, was_truncated)) = scan_remote_branches_for_remote_bounded(
            table,
            &remote,
            branch_prefix,
            per_remote_limit,
            deadline,
        )?
        else {
            return Ok(None);
        };
        if was_truncated {
            truncated_remotes.push(remote.clone());
        }
        for short in branches {
            counts
                .entry(short)
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| Some(remote.clone()));
        }
        cursor_remote = Some(remote);
    }

    let mut unique = Vec::new();
    for (short, sole) in counts {
        let Some(sole_remote) = sole else {
            continue;
        };
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let mut ambiguous = false;
        for other_remote in &truncated_remotes {
            if other_remote != &sole_remote && remote_has_branch(table, other_remote, &short)? {
                ambiguous = true;
                break;
            }
        }
        if !ambiguous {
            unique.push((short, sole_remote));
            if unique.len() >= limit {
                break;
            }
        }
    }
    Ok(Some(unique))
}

fn scan_remote_heads_bounded<T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>>(
    table: &T,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<String>>> {
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut out = Vec::new();
    let iter = table
        .range((REF_TAG_REMOTE_HEAD, "", "")..(REF_TAG_LOCAL_BRANCH, "", ""))
        .map_err(|err| map_redb_storage_err(err, "range remote HEAD rows"))?;
    for entry in iter {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read remote HEAD key"))?;
        let (_, remote, _) = k.value();
        out.push(remote.to_string());
        if out.len() >= limit {
            break;
        }
    }
    Ok(Some(out))
}

fn scan_custom_refs_bounded<T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>>(
    table: &T,
    prefix_hint: Option<&str>,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<String>>> {
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    let start_prefix = match prefix_hint {
        Some(p) if p.starts_with("refs/") => p,
        _ => "refs/",
    };
    let mut out = Vec::new();
    let iter = table
        .range((REF_TAG_LOCAL_BRANCH, "", start_prefix)..(REF_TAG_LOCAL_BRANCH, "", "refs0"))
        .map_err(|err| map_redb_storage_err(err, "range custom refs"))?;
    for entry in iter {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read custom ref key"))?;
        let (_, _, name) = k.value();
        if !name.starts_with(start_prefix) {
            break;
        }
        out.push(name.to_string());
        if out.len() >= limit {
            break;
        }
    }
    Ok(Some(out))
}

fn scan_symbolic_refs_bounded(
    rtx: &ReadTransaction,
    active_worktree_scope: &str,
    prefix_hint: Option<&str>,
    limit: usize,
    deadline: Instant,
) -> StorageResult<Option<Vec<String>>> {
    if limit == 0 {
        return Ok(Some(Vec::new()));
    }
    let tbl = match rtx.open_table(SYMBOLIC_REFERENCE_TABLE) {
        Ok(tbl) => tbl,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Some(Vec::new())),
        Err(err) => return Err(map_redb_table_err(err, "open symbolic_reference table")),
    };
    let mut out: Vec<String> = Vec::new();
    let prefix = prefix_hint.unwrap_or("");
    let iter = tbl
        .range((prefix, "")..)
        .map_err(|err| map_redb_storage_err(err, "range symbolic_reference table"))?;
    for entry in iter {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (k, _) = entry.map_err(|err| map_redb_storage_err(err, "read symbolic ref key"))?;
        let (sym_name, sym_scope) = k.value();
        if !prefix.is_empty() && !sym_name.starts_with(prefix) {
            break;
        }
        if (sym_scope.is_empty() || sym_scope == active_worktree_scope)
            && out.last().map(String::as_str) != Some(sym_name)
        {
            out.push(sym_name.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(Some(out))
}

#[async_trait]
impl GitStore for RedbGitStore {
    fn backend(&self) -> StorageBackendKind {
        StorageBackendKind::Redb
    }

    async fn get_ref(&self, key: &RefKey) -> StorageResult<Option<RefTarget>> {
        validate_ref_key(key)?;
        let key_owned = key.clone();
        self.run_read(move |rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            let Some(guard) = table
                .get(encode_ref_key(&key_owned))
                .map_err(|err| map_redb_storage_err(err, "get reference entry"))?
            else {
                return Ok(None);
            };
            decode_ref_target(guard.value()).map(Some)
        })
        .await
    }

    async fn list_refs(&self, worktree_id: Option<&str>) -> StorageResult<Vec<RefRecord>> {
        validate_worktree_filter(worktree_id)?;
        let wt_owned = worktree_id.map(str::to_string);
        self.run_read(move |rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            let mut records = Vec::new();
            let iter = table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate reference table"))?;
            for entry in iter {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read reference entry"))?;
                let key = decode_ref_key(k.value())?;
                if key.visible_to_worktree(wt_owned.as_deref()) {
                    let target = decode_ref_target(v.value())?;
                    records.push(RefRecord { key, target });
                }
            }
            records.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(records)
        })
        .await
    }

    async fn list_all_local_heads(&self) -> StorageResult<Vec<RefRecord>> {
        self.run_read(move |rtx| {
            let table = rtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table"))?;
            let mut records = Vec::new();
            let range = table
                .range((REF_TAG_LOCAL_HEAD_MAIN, "", "")..(REF_TAG_REMOTE_HEAD, "", ""))
                .map_err(|err| map_redb_storage_err(err, "range scan local HEAD rows"))?;
            for entry in range {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read local HEAD entry"))?;
                let key = decode_ref_key(k.value())?;
                let target = decode_ref_target(v.value())?;
                records.push(RefRecord { key, target });
            }
            records.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(records)
        })
        .await
    }

    async fn update_ref_cas(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        reflogs: &[ReflogWrite],
    ) -> StorageResult<RefCasOutcome> {
        self.update_ref_cas_inner(key, expected, new_target, reflogs, None, false)
            .await
    }

    async fn update_refs_cas_batch_atomic(
        &self,
        ops: &[RefCasBatchOp],
    ) -> StorageResult<RefBatchCasOutcome> {
        if ops.is_empty() {
            return Ok(RefBatchCasOutcome::Applied);
        }
        for op in ops {
            validate_ref_key(&op.key)?;
            if let Some(exp) = op.expected.as_ref() {
                validate_ref_target(&op.key, exp)?;
            }
            if let Some(new_t) = op.new_target.as_ref() {
                validate_ref_target(&op.key, new_t)?;
            }
            validate_reflog_writes_for_key(&op.key, &op.reflogs)?;
        }
        let ops_owned = ops.to_vec();
        self.run_write_conditional(move |wtx| {
            for (index, op) in ops_owned.iter().enumerate() {
                let (applied, outcome) = Self::apply_ref_cas_in_wtx(
                    wtx,
                    &op.key,
                    op.expected.as_ref(),
                    op.new_target.as_ref(),
                    &op.reflogs,
                    None,
                )?;
                if !applied {
                    let actual = match outcome {
                        RefCasOutcome::CasConflict { actual } => actual,
                        RefCasOutcome::Applied { current, .. } => current,
                    };
                    return Ok((false, RefBatchCasOutcome::CasConflict { index, actual }));
                }
            }
            Ok((true, RefBatchCasOutcome::Applied))
        })
        .await
    }

    async fn update_ref_cas_with_reflog_ops(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        expected_ref_gen: Option<u64>,
        new_target: Option<&RefTarget>,
        delete_reflogs: Option<(&str, Option<&str>, &[i64])>,
        append_reflogs: &[ReflogWrite],
    ) -> StorageResult<(RefCasOutcome, Vec<i64>, Option<u64>)> {
        validate_ref_key(key)?;
        if let Some(exp) = expected {
            validate_ref_target(key, exp)?;
        }
        if let Some(new_t) = new_target {
            validate_ref_target(key, new_t)?;
        }
        if let Some((del_ref_name, del_wt, _)) = delete_reflogs {
            if del_ref_name.is_empty() || del_ref_name.contains('\0') {
                return Err(StorageBackendError::BackendInternal {
                    detail: "reflog ref_name must be non-empty".to_string(),
                });
            }
            validate_worktree_filter(del_wt)?;
            if del_ref_name != REFLOG_HEAD_REF_NAME && del_wt.is_some() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "non-HEAD reflog mutations must not specify a worktree_id".to_string(),
                });
            }
        }
        validate_reflog_writes_for_key(key, append_reflogs)?;

        let key_owned = key.clone();
        let expected_owned = expected.cloned();
        let new_target_owned = new_target.cloned();
        let delete_owned = delete_reflogs.map(|(ref_name, wt, ids)| {
            (ref_name.to_string(), wt.map(str::to_string), ids.to_vec())
        });
        let append_owned = append_reflogs.to_vec();

        self.run_write_conditional(move |wtx| {
            let delete_ref = delete_owned
                .as_ref()
                .map(|(r, w, ids)| (r.as_str(), w.as_deref(), ids.as_slice()));
            let (applied, outcome, written_ids, ref_gen) =
                Self::apply_ref_cas_with_reflog_ops_in_wtx(
                    wtx,
                    &key_owned,
                    expected_owned.as_ref(),
                    expected_ref_gen,
                    new_target_owned.as_ref(),
                    delete_ref,
                    &append_owned,
                    None,
                )?;
            Ok((applied, (outcome, written_ids, ref_gen)))
        })
        .await
    }

    async fn update_ref_cas_with_bridge_publication(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        reflogs: &[ReflogWrite],
        publication: &BridgePublicationRecord,
    ) -> StorageResult<RefCasOutcome> {
        self.update_ref_cas_inner(key, expected, new_target, reflogs, Some(publication), false)
            .await
    }

    async fn delete_refs_batch_atomic(
        &self,
        keys: &[RefKey],
        fail_after_first_for_test: bool,
    ) -> StorageResult<()> {
        let items: Vec<(RefKey, Option<String>)> =
            keys.iter().cloned().map(|key| (key, None)).collect();
        let failpoint = fail_after_first_for_test.then_some("LIBRA_TEST_TAG_FAIL_DELETE failpoint");
        self.delete_refs_with_reflogs_batch_atomic(&items, failpoint)
            .await
    }

    async fn delete_refs_with_reflogs_batch_atomic(
        &self,
        keys_and_reflog_names: &[(RefKey, Option<String>)],
        failpoint_after_first_for_test: Option<&str>,
    ) -> StorageResult<()> {
        if keys_and_reflog_names.is_empty() {
            return Ok(());
        }
        for (key, reflog_name) in keys_and_reflog_names {
            validate_ref_key(key)?;
            if let Some(name) = reflog_name {
                if name.is_empty() || name.contains('\0') {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "reflog ref_name must be non-empty".to_string(),
                    });
                }
                if name == REFLOG_HEAD_REF_NAME && !key.is_worktree_local() {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "HEAD reflog deletion requires a LocalHead ref key".to_string(),
                    });
                }
            }
        }
        let items_owned = keys_and_reflog_names.to_vec();
        let failpoint_owned = failpoint_after_first_for_test.map(str::to_string);
        self.run_write_conditional(move |wtx| {
            let mut ref_table = wtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table for batch delete"))?;
            let has_any_reflogs = items_owned.iter().any(|(_, name)| name.is_some());
            let mut idx_table = if has_any_reflogs {
                Some(wtx.open_table(REFLOG_BY_REF_INDEX).map_err(|err| {
                    map_redb_table_err(err, "open reflog_by_ref index for batch delete")
                })?)
            } else {
                None
            };
            let mut reflog_table =
                if has_any_reflogs {
                    Some(wtx.open_table(REFLOG_TABLE).map_err(|err| {
                        map_redb_table_err(err, "open reflog table for batch delete")
                    })?)
                } else {
                    None
                };

            for (idx, (key, reflog_name)) in items_owned.iter().enumerate() {
                let encoded_key = encode_ref_key(key);
                let removed = ref_table
                    .remove(encoded_key)
                    .map_err(|err| map_redb_storage_err(err, "delete reference in batch"))?;
                if removed.is_none() {
                    return Err(StorageBackendError::BackendInternal {
                        detail: format!("reference '{key:?}' not found"),
                    });
                }
                if let Some(name) = reflog_name {
                    let wt_scope = if name == REFLOG_HEAD_REF_NAME {
                        key.worktree_id().unwrap_or_default()
                    } else {
                        ""
                    };
                    if let (Some(idx_tbl), Some(rl_tbl)) =
                        (idx_table.as_mut(), reflog_table.as_mut())
                    {
                        let doomed_ids: Vec<u64> = {
                            let mut ids = Vec::new();
                            let range = idx_tbl
                                .range(
                                    (name.as_str(), wt_scope, 0u64)
                                        ..=(name.as_str(), wt_scope, u64::MAX),
                                )
                                .map_err(|err| {
                                    map_redb_storage_err(
                                        err,
                                        "scan reflog_by_ref index for batch delete",
                                    )
                                })?;
                            for entry in range {
                                let (k, _) = entry.map_err(|err| {
                                    map_redb_storage_err(
                                        err,
                                        "read reflog_by_ref index key for batch delete",
                                    )
                                })?;
                                ids.push(k.value().2);
                            }
                            ids
                        };
                        for id in doomed_ids {
                            let _ =
                                idx_tbl
                                    .remove((name.as_str(), wt_scope, id))
                                    .map_err(|err| {
                                        map_redb_storage_err(
                                            err,
                                            "delete reflog_by_ref index in batch",
                                        )
                                    })?;
                            let _ = rl_tbl.remove(id).map_err(|err| {
                                map_redb_storage_err(err, "delete reflog primary row in batch")
                            })?;
                        }
                    }
                }
                if idx == 0
                    && let Some(detail) = &failpoint_owned
                {
                    return Err(StorageBackendError::BackendInternal {
                        detail: detail.clone(),
                    });
                }
            }
            drop(ref_table);
            drop(idx_table);
            drop(reflog_table);
            for (key, _) in &items_owned {
                bump_ref_gen_in_wtx(wtx, key)?;
            }
            Ok((true, ()))
        })
        .await
    }

    async fn rename_local_branch_atomic(
        &self,
        req: &RenameBranchRequest,
    ) -> StorageResult<RenameBranchOutcome> {
        let old_key = RefKey::LocalBranch {
            name: req.old_name.clone(),
        };
        let new_key = RefKey::LocalBranch {
            name: req.new_name.clone(),
        };
        validate_ref_key(&old_key)?;
        validate_ref_key(&new_key)?;
        validate_worktree_filter(req.current_worktree_id.as_deref())?;

        let req_owned = req.clone();
        self.run_write_conditional(move |wtx| {
            let mut ref_table = wtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table for branch rename"))?;

            let old_encoded_key = encode_ref_key(&old_key);
            let old_target = match ref_table
                .get(old_encoded_key)
                .map_err(|err| map_redb_storage_err(err, "read source branch ref"))?
            {
                Some(guard) => decode_ref_target(guard.value())?,
                None => return Ok((false, RenameBranchOutcome::SourceNotFound)),
            };
            let old_commit = match &old_target {
                RefTarget::Direct(oid) | RefTarget::Symbolic(oid) => oid.clone(),
            };

            let new_encoded_key = encode_ref_key(&new_key);
            let destination_existed = ref_table
                .get(new_encoded_key)
                .map_err(|err| map_redb_storage_err(err, "read destination branch ref"))?
                .is_some();
            // SY-05: check whether destination `refs/heads/<new_name>` is a
            // symbolic ref. A live symref requires `-M` (`force`), while a
            // broken/dangling/self symref is replaced directly in the same
            // WriteTransaction.
            let dst_symref_full = format!("refs/heads/{}", req_owned.new_name);
            let mut replace_dst_symref = false;
            if !destination_existed && has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
                let sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open symbolic_reference table for branch rename")
                })?;
                if sym_table
                    .get((dst_symref_full.as_str(), ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "read destination symbolic_reference for rename")
                    })?
                    .is_some()
                {
                    let generic_table_opt = if has_table_in_wtx(wtx, GENERIC_REFERENCE_TABLE_NAME)?
                    {
                        Some(wtx.open_table(GENERIC_REFERENCE_TABLE).map_err(|err| {
                            map_redb_table_err(
                                err,
                                "open generic_reference table for branch rename",
                            )
                        })?)
                    } else {
                        None
                    };
                    let is_live = is_symref_live_in_tables(
                        &ref_table,
                        &sym_table,
                        generic_table_opt.as_ref(),
                        &dst_symref_full,
                        req_owned.current_worktree_id.as_deref(),
                    )?;
                    if is_live && !req_owned.force {
                        return Ok((false, RenameBranchOutcome::DestinationExists));
                    }
                    replace_dst_symref = true;
                }
            }
            if crate::internal::branch::is_ai_managed_branch(&req_owned.new_name) {
                return Ok((false, RenameBranchOutcome::DestinationLocked));
            }
            if destination_existed && !req_owned.force {
                return Ok((false, RenameBranchOutcome::DestinationExists));
            }

            // Enforce D/F namespace exclusivity excluding `old_name` inside the
            // same WriteTransaction.
            {
                let mut existing_names = Vec::new();
                let range = ref_table
                    .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan local branches for rename D/F check")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read local branch key during rename D/F check")
                    })?;
                    existing_names.push(k.value().2.to_string());
                }
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    &req_owned.new_name,
                    existing_names.iter().map(String::as_str),
                    Some(req_owned.old_name.as_str()),
                ) {
                    return Ok((
                        false,
                        RenameBranchOutcome::NamespaceConflict { conflicting },
                    ));
                }
            }

            // Enforce worktree HEAD exclusivity and detect whether the current
            // worktree HEAD needs to be re-pointed from `old_name` to `new_name`.
            let mut update_current_head = false;
            {
                let range = ref_table
                    .range((REF_TAG_LOCAL_HEAD_MAIN, "", "")..(REF_TAG_REMOTE_HEAD, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan local HEAD rows for branch rename")
                    })?;
                for entry in range {
                    let (k, v) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read local HEAD row during branch rename")
                    })?;
                    let head_key = decode_ref_key(k.value())?;
                    let head_target = decode_ref_target(v.value())?;
                    let is_current_wt =
                        head_key.worktree_id() == req_owned.current_worktree_id.as_deref();
                    if let RefTarget::Symbolic(ref branch) = head_target {
                        if branch == &req_owned.old_name {
                            if is_current_wt {
                                update_current_head = true;
                            } else {
                                return Ok((
                                    false,
                                    RenameBranchOutcome::CheckedOutElsewhere {
                                        branch: req_owned.old_name.clone(),
                                        worktree_id: head_key
                                            .worktree_id()
                                            .unwrap_or("main")
                                            .to_string(),
                                    },
                                ));
                            }
                        } else if branch == &req_owned.new_name {
                            if is_current_wt {
                                return Ok((
                                    false,
                                    RenameBranchOutcome::DestinationCheckedOutInCurrentWorktree,
                                ));
                            }
                            return Ok((
                                false,
                                RenameBranchOutcome::CheckedOutElsewhere {
                                    branch: req_owned.new_name.clone(),
                                    worktree_id: head_key
                                        .worktree_id()
                                        .unwrap_or("main")
                                        .to_string(),
                                },
                            ));
                        }
                    }
                }
            }

            // Atomically write new branch ref, delete old branch ref, and
            // re-point current worktree HEAD if attached to old_name.
            if replace_dst_symref {
                let mut sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(
                        err,
                        "open symbolic_reference table to remove replaced destination",
                    )
                })?;
                let _ = sym_table
                    .remove((dst_symref_full.as_str(), ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "delete replaced destination symbolic_reference")
                    })?;
            }
            check_ref_key_against_symbolic_table_in_wtx(wtx, &new_key)?;
            let encoded_new_target = encode_versioned(
                GIT_REF_CODEC_VERSION,
                &RefTargetStored {
                    target: old_target.clone(),
                },
            )?;
            ref_table
                .insert(new_encoded_key, encoded_new_target.as_slice())
                .map_err(|err| map_redb_storage_err(err, "write renamed branch ref"))?;
            let _ = ref_table
                .remove(old_encoded_key)
                .map_err(|err| map_redb_storage_err(err, "delete old branch ref"))?;
            if update_current_head {
                let current_head_key = RefKey::LocalHead {
                    worktree_id: req_owned.current_worktree_id.clone(),
                };
                let encoded_head_key = encode_ref_key(&current_head_key);
                let encoded_head_val = encode_versioned(
                    GIT_REF_CODEC_VERSION,
                    &RefTargetStored {
                        target: RefTarget::Symbolic(req_owned.new_name.clone()),
                    },
                )?;
                ref_table
                    .insert(encoded_head_key, encoded_head_val.as_slice())
                    .map_err(|err| map_redb_storage_err(err, "update HEAD for renamed branch"))?;
            }
            drop(ref_table);

            // Advance per-ref generation counters for every mutated ref key.
            bump_ref_gen_in_wtx(wtx, &new_key)?;
            bump_ref_gen_in_wtx(wtx, &old_key)?;
            if update_current_head {
                let current_head_key = RefKey::LocalHead {
                    worktree_id: req_owned.current_worktree_id.clone(),
                };
                bump_ref_gen_in_wtx(wtx, &current_head_key)?;
            }

            // Atomically migrate branch reflog entries inside the SAME WriteTransaction.
            let old_ref_name = format!("refs/heads/{}", req_owned.old_name);
            let new_ref_name = format!("refs/heads/{}", req_owned.new_name);
            let marker = encode_versioned(GIT_REFLOG_INDEX_CODEC_VERSION, &ReflogIndexMarker)?;
            let mut idx_table = wtx
                .open_table(REFLOG_BY_REF_INDEX)
                .map_err(|err| map_redb_table_err(err, "open reflog_by_ref index for rename"))?;
            let mut reflog_table = wtx
                .open_table(REFLOG_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reflog table for rename"))?;

            // Clear any pre-existing destination reflog rows.
            let stale_new_ids: Vec<u64> = {
                let mut ids = Vec::new();
                let range = idx_table
                    .range(
                        (new_ref_name.as_str(), "", 0u64)..=(new_ref_name.as_str(), "", u64::MAX),
                    )
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan destination reflog rows for rename")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read destination reflog index key")
                    })?;
                    ids.push(k.value().2);
                }
                ids
            };
            for id in stale_new_ids {
                let _ = idx_table
                    .remove((new_ref_name.as_str(), "", id))
                    .map_err(|err| map_redb_storage_err(err, "delete stale dst reflog index"))?;
                let _ = reflog_table
                    .remove(id)
                    .map_err(|err| map_redb_storage_err(err, "delete stale dst reflog row"))?;
            }

            // Read all source reflog entries in ascending id order.
            let old_entries: Vec<(u64, ReflogEntry)> = {
                let mut rows = Vec::new();
                let range = idx_table
                    .range(
                        (old_ref_name.as_str(), "", 0u64)..=(old_ref_name.as_str(), "", u64::MAX),
                    )
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan source reflog rows for rename")
                    })?;
                for entry in range {
                    let (k, _) = entry
                        .map_err(|err| map_redb_storage_err(err, "read source reflog index key"))?;
                    let id = k.value().2;
                    let row = reflog_table
                        .get(id)
                        .map_err(|err| map_redb_storage_err(err, "read source reflog row"))?
                        .ok_or_else(|| StorageBackendError::BackendInternal {
                            detail: "reflog_by_ref index references missing reflog row".to_string(),
                        })?;
                    rows.push((id, decode_reflog_row(id, row.value())?));
                }
                rows
            };

            let mut max_old_ts: i64 = 0;
            let mut migrated_writes: Vec<ReflogWrite> = Vec::with_capacity(old_entries.len() + 1);
            for (old_id, entry) in old_entries {
                if entry.timestamp > max_old_ts {
                    max_old_ts = entry.timestamp;
                }
                migrated_writes.push(ReflogWrite {
                    ref_name: new_ref_name.clone(),
                    old_oid: entry.old_oid,
                    new_oid: entry.new_oid,
                    timestamp: entry.timestamp,
                    committer_name: entry.committer_name,
                    committer_email: entry.committer_email,
                    action: entry.action,
                    message: entry.message,
                    worktree_id: entry.worktree_id,
                });
                let _ = idx_table
                    .remove((old_ref_name.as_str(), "", old_id))
                    .map_err(|err| map_redb_storage_err(err, "delete old reflog index"))?;
                let _ = reflog_table
                    .remove(old_id)
                    .map_err(|err| map_redb_storage_err(err, "delete old reflog row"))?;
            }

            let mut append_write = req_owned.append_reflog.clone();
            append_write.ref_name = new_ref_name.clone();
            append_write.old_oid = old_commit.clone();
            append_write.new_oid = old_commit.clone();
            if append_write.timestamp < max_old_ts {
                append_write.timestamp = max_old_ts;
            }
            migrated_writes.push(append_write);

            // Drop tables briefly only if next_reflog_id needs wtx? Let's check:
            // next_reflog_id opens GIT_SEQ_TABLE on wtx (a different table), so
            // it's safe to keep idx_table and reflog_table open simultaneously.
            for entry in migrated_writes {
                let id = next_reflog_id(wtx)?;
                let wt_scope = entry.worktree_id.clone().unwrap_or_default();
                let encoded = encode_versioned(
                    GIT_REFLOG_CODEC_VERSION,
                    &ReflogStoredRow {
                        ref_name: entry.ref_name.clone(),
                        old_oid: entry.old_oid,
                        new_oid: entry.new_oid,
                        timestamp: entry.timestamp,
                        committer_name: entry.committer_name,
                        committer_email: entry.committer_email,
                        action: entry.action,
                        message: entry.message,
                        worktree_id: entry.worktree_id,
                    },
                )?;
                reflog_table
                    .insert(id, encoded.as_slice())
                    .map_err(|err| map_redb_storage_err(err, "insert migrated reflog row"))?;
                idx_table
                    .insert(
                        (entry.ref_name.as_str(), wt_scope.as_str(), id),
                        marker.as_slice(),
                    )
                    .map_err(|err| map_redb_storage_err(err, "insert migrated reflog index"))?;
            }

            Ok((
                true,
                RenameBranchOutcome::Applied {
                    commit_oid: old_commit,
                    destination_existed,
                },
            ))
        })
        .await
    }

    async fn validate_update_ref_batch(
        &self,
        worktree_id: Option<&str>,
        hash_kind: HashKind,
        commands: &[UpdateRefBatchCommand],
    ) -> StorageResult<Option<(Option<usize>, UpdateRefBatchRejection)>> {
        validate_update_ref_batch_commands(worktree_id, commands)?;
        if commands.is_empty() {
            return Ok(None);
        }
        let wt_owned = worktree_id.map(str::to_string);
        let commands_owned = commands.to_vec();

        self.run_read(move |rtx| {
            let ref_table = rtx.open_table(REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open reference table for batch validate")
            })?;
            let sym_table = open_optional_read_table(
                rtx,
                SYMBOLIC_REFERENCE_TABLE,
                "open symbolic_reference table for batch validate",
            )?;
            let pseudo_table = open_optional_read_table(
                rtx,
                PSEUDO_REFERENCE_TABLE,
                "open pseudo_reference table for batch validate",
            )?;
            let generic_table = open_optional_read_table(
                rtx,
                GENERIC_REFERENCE_TABLE,
                "open generic_reference table for batch validate",
            )?;
            let zero_oid = ObjectHash::zero_str(hash_kind);

            let has_head = commands_owned
                .iter()
                .any(|cmd| cmd.target == UpdateRefBatchTarget::Head);
            let scoped_head = if has_head {
                match read_scoped_head_opt_in_ref_table(&ref_table, wt_owned.as_deref(), hash_kind)?
                {
                    Ok(head) => head,
                    Err(rej) => return Ok(Some((None, rej))),
                }
            } else {
                None
            };
            let remote_heads = load_remote_heads_in_ref_table(&ref_table, &commands_owned)?;
            if let Err(rej) = update_ref_check_canonical_aliases(
                &commands_owned,
                scoped_head.as_ref(),
                &remote_heads,
            ) {
                return Ok(Some((None, rej)));
            }

            let mut created_or_updated_local: Vec<(usize, String)> = Vec::new();
            let mut deleted_local: HashSet<String> = HashSet::new();
            let mut created_or_updated_tags: Vec<(usize, String)> = Vec::new();
            let mut deleted_tags: HashSet<String> = HashSet::new();
            let mut created_or_updated_generic: Vec<(usize, String)> = Vec::new();
            let mut deleted_generic: HashSet<String> = HashSet::new();

            for (idx, cmd) in commands_owned.iter().enumerate() {
                let full_ref = cmd.target.full_ref_name();

                #[cfg(all(test,feature="test-bridge-hooks"))]
                let preview_owner = |destination: &str| -> StorageResult<()> {
                    if let Some(symbolic) = super::proposed_owner(cmd) && destination.starts_with("refs/namespaces/") {
                        let exists = if symbolic {
                            read_symbolic_ref_in_opt_table(sym_table.as_ref(), destination, None)?
                        } else {
                            read_generic_ref_in_opt_table(generic_table.as_ref(), destination)?
                        };
                        candidate::preview(rtx, destination, exists.is_some())?;
                    }
                    Ok(())
                };
                if cmd.op.is_symref() {
                    if matches!(
                        cmd.op,
                        UpdateRefBatchOp::SymrefDelete { .. }
                            | UpdateRefBatchOp::SymrefVerify { .. }
                    ) && !cmd.no_deref
                    {
                        let kw = if matches!(cmd.op, UpdateRefBatchOp::SymrefDelete { .. }) {
                            "symref-delete"
                        } else {
                            "symref-verify"
                        };
                        return Ok(Some((
                            Some(idx),
                            UpdateRefBatchRejection::Storage(format!(
                                "{kw}: cannot operate with deref mode"
                            )),
                        )));
                    }
                    let effective_target =
                        if matches!(cmd.op, UpdateRefBatchOp::SymrefUpdate { .. }) && !cmd.no_deref
                        {
                            match deref_target_in_tables(
                                &ref_table,
                                sym_table.as_ref(),
                                pseudo_table.as_ref(),
                                generic_table.as_ref(),
                                &cmd.target,
                                wt_owned.as_deref(),
                                hash_kind,
                            )? {
                                Ok((t, _, _)) => t,
                                Err(rej) => return Ok(Some((Some(idx), rej))),
                            }
                        } else {
                            cmd.target.clone()
                        };
                    let eff_name = effective_target.full_ref_name();
                    #[cfg(all(test,feature="test-bridge-hooks"))]
                    if let Err(e) = preview_owner(&eff_name) {
                        return Ok(Some((Some(idx), UpdateRefBatchRejection::Storage(e.to_string()))));
                    }
                    let state = match read_ref_state_in_tables(
                        &ref_table,
                        sym_table.as_ref(),
                        pseudo_table.as_ref(),
                        generic_table.as_ref(),
                        &effective_target,
                        wt_owned.as_deref(),
                        hash_kind,
                    )? {
                        Ok(s) => s,
                        Err(rej) => return Ok(Some((Some(idx), rej))),
                    };
                    let check_res = match &cmd.op {
                        UpdateRefBatchOp::SymrefCreate { .. } => update_ref_check_symref_expected(
                            &eff_name,
                            Some(&UpdateRefSymrefExpected::MustNotExist),
                            &state,
                            hash_kind,
                        ),
                        UpdateRefBatchOp::SymrefUpdate { expected, .. } => {
                            update_ref_check_symref_expected(
                                &eff_name,
                                expected.as_ref(),
                                &state,
                                hash_kind,
                            )
                        }
                        UpdateRefBatchOp::SymrefDelete { expected } => {
                            if let BatchRefState::Direct(_) = &state
                                && !matches!(expected, Some(UpdateRefSymrefExpected::Oid(_)))
                            {
                                Err(UpdateRefBatchRejection::Storage(format!(
                                    "cannot lock ref '{eff_name}': expected symref, found regular ref"
                                )))
                            } else {
                                update_ref_check_symref_expected(
                                    &eff_name,
                                    expected.as_ref(),
                                    &state,
                                    hash_kind,
                                )
                            }
                        }
                        UpdateRefBatchOp::SymrefVerify { expected } => {
                            let exp = expected
                                .as_ref()
                                .unwrap_or(&UpdateRefSymrefExpected::MustNotExist);
                            update_ref_check_symref_expected(&eff_name, Some(exp), &state, hash_kind)
                        }
                        _ => Ok(()),
                    };
                    if let Err(rej) = check_res {
                        return Ok(Some((Some(idx), rej)));
                    }
                    continue;
                }

                let is_verify = cmd.op.is_verify();
                let (effective_target, current) = if cmd.no_deref {
                    let cur = match read_target_current_in_tables(
                        &ref_table,
                        sym_table.as_ref(),
                        pseudo_table.as_ref(),
                        generic_table.as_ref(),
                        &cmd.target,
                        true,
                        wt_owned.as_deref(),
                        hash_kind,
                    )? {
                        Ok(v) => v,
                        Err(rej) => return Ok(Some((Some(idx), rej))),
                    };
                    (cmd.target.clone(), cur)
                } else {
                    if cmd.target == UpdateRefBatchTarget::Head && scoped_head.is_none() {
                        return Ok(Some((
                            Some(idx),
                            UpdateRefBatchRejection::Storage(missing_local_head_detail(
                                wt_owned.as_deref(),
                            )),
                        )));
                    }
                    match deref_target_in_tables(
                        &ref_table,
                        sym_table.as_ref(),
                        pseudo_table.as_ref(),
                        generic_table.as_ref(),
                        &cmd.target,
                        wt_owned.as_deref(),
                        hash_kind,
                    )? {
                        Ok((eff, cur, _)) => (eff, cur),
                        Err(rej) => return Ok(Some((Some(idx), rej))),
                    }
                };

                let eff_full_ref = effective_target.full_ref_name();
                #[cfg(all(test,feature="test-bridge-hooks"))]
                if let Err(e) = preview_owner(&eff_full_ref) {
                    return Ok(Some((Some(idx), UpdateRefBatchRejection::Storage(e.to_string()))));
                }
                if cmd.no_deref
                    && matches!(cmd.op, UpdateRefBatchOp::Create { .. })
                    && !matches!(
                        effective_target,
                        UpdateRefBatchTarget::Head
                            | UpdateRefBatchTarget::RemoteHead { .. }
                            | UpdateRefBatchTarget::PseudoRef { .. }
                    )
                    && read_symbolic_ref_in_opt_table(
                        sym_table.as_ref(),
                        &eff_full_ref,
                        wt_owned.as_deref(),
                    )?
                    .is_some()
                {
                    return Ok(Some((
                        Some(idx),
                        UpdateRefBatchRejection::MustNotExist {
                            ref_name: full_ref,
                            actual: current.unwrap_or(zero_oid),
                        },
                    )));
                }

                if !is_verify {
                    match &effective_target {
                        UpdateRefBatchTarget::LocalBranch { name } => {
                            if let Some(other) = find_checked_out_elsewhere_in_ref_table(
                                &ref_table,
                                name,
                                wt_owned.as_deref(),
                            )? {
                                return Ok(Some((
                                    Some(idx),
                                    UpdateRefBatchRejection::CheckedOutElsewhere {
                                        ref_name: eff_full_ref,
                                        branch: name.clone(),
                                        worktree: other,
                                    },
                                )));
                            }
                            if let Err(rej) = check_branch_policy_in_rtx(rtx, name) {
                                return Ok(Some((Some(idx), rej)));
                            }
                        }
                        UpdateRefBatchTarget::RootSymref { name } => {
                            return Ok(Some((
                                Some(idx),
                                UpdateRefBatchRejection::Storage(format!(
                                    "cannot write direct OID to root symbolic ref '{name}'"
                                )),
                            )));
                        }
                        _ => {}
                    }
                }

                let check_res = match &cmd.op {
                    UpdateRefBatchOp::Update { expected, .. } => {
                        update_ref_check_cas(&full_ref, expected.as_ref(), &current, hash_kind)
                    }
                    UpdateRefBatchOp::Create { .. } => update_ref_check_cas(
                        &full_ref,
                        Some(&UpdateRefExpected::MustNotExist),
                        &current,
                        hash_kind,
                    ),
                    UpdateRefBatchOp::Delete { expected } => {
                        update_ref_check_cas(&full_ref, expected.as_ref(), &current, hash_kind)
                    }
                    UpdateRefBatchOp::Verify { expected } => {
                        update_ref_check_verify(&full_ref, expected.as_ref(), &current, hash_kind)
                    }
                    _ => Ok(()),
                };
                if let Err(rej) = check_res {
                    return Ok(Some((Some(idx), rej)));
                }

                match (&effective_target, &cmd.op) {
                    (
                        UpdateRefBatchTarget::LocalBranch { name },
                        UpdateRefBatchOp::Update { .. } | UpdateRefBatchOp::Create { .. },
                    ) => {
                        created_or_updated_local.push((idx, name.clone()));
                    }
                    (
                        UpdateRefBatchTarget::LocalBranch { name },
                        UpdateRefBatchOp::Delete { .. },
                    ) => {
                        deleted_local.insert(name.clone());
                    }
                    (
                        UpdateRefBatchTarget::Tag { name },
                        UpdateRefBatchOp::Update { .. } | UpdateRefBatchOp::Create { .. },
                    ) => {
                        let full = if name.starts_with("refs/tags/") {
                            name.clone()
                        } else {
                            format!("refs/tags/{name}")
                        };
                        created_or_updated_tags.push((idx, full));
                    }
                    (UpdateRefBatchTarget::Tag { name }, UpdateRefBatchOp::Delete { .. }) => {
                        let full = if name.starts_with("refs/tags/") {
                            name.clone()
                        } else {
                            format!("refs/tags/{name}")
                        };
                        deleted_tags.insert(full);
                    }
                    (
                        UpdateRefBatchTarget::Generic { name },
                        UpdateRefBatchOp::Update { .. } | UpdateRefBatchOp::Create { .. },
                    ) => {
                        created_or_updated_generic.push((idx, name.clone()));
                    }
                    (
                        UpdateRefBatchTarget::Generic { name },
                        UpdateRefBatchOp::Delete { .. },
                    ) => {
                        deleted_generic.insert(name.clone());
                    }
                    _ => {}
                }
            }

            // Enforce post-batch D/F namespace exclusivity for local branches.
            if !created_or_updated_local.is_empty() {
                let mut projected_names: Vec<String> = Vec::new();
                let range = ref_table
                    .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan local branches for validate D/F check")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read local branch key during validate D/F check")
                    })?;
                    let existing_name = k.value().2;
                    if !deleted_local.contains(existing_name) {
                        projected_names.push(existing_name.to_string());
                    }
                }
                for (_, name) in &created_or_updated_local {
                    if !projected_names.iter().any(|n| n == name) {
                        projected_names.push(name.clone());
                    }
                }
                for (idx, branch_name) in &created_or_updated_local {
                    if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                        branch_name,
                        projected_names.iter().map(String::as_str),
                        Some(branch_name.as_str()),
                    ) {
                        return Ok(Some((
                            Some(*idx),
                            UpdateRefBatchRejection::NamespaceConflict {
                                ref_name: format!("refs/heads/{branch_name}"),
                                conflicting,
                            },
                        )));
                    }
                }
            }

            // Enforce post-batch D/F namespace exclusivity for `refs/tags/*`.
            if !created_or_updated_tags.is_empty() {
                let mut projected_tags: Vec<String> = Vec::new();
                let range = ref_table
                    .range((REF_TAG_TAG, "", "")..(REF_TAG_TAG + 1, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan tags for validate D/F check")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read tag key during validate D/F check")
                    })?;
                    let stored = k.value().2;
                    let normalized = if stored.starts_with("refs/tags/") {
                        stored.to_string()
                    } else {
                        format!("refs/tags/{stored}")
                    };
                    if !deleted_tags.contains(&normalized) {
                        projected_tags.push(normalized);
                    }
                }
                for (_, name) in &created_or_updated_tags {
                    if !projected_tags.iter().any(|n| n == name) {
                        projected_tags.push(name.clone());
                    }
                }
                for (idx, tag_name) in &created_or_updated_tags {
                    if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                        tag_name,
                        projected_tags.iter().map(String::as_str),
                        Some(tag_name.as_str()),
                    ) {
                        return Ok(Some((
                            Some(*idx),
                            UpdateRefBatchRejection::NamespaceConflict {
                                ref_name: tag_name.clone(),
                                conflicting,
                            },
                        )));
                    }
                }
            }

            // Enforce post-batch D/F namespace exclusivity for generic refs independently
            // of local branches so `refs/foo` and `refs/heads/refs/foo` never collide.
            if !created_or_updated_generic.is_empty() {
                let mut projected_names: Vec<String> = Vec::new();
                if let Some(g_table) = generic_table.as_ref() {
                    for entry in g_table
                        .iter()
                        .map_err(|err| {
                            map_redb_storage_err(err, "scan generic refs for validate D/F check")
                        })?
                    {
                        let (k, _) = entry.map_err(|err| {
                            map_redb_storage_err(
                                err,
                                "read generic ref key during validate D/F check",
                            )
                        })?;
                        let existing_name = k.value();
                        if !deleted_generic.contains(existing_name) {
                            projected_names.push(existing_name.to_string());
                        }
                    }
                }
                for (_, name) in &created_or_updated_generic {
                    if !projected_names.iter().any(|n| n == name) {
                        projected_names.push(name.clone());
                    }
                }
                for (idx, generic_name) in &created_or_updated_generic {
                    if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                        generic_name,
                        projected_names.iter().map(String::as_str),
                        Some(generic_name.as_str()),
                    ) {
                        return Ok(Some((
                            Some(*idx),
                            UpdateRefBatchRejection::NamespaceConflict {
                                ref_name: generic_name.clone(),
                                conflicting,
                            },
                        )));
                    }
                }
            }

            Ok(None)
        })
        .await
    }

    async fn apply_update_ref_batch_atomic(
        &self,
        req: &UpdateRefBatchRequest,
    ) -> StorageResult<UpdateRefBatchOutcome> {
        validate_update_ref_batch_commands(req.worktree_id.as_deref(), &req.commands)?;
        validate_update_ref_notes_sync(&req.notes_sync)?;
        if req.commands.is_empty() && req.notes_sync.is_empty() {
            let _ = self.writable_db()?;
            return Ok(UpdateRefBatchOutcome::Applied(Vec::new()));
        }

        let req_owned = req.clone();
        self.run_write_conditional(move |wtx| {
            let zero_oid = ObjectHash::zero_str(req_owned.hash_kind);
            let committer_name = match &req_owned.reflog_meta.committer_name {
                Some(name) => name.clone(),
                None => read_config_value_in_wtx(wtx, "user.name")?
                    .unwrap_or_else(|| "mega".to_string()),
            };
            let committer_email = match &req_owned.reflog_meta.committer_email {
                Some(email) => email.clone(),
                None => read_config_value_in_wtx(wtx, "user.email")?
                    .unwrap_or_else(|| "admin@mega.org".to_string()),
            };

            let mut ref_table = wtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table for batch update"))?;
            let sym_table_opt = if has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
                Some(wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open symbolic_reference table for batch read")
                })?)
            } else {
                None
            };
            let pseudo_table_opt = if has_table_in_wtx(wtx, PSEUDO_REFERENCE_TABLE_NAME)? {
                Some(wtx.open_table(PSEUDO_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open pseudo_reference table for batch read")
                })?)
            } else {
                None
            };
            let generic_table_opt = if has_table_in_wtx(wtx, GENERIC_REFERENCE_TABLE_NAME)? {
                Some(wtx.open_table(GENERIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open generic_reference table for batch read")
                })?)
            } else {
                None
            };

            let has_head = req_owned
                .commands
                .iter()
                .any(|cmd| cmd.target == UpdateRefBatchTarget::Head);
            let mut scoped_head = if has_head {
                match read_scoped_head_opt_in_ref_table(
                    &ref_table,
                    req_owned.worktree_id.as_deref(),
                    req_owned.hash_kind,
                )? {
                    Ok(head) => head,
                    Err(rejection) => {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: None,
                                rejection,
                            },
                        ));
                    }
                }
            } else {
                None
            };
            let mut scoped_head_loaded = has_head;
            let remote_heads = load_remote_heads_in_ref_table(&ref_table, &req_owned.commands)?;

            if let Err(rejection) = update_ref_check_canonical_aliases(
                &req_owned.commands,
                scoped_head.as_ref(),
                &remote_heads,
            ) {
                return Ok((
                    false,
                    UpdateRefBatchOutcome::Rejected {
                        failed_index: None,
                        rejection,
                    },
                ));
            }

            let mut ref_mutations: Vec<(RefKey, Option<RefTarget>, bool)> = Vec::new();
            let mut symref_mutations: Vec<(String, Option<String>, Option<String>)> = Vec::new();
            let mut pseudo_ref_mutations: Vec<(String, Option<String>, Option<String>)> =
                Vec::new();
            let mut generic_ref_mutations: Vec<(String, Option<String>)> = Vec::new();
            let mut created_or_updated_local: Vec<(usize, String)> = Vec::new();
            let mut created_or_updated_tags: Vec<(usize, String)> = Vec::new();
            let mut created_or_updated_generic: Vec<(usize, String)> = Vec::new();
            let mut branch_metadata_deletes: Vec<String> = Vec::new();
            let mut reflog_writes: Vec<ReflogWrite> = Vec::new();
            let mut outcomes: Vec<UpdateRefCommandOutcome> =
                Vec::with_capacity(req_owned.commands.len());

            let make_log = |ref_name: String,
                            old_oid: String,
                            new_oid: String,
                            worktree_id: Option<String>| ReflogWrite {
                ref_name,
                old_oid,
                new_oid,
                timestamp: req_owned.reflog_meta.timestamp,
                committer_name: committer_name.clone(),
                committer_email: committer_email.clone(),
                action: req_owned.reflog_meta.action.clone(),
                message: req_owned.reflog_meta.message.clone(),
                worktree_id,
            };

            for (idx, cmd) in req_owned.commands.iter().enumerate() {
                let full_ref = cmd.target.full_ref_name();

                // 1. Symbolic-ref commands (`symref-create`, `symref-update`, `symref-delete`, `symref-verify`).
                if cmd.op.is_symref() {
                    if matches!(
                        cmd.op,
                        UpdateRefBatchOp::SymrefDelete { .. }
                            | UpdateRefBatchOp::SymrefVerify { .. }
                    ) && !cmd.no_deref
                    {
                        let kw = if matches!(cmd.op, UpdateRefBatchOp::SymrefDelete { .. }) {
                            "symref-delete"
                        } else {
                            "symref-verify"
                        };
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(format!(
                                    "{kw}: cannot operate with deref mode"
                                )),
                            },
                        ));
                    }
                    let effective_target =
                        if matches!(cmd.op, UpdateRefBatchOp::SymrefUpdate { .. }) && !cmd.no_deref
                        {
                            match deref_target_in_tables(
                                &ref_table,
                                sym_table_opt.as_ref(),
                                pseudo_table_opt.as_ref(),
                                generic_table_opt.as_ref(),
                                &cmd.target,
                                req_owned.worktree_id.as_deref(),
                                req_owned.hash_kind,
                            )? {
                                Ok((t, _, _)) => t,
                                Err(rejection) => {
                                    return Ok((
                                        false,
                                        UpdateRefBatchOutcome::Rejected {
                                            failed_index: Some(idx),
                                            rejection,
                                        },
                                    ));
                                }
                            }
                        } else {
                            cmd.target.clone()
                        };
                    let eff_name = effective_target.full_ref_name();
                    let state = match read_ref_state_in_tables(
                        &ref_table,
                        sym_table_opt.as_ref(),
                        pseudo_table_opt.as_ref(),
                        generic_table_opt.as_ref(),
                        &effective_target,
                        req_owned.worktree_id.as_deref(),
                        req_owned.hash_kind,
                    )? {
                        Ok(s) => s,
                        Err(rejection) => {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                    };
                    match &cmd.op {
                        UpdateRefBatchOp::SymrefVerify { expected } => {
                            let exp = expected
                                .as_ref()
                                .unwrap_or(&UpdateRefSymrefExpected::MustNotExist);
                            if let Err(rejection) = update_ref_check_symref_expected(
                                &eff_name,
                                Some(exp),
                                &state,
                                req_owned.hash_kind,
                            ) {
                                return Ok((
                                    false,
                                    UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection,
                                    },
                                ));
                            }
                            let old_val = match state {
                                BatchRefState::Absent => None,
                                BatchRefState::Direct(o) => Some(o),
                                BatchRefState::Symbolic(t) => Some(format!("ref:{t}")),
                            };
                            outcomes.push(UpdateRefCommandOutcome {
                                old: old_val.clone(),
                                new: old_val,
                            });
                        }
                        UpdateRefBatchOp::SymrefDelete { expected } => {
                            if let BatchRefState::Direct(_) = &state
                                && !matches!(expected, Some(UpdateRefSymrefExpected::Oid(_)))
                            {
                                return Ok((
                                    false,
                                    UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection: UpdateRefBatchRejection::Storage(format!(
                                            "cannot lock ref '{eff_name}': expected symref, found regular ref"
                                        )),
                                    },
                                ));
                            }
                            if let Err(rejection) = update_ref_check_symref_expected(
                                &eff_name,
                                expected.as_ref(),
                                &state,
                                req_owned.hash_kind,
                            ) {
                                return Ok((
                                    false,
                                    UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection,
                                    },
                                ));
                            }
                            match &effective_target {
                                UpdateRefBatchTarget::Head => {
                                    if !matches!(state, BatchRefState::Absent) {
                                        ref_mutations.push((
                                            RefKey::LocalHead {
                                                worktree_id: req_owned.worktree_id.clone(),
                                            },
                                            None,
                                            true,
                                        ));
                                    }
                                }
                                UpdateRefBatchTarget::RemoteHead { remote } => {
                                    if !matches!(state, BatchRefState::Absent) {
                                        ref_mutations.push((
                                            RefKey::RemoteHead {
                                                remote: remote.clone(),
                                            },
                                            None,
                                            true,
                                        ));
                                    }
                                }
                                _ => {
                                    if matches!(state, BatchRefState::Symbolic(_)) {
                                        symref_mutations.push((
                                            eff_name,
                                            None,
                                            req_owned.worktree_id.clone(),
                                        ));
                                    }
                                }
                            }
                            let old_val = match state {
                                BatchRefState::Symbolic(t) => Some(format!("ref:{t}")),
                                BatchRefState::Direct(o) => Some(o),
                                BatchRefState::Absent => None,
                            };
                            outcomes.push(UpdateRefCommandOutcome {
                                old: old_val,
                                new: None,
                            });
                        }
                        UpdateRefBatchOp::SymrefCreate { new_target }
                        | UpdateRefBatchOp::SymrefUpdate { new_target, .. } => {
                            let expected_opt = match &cmd.op {
                                UpdateRefBatchOp::SymrefCreate { .. } => {
                                    Some(UpdateRefSymrefExpected::MustNotExist)
                                }
                                UpdateRefBatchOp::SymrefUpdate { expected, .. } => expected.clone(),
                                _ => None,
                            };
                            if let Err(rejection) = update_ref_check_symref_expected(
                                &eff_name,
                                expected_opt.as_ref(),
                                &state,
                                req_owned.hash_kind,
                            ) {
                                return Ok((
                                    false,
                                    UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection,
                                    },
                                ));
                            }
                            match &effective_target {
                                UpdateRefBatchTarget::Head => {
                                    let stored = head_symbolic_stored_target(new_target);
                                    ref_mutations.push((
                                        RefKey::LocalHead {
                                            worktree_id: req_owned.worktree_id.clone(),
                                        },
                                        Some(RefTarget::Symbolic(stored)),
                                        true,
                                    ));
                                }
                                UpdateRefBatchTarget::RemoteHead { remote } => {
                                    let stored =
                                        remote_head_symbolic_stored_target(remote, new_target);
                                    ref_mutations.push((
                                        RefKey::RemoteHead {
                                            remote: remote.clone(),
                                        },
                                        Some(RefTarget::Symbolic(stored)),
                                        true,
                                    ));
                                }
                                _ => {
                                    if matches!(state, BatchRefState::Direct(_)) {
                                        if let UpdateRefBatchTarget::Generic { name } =
                                            &effective_target
                                        {
                                            generic_ref_mutations.push((name.clone(), None));
                                        } else if let Some(direct_key) = direct_ref_key_for_target(
                                            &ref_table,
                                            &effective_target,
                                            req_owned.worktree_id.as_deref(),
                                        )? {
                                            ref_mutations.push((direct_key, None, true));
                                        }
                                    }
                                    symref_mutations.push((
                                        eff_name,
                                        Some(new_target.clone()),
                                        req_owned.worktree_id.clone(),
                                    ));
                                }
                            }
                            let old_val = match state {
                                BatchRefState::Symbolic(t) => Some(format!("ref:{t}")),
                                BatchRefState::Direct(o) => Some(o),
                                BatchRefState::Absent => None,
                            };
                            outcomes.push(UpdateRefCommandOutcome {
                                old: old_val,
                                new: Some(format!("ref:{new_target}")),
                            });
                        }
                        _ => {}
                    }
                    continue;
                }

                // 2. Direct verify command.
                if let UpdateRefBatchOp::Verify { expected } = &cmd.op {
                    let current = match read_target_current_in_tables(
                        &ref_table,
                        sym_table_opt.as_ref(),
                        pseudo_table_opt.as_ref(),
                        generic_table_opt.as_ref(),
                        &cmd.target,
                        cmd.no_deref,
                        req_owned.worktree_id.as_deref(),
                        req_owned.hash_kind,
                    )? {
                        Ok(v) => v,
                        Err(rejection) => {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                    };
                    if let Err(rejection) = update_ref_check_verify(
                        &full_ref,
                        expected.as_ref(),
                        &current,
                        req_owned.hash_kind,
                    ) {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection,
                            },
                        ));
                    }
                    outcomes.push(UpdateRefCommandOutcome {
                        old: current.clone(),
                        new: current,
                    });
                    continue;
                }

                // 3. Direct update / create / delete command.
                let (new_value, expected_owned): (Option<&str>, Option<UpdateRefExpected>) =
                    match &cmd.op {
                        UpdateRefBatchOp::Update { new_oid, expected } => {
                            (Some(new_oid.as_str()), expected.clone())
                        }
                        UpdateRefBatchOp::Create { new_oid } => (
                            Some(new_oid.as_str()),
                            Some(UpdateRefExpected::MustNotExist),
                        ),
                        UpdateRefBatchOp::Delete { expected } => (None, expected.clone()),
                        _ => continue,
                    };

                let (effective_target, current_for_cas, via_attached_head) = if cmd.no_deref {
                    let cur = match read_target_current_in_tables(
                        &ref_table,
                        sym_table_opt.as_ref(),
                        pseudo_table_opt.as_ref(),
                        generic_table_opt.as_ref(),
                        &cmd.target,
                        true,
                        req_owned.worktree_id.as_deref(),
                        req_owned.hash_kind,
                    )? {
                        Ok(v) => v,
                        Err(rejection) => {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                    };
                    (cmd.target.clone(), cur, false)
                } else {
                    if cmd.target == UpdateRefBatchTarget::Head && scoped_head.is_none() {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(
                                    missing_local_head_detail(req_owned.worktree_id.as_deref()),
                                ),
                            },
                        ));
                    }
                    match deref_target_in_tables(
                        &ref_table,
                        sym_table_opt.as_ref(),
                        pseudo_table_opt.as_ref(),
                        generic_table_opt.as_ref(),
                        &cmd.target,
                        req_owned.worktree_id.as_deref(),
                        req_owned.hash_kind,
                    )? {
                        Ok(triple) => triple,
                        Err(rejection) => {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                    }
                };

                if matches!(&effective_target, UpdateRefBatchTarget::LocalBranch { .. })
                    && !scoped_head_loaded
                {
                    scoped_head = match read_scoped_head_opt_in_ref_table(
                        &ref_table,
                        req_owned.worktree_id.as_deref(),
                        req_owned.hash_kind,
                    )? {
                        Ok(head) => head,
                        Err(rejection) => {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                    };
                    scoped_head_loaded = true;
                }

                let eff_full_ref = effective_target.full_ref_name();
                let via_attached_head = via_attached_head
                    || match (&effective_target, scoped_head.as_ref()) {
                        (
                            UpdateRefBatchTarget::LocalBranch { .. },
                            Some(RefTarget::Symbolic(_)),
                        ) => match deref_target_in_tables(
                            &ref_table,
                            sym_table_opt.as_ref(),
                            pseudo_table_opt.as_ref(),
                            generic_table_opt.as_ref(),
                            &UpdateRefBatchTarget::Head,
                            req_owned.worktree_id.as_deref(),
                            req_owned.hash_kind,
                        )? {
                            Ok((head_target, _, _)) => head_target == effective_target,
                            Err(rejection) => {
                                return Ok((
                                    false,
                                    UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection,
                                    },
                                ));
                            }
                        },
                        _ => false,
                    };

                // If `--no-deref` targets a ref that is currently a `symbolic_reference` row:
                // verify CAS against dereferenced OID, schedule symref removal, and either
                // finish (delete) or fall through to insert the direct ref.
                let mut cas_already_checked = false;
                if cmd.no_deref
                    && !matches!(
                        effective_target,
                        UpdateRefBatchTarget::Head
                            | UpdateRefBatchTarget::RemoteHead { .. }
                            | UpdateRefBatchTarget::PseudoRef { .. }
                    )
                    && read_symbolic_ref_in_opt_table(
                        sym_table_opt.as_ref(),
                        &eff_full_ref,
                        req_owned.worktree_id.as_deref(),
                    )?
                    .is_some()
                {
                    if matches!(cmd.op, UpdateRefBatchOp::Create { .. }) {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::MustNotExist {
                                    ref_name: full_ref,
                                    actual: current_for_cas.unwrap_or_else(|| zero_oid.clone()),
                                },
                            },
                        ));
                    }
                    if let Err(rejection) = update_ref_check_cas(
                        &full_ref,
                        expected_owned.as_ref(),
                        &current_for_cas,
                        req_owned.hash_kind,
                    ) {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection,
                            },
                        ));
                    }
                    cas_already_checked = true;
                    symref_mutations.push((
                        eff_full_ref.clone(),
                        None,
                        req_owned.worktree_id.clone(),
                    ));
                    if new_value.is_none() {
                        let old_for_log =
                            current_for_cas.clone().unwrap_or_else(|| zero_oid.clone());
                        reflog_writes.push(make_log(
                            eff_full_ref,
                            old_for_log,
                            zero_oid.clone(),
                            None,
                        ));
                        outcomes.push(UpdateRefCommandOutcome {
                            old: current_for_cas,
                            new: None,
                        });
                        continue;
                    }
                }

                match &effective_target {
                    UpdateRefBatchTarget::LocalBranch { name } => {
                        if let Some(other) = find_checked_out_elsewhere_in_ref_table(
                            &ref_table,
                            name,
                            req_owned.worktree_id.as_deref(),
                        )? {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection: UpdateRefBatchRejection::CheckedOutElsewhere {
                                        ref_name: eff_full_ref,
                                        branch: name.clone(),
                                        worktree: other,
                                    },
                                },
                            ));
                        }
                        if let Err(rejection) = check_branch_policy_in_wtx(wtx, name) {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        let direct_current =
                            match read_local_branch_oid_in_ref_table(&ref_table, name)? {
                                Ok(v) => v,
                                Err(rejection) => {
                                    return Ok((
                                        false,
                                        UpdateRefBatchOutcome::Rejected {
                                            failed_index: Some(idx),
                                            rejection,
                                        },
                                    ));
                                }
                            };
                        let current = if cas_already_checked {
                            current_for_cas.clone()
                        } else {
                            direct_current.clone()
                        };
                        if !cas_already_checked
                            && let Err(rejection) = update_ref_check_cas(
                                &full_ref,
                                expected_owned.as_ref(),
                                &current,
                                req_owned.hash_kind,
                            )
                        {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }

                        let key = RefKey::LocalBranch { name: name.clone() };
                        if let Some(new_oid) = new_value {
                            let changed = direct_current.as_deref() != Some(new_oid);
                            ref_mutations.push((
                                key,
                                Some(RefTarget::Direct(new_oid.to_string())),
                                changed,
                            ));
                            created_or_updated_local.push((idx, name.clone()));
                            let old_for_log = current.clone().unwrap_or_else(|| zero_oid.clone());
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_for_log.clone(),
                                new_oid.to_string(),
                                None,
                            ));
                            if via_attached_head {
                                reflog_writes.push(make_log(
                                    REFLOG_HEAD_REF_NAME.to_string(),
                                    old_for_log,
                                    new_oid.to_string(),
                                    req_owned.worktree_id.clone(),
                                ));
                            }
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current,
                                new: Some(new_oid.to_string()),
                            });
                        } else if let Some(old_oid) = current {
                            ref_mutations.push((key, None, true));
                            branch_metadata_deletes.push(name.clone());
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_oid.clone(),
                                zero_oid.clone(),
                                None,
                            ));
                            if via_attached_head {
                                reflog_writes.push(make_log(
                                    REFLOG_HEAD_REF_NAME.to_string(),
                                    old_oid.clone(),
                                    zero_oid.clone(),
                                    req_owned.worktree_id.clone(),
                                ));
                            }
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                    UpdateRefBatchTarget::Generic { name } => {
                        let direct_current =
                            read_generic_ref_in_opt_table(generic_table_opt.as_ref(), name)?;
                        let current = if cas_already_checked {
                            current_for_cas.clone()
                        } else {
                            direct_current.clone()
                        };
                        if !cas_already_checked
                            && let Err(rejection) = update_ref_check_cas(
                                &full_ref,
                                expected_owned.as_ref(),
                                &current,
                                req_owned.hash_kind,
                            )
                        {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        if let Some(new_oid) = new_value {
                            generic_ref_mutations.push((name.clone(), Some(new_oid.to_string())));
                            created_or_updated_generic.push((idx, name.clone()));
                            let old_for_log = current.clone().unwrap_or_else(|| zero_oid.clone());
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_for_log,
                                new_oid.to_string(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current,
                                new: Some(new_oid.to_string()),
                            });
                        } else if let Some(old_oid) = current {
                            generic_ref_mutations.push((name.clone(), None));
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_oid.clone(),
                                zero_oid.clone(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                    UpdateRefBatchTarget::PseudoRef { name } => {
                        let current = read_pseudo_ref_in_opt_table(
                            pseudo_table_opt.as_ref(),
                            name,
                            req_owned.worktree_id.as_deref(),
                        )?;
                        if let Err(rejection) = update_ref_check_cas(
                            &full_ref,
                            expected_owned.as_ref(),
                            &current,
                            req_owned.hash_kind,
                        ) {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        if let Some(new_oid) = new_value {
                            pseudo_ref_mutations.push((
                                name.clone(),
                                Some(new_oid.to_string()),
                                req_owned.worktree_id.clone(),
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current,
                                new: Some(new_oid.to_string()),
                            });
                        } else if let Some(old_oid) = current {
                            pseudo_ref_mutations.push((
                                name.clone(),
                                None,
                                req_owned.worktree_id.clone(),
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                    UpdateRefBatchTarget::RootSymref { name } => {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(format!(
                                    "cannot write direct OID to root symbolic ref '{name}'"
                                )),
                            },
                        ));
                    }
                    UpdateRefBatchTarget::RemoteHead { remote } => {
                        if let Err(rejection) = update_ref_check_cas(
                            &full_ref,
                            expected_owned.as_ref(),
                            &current_for_cas,
                            req_owned.hash_kind,
                        ) {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        let key = RefKey::RemoteHead {
                            remote: remote.clone(),
                        };
                        let existing_row = ref_table
                            .get(encode_ref_key(&key))
                            .map_err(|err| map_redb_storage_err(err, "read remote HEAD in batch"))?
                            .map(|g| decode_ref_target(g.value()))
                            .transpose()?;
                        if let Some(new_oid) = new_value {
                            let new_target = RefTarget::Direct(new_oid.to_string());
                            let changed = existing_row.as_ref() != Some(&new_target);
                            ref_mutations.push((key, Some(new_target), changed));
                            let old_for_log =
                                current_for_cas.clone().unwrap_or_else(|| zero_oid.clone());
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_for_log,
                                new_oid.to_string(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current_for_cas,
                                new: Some(new_oid.to_string()),
                            });
                        } else if existing_row.is_some() {
                            let old_oid = current_for_cas.unwrap_or_else(|| zero_oid.clone());
                            ref_mutations.push((key, None, true));
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_oid.clone(),
                                zero_oid.clone(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                    UpdateRefBatchTarget::RemoteBranch { remote, name } => {
                        let (key, direct_current) =
                            match resolve_remote_branch_in_ref_table(&ref_table, remote, name)? {
                                Ok(pair) => pair,
                                Err(rejection) => {
                                    return Ok((
                                        false,
                                        UpdateRefBatchOutcome::Rejected {
                                            failed_index: Some(idx),
                                            rejection,
                                        },
                                    ));
                                }
                            };
                        let current = if cas_already_checked {
                            current_for_cas.clone()
                        } else {
                            direct_current.clone()
                        };
                        if !cas_already_checked
                            && let Err(rejection) = update_ref_check_cas(
                                &full_ref,
                                expected_owned.as_ref(),
                                &current,
                                req_owned.hash_kind,
                            )
                        {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        if let Some(new_oid) = new_value {
                            let changed = direct_current.as_deref() != Some(new_oid);
                            ref_mutations.push((
                                key,
                                Some(RefTarget::Direct(new_oid.to_string())),
                                changed,
                            ));
                            let old_for_log = current.clone().unwrap_or_else(|| zero_oid.clone());
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_for_log,
                                new_oid.to_string(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current,
                                new: Some(new_oid.to_string()),
                            });
                        } else if let Some(old_oid) = current {
                            ref_mutations.push((key, None, true));
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_oid.clone(),
                                zero_oid.clone(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                    UpdateRefBatchTarget::Tag { .. } => {
                        let key = RefKey::Tag {
                            name: eff_full_ref.clone(),
                        };
                        let direct_current = match ref_table
                            .get(encode_ref_key(&key))
                            .map_err(|err| map_redb_storage_err(err, "read tag ref in batch"))?
                        {
                            Some(guard) => match decode_ref_target(guard.value())? {
                                RefTarget::Direct(oid) | RefTarget::Symbolic(oid) => Some(oid),
                            },
                            None => None,
                        };
                        let current = if cas_already_checked {
                            current_for_cas.clone()
                        } else {
                            direct_current.clone()
                        };
                        if !cas_already_checked
                            && let Err(rejection) = update_ref_check_cas(
                                &full_ref,
                                expected_owned.as_ref(),
                                &current,
                                req_owned.hash_kind,
                            )
                        {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        if let Some(new_oid) = new_value {
                            created_or_updated_tags.push((idx, eff_full_ref.clone()));
                            let changed = direct_current.as_deref() != Some(new_oid);
                            ref_mutations.push((
                                key,
                                Some(RefTarget::Direct(new_oid.to_string())),
                                changed,
                            ));
                            let old_for_log = current.clone().unwrap_or_else(|| zero_oid.clone());
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_for_log,
                                new_oid.to_string(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current,
                                new: Some(new_oid.to_string()),
                            });
                        } else if let Some(old_oid) = current {
                            ref_mutations.push((key, None, true));
                            reflog_writes.push(make_log(
                                eff_full_ref,
                                old_oid.clone(),
                                zero_oid.clone(),
                                None,
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                    UpdateRefBatchTarget::Head => {
                        if let Err(rejection) = update_ref_check_cas(
                            REFLOG_HEAD_REF_NAME,
                            expected_owned.as_ref(),
                            &current_for_cas,
                            req_owned.hash_kind,
                        ) {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                },
                            ));
                        }
                        let key = RefKey::LocalHead {
                            worktree_id: req_owned.worktree_id.clone(),
                        };
                        let existing_row = ref_table
                            .get(encode_ref_key(&key))
                            .map_err(|err| map_redb_storage_err(err, "read HEAD in batch"))?
                            .map(|g| decode_ref_target(g.value()))
                            .transpose()?;
                        if let Some(new_oid) = new_value {
                            let new_target = RefTarget::Direct(new_oid.to_string());
                            let changed = existing_row.as_ref() != Some(&new_target);
                            ref_mutations.push((key, Some(new_target), changed));
                            let old_for_log =
                                current_for_cas.clone().unwrap_or_else(|| zero_oid.clone());
                            reflog_writes.push(make_log(
                                REFLOG_HEAD_REF_NAME.to_string(),
                                old_for_log,
                                new_oid.to_string(),
                                req_owned.worktree_id.clone(),
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: current_for_cas,
                                new: Some(new_oid.to_string()),
                            });
                        } else if existing_row.is_some() {
                            let old_oid = current_for_cas.unwrap_or_else(|| zero_oid.clone());
                            ref_mutations.push((key, None, true));
                            reflog_writes.push(make_log(
                                REFLOG_HEAD_REF_NAME.to_string(),
                                old_oid.clone(),
                                zero_oid.clone(),
                                req_owned.worktree_id.clone(),
                            ));
                            outcomes.push(UpdateRefCommandOutcome {
                                old: Some(old_oid),
                                new: None,
                            });
                        } else {
                            outcomes.push(UpdateRefCommandOutcome {
                                old: None,
                                new: None,
                            });
                        }
                    }
                }
            }

            // Release read handles on optional tables before Phase 2 mutations and
            // SY-14 conflict checks (which open `SYMBOLIC_REFERENCE_TABLE` on `wtx`).
            drop(sym_table_opt);
            drop(pseudo_table_opt);
            drop(generic_table_opt);

            #[cfg(all(test,feature="test-bridge-hooks"))]
            for (name,symbolic) in generic_ref_mutations.iter().filter(|(_,o)|o.is_some()).map(|(n,_)|(n,false))
                .chain(symref_mutations.iter().filter(|(_,o,_)|o.is_some()).map(|(n,_,_)|(n,true))) {
                if let Err(e)=candidate::check_new(wtx,name,symbolic) {
                    return Ok((false,UpdateRefBatchOutcome::Rejected{failed_index:None,rejection:UpdateRefBatchRejection::Storage(e.to_string())}));
                }
            }
            // Phase 2a: Apply ALL deletions first so direct<->symbolic replacements
            // and parent/child swaps within a single batch never hit stale conflicts.
            for (key, new_target, changed) in &ref_mutations {
                if *changed && new_target.is_none() {
                    let encoded_key = encode_ref_key(key);
                    let _ = ref_table.remove(encoded_key).map_err(|err| {
                        map_redb_storage_err(err, "delete reference in atomic batch")
                    })?;
                }
            }
            if symref_mutations.iter().any(|(_, t, _)| t.is_none())
                && has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)?
            {
                let mut sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open symbolic_reference table for batch delete")
                })?;
                for (name, new_target, wt) in &symref_mutations {
                    if new_target.is_none() {
                        let scope_str = symbolic_scope_key(name, wt.as_deref());
                        let _ = sym_table.remove((name.as_str(), scope_str)).map_err(|err| {
                            map_redb_storage_err(err, "delete symbolic_reference in atomic batch")
                        })?;
                    }
                }
            }
            if pseudo_ref_mutations.iter().any(|(_, o, _)| o.is_none())
                && has_table_in_wtx(wtx, PSEUDO_REFERENCE_TABLE_NAME)?
            {
                let mut pseudo_table = wtx.open_table(PSEUDO_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open pseudo_reference table for batch delete")
                })?;
                for (name, new_oid, wt) in &pseudo_ref_mutations {
                    if new_oid.is_none() {
                        let scope_str = wt.as_deref().unwrap_or("");
                        let _ = pseudo_table
                            .remove((name.as_str(), scope_str))
                            .map_err(|err| {
                                map_redb_storage_err(err, "delete pseudo_reference in atomic batch")
                            })?;
                    }
                }
            }
            if generic_ref_mutations.iter().any(|(_, o)| o.is_none())
                && has_table_in_wtx(wtx, GENERIC_REFERENCE_TABLE_NAME)?
            {
                let mut generic_table = wtx.open_table(GENERIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open generic_reference table for batch delete")
                })?;
                for (name, new_oid) in &generic_ref_mutations {
                    if new_oid.is_none() {
                        let _ = generic_table.remove(name.as_str()).map_err(|err| {
                            map_redb_storage_err(err, "delete generic_reference in atomic batch")
                        })?;
                    }
                }
            }

            // Phase 2b: Enforce SY-14 cross-table exclusivity for direct ref writes
            // against `SYMBOLIC_REFERENCE_TABLE`, then apply direct insertions/updates.
            if has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
                for (key, new_target, changed) in &ref_mutations {
                    if *changed
                        && new_target.is_some()
                        && let Err(err) = check_ref_key_against_symbolic_table_in_wtx(wtx, key)
                    {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: None,
                                rejection: UpdateRefBatchRejection::Storage(err.to_string()),
                            },
                        ));
                    }
                }
            }
            for (key, new_target, changed) in &ref_mutations {
                if !changed {
                    continue;
                }
                if let Some(target) = new_target {
                    let encoded_key = encode_ref_key(key);
                    let encoded_val = encode_versioned(
                        GIT_REF_CODEC_VERSION,
                        &RefTargetStored {
                            target: target.clone(),
                        },
                    )?;
                    ref_table
                        .insert(encoded_key, encoded_val.as_slice())
                        .map_err(|err| {
                            map_redb_storage_err(err, "write reference in atomic batch")
                        })?;
                }
            }

            // Phase 2c: Apply symbolic_reference insertions/updates with SY-14 checks.
            if symref_mutations.iter().any(|(_, t, _)| t.is_some()) {
                let mut sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open symbolic_reference table for batch write")
                })?;
                for (name, new_target, wt) in &symref_mutations {
                    if let Some(target) = new_target {
                        let scope_str = symbolic_scope_key(name, wt.as_deref());
                        if let Err(err) = check_symbolic_ref_conflicts_in_wtx(
                            &ref_table, &sym_table, name, scope_str,
                        )
                        .and_then(|()| {
                            check_symbolic_ref_against_generic_table_in_wtx(wtx, name)
                        }) {
                            return Ok((
                                false,
                                UpdateRefBatchOutcome::Rejected {
                                    failed_index: None,
                                    rejection: UpdateRefBatchRejection::Storage(err.to_string()),
                                },
                            ));
                        }
                        let encoded = encode_versioned(
                            GIT_SYMBOLIC_REF_CODEC_VERSION,
                            &SymbolicRefStoredRow {
                                target: target.clone(),
                            },
                        )?;
                        sym_table
                            .insert((name.as_str(), scope_str), encoded.as_slice())
                            .map_err(|err| {
                                map_redb_storage_err(
                                    err,
                                    "write symbolic_reference in atomic batch",
                                )
                            })?;
                    }
                }
            }

            // Phase 2d: Apply pseudo_reference insertions/updates.
            if pseudo_ref_mutations.iter().any(|(_, o, _)| o.is_some()) {
                let mut pseudo_table = wtx.open_table(PSEUDO_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open pseudo_reference table for batch write")
                })?;
                for (name, new_oid, wt) in &pseudo_ref_mutations {
                    if let Some(oid) = new_oid {
                        let scope_str = wt.as_deref().unwrap_or("");
                        let encoded = encode_versioned(
                            GIT_PSEUDO_REF_CODEC_VERSION,
                            &PseudoRefStoredRow {
                                target_oid: oid.clone(),
                            },
                        )?;
                        pseudo_table
                            .insert((name.as_str(), scope_str), encoded.as_slice())
                            .map_err(|err| {
                                map_redb_storage_err(err, "write pseudo_reference in atomic batch")
                            })?;
                    }
                }
            }

            // Phase 2e: Apply generic_reference insertions/updates with SY-14 symref checks.
            if generic_ref_mutations.iter().any(|(_, o)| o.is_some()) {
                for (name, new_oid) in &generic_ref_mutations {
                    if new_oid.is_some()
                        && let Err(err) = check_generic_ref_against_symbolic_table_in_wtx(wtx, name)
                    {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: None,
                                rejection: UpdateRefBatchRejection::Storage(err.to_string()),
                            },
                        ));
                    }
                }
                let mut generic_table = wtx.open_table(GENERIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open generic_reference table for batch write")
                })?;
                for (name, new_oid) in &generic_ref_mutations {
                    if let Some(oid) = new_oid {
                        let encoded = encode_versioned(
                            GIT_GENERIC_REF_CODEC_VERSION,
                            &GenericRefStoredRow {
                                target_oid: oid.clone(),
                            },
                        )?;
                        generic_table
                            .insert(name.as_str(), encoded.as_slice())
                            .map_err(|err| {
                                map_redb_storage_err(err, "write generic_reference in atomic batch")
                            })?;
                    }
                }
            }

            // Verify post-batch D/F namespace exclusivity against live post-mutation
            // local branches before committing.
            if !created_or_updated_local.is_empty() {
                let mut live_names = Vec::new();
                let range = ref_table
                    .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan local branches for atomic batch D/F check")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(
                            err,
                            "read local branch key during atomic batch D/F check",
                        )
                    })?;
                    live_names.push(k.value().2.to_string());
                }
                for (idx, branch_name) in &created_or_updated_local {
                    if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                        branch_name,
                        live_names.iter().map(String::as_str),
                        Some(branch_name.as_str()),
                    ) {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(*idx),
                                rejection: UpdateRefBatchRejection::NamespaceConflict {
                                    ref_name: format!("refs/heads/{branch_name}"),
                                    conflicting,
                                },
                            },
                        ));
                    }
                }
            }

            // Verify post-batch D/F namespace exclusivity against live post-mutation
            // `refs/tags/*` entries before committing.
            if !created_or_updated_tags.is_empty() {
                let mut live_tags = Vec::new();
                let range = ref_table
                    .range((REF_TAG_TAG, "", "")..(REF_TAG_TAG + 1, "", ""))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan tags for atomic batch D/F check")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read tag key during atomic batch D/F check")
                    })?;
                    let stored = k.value().2;
                    let normalized = if stored.starts_with("refs/tags/") {
                        stored.to_string()
                    } else {
                        format!("refs/tags/{stored}")
                    };
                    live_tags.push(normalized);
                }
                for (idx, tag_name) in &created_or_updated_tags {
                    if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                        tag_name,
                        live_tags.iter().map(String::as_str),
                        Some(tag_name.as_str()),
                    ) {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(*idx),
                                rejection: UpdateRefBatchRejection::NamespaceConflict {
                                    ref_name: tag_name.clone(),
                                    conflicting,
                                },
                            },
                        ));
                    }
                }
            }
            drop(ref_table);

            // Verify post-batch D/F namespace exclusivity for generic refs independently
            // of local branches so `refs/foo` and `refs/heads/refs/foo` coexist cleanly.
            if !created_or_updated_generic.is_empty()
                && has_table_in_wtx(wtx, GENERIC_REFERENCE_TABLE_NAME)?
            {
                let generic_table = wtx.open_table(GENERIC_REFERENCE_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open generic_reference table for atomic batch D/F")
                })?;
                let mut live_generic = Vec::new();
                for entry in generic_table.iter().map_err(|err| {
                    map_redb_storage_err(err, "scan generic_reference for atomic batch D/F")
                })? {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(
                            err,
                            "read generic_reference key during atomic batch D/F",
                        )
                    })?;
                    live_generic.push(k.value().to_string());
                }
                for (idx, generic_name) in &created_or_updated_generic {
                    if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                        generic_name,
                        live_generic.iter().map(String::as_str),
                        Some(generic_name.as_str()),
                    ) {
                        return Ok((
                            false,
                            UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(*idx),
                                rejection: UpdateRefBatchRejection::NamespaceConflict {
                                    ref_name: generic_name.clone(),
                                    conflicting,
                                },
                            },
                        ));
                    }
                }
            }

            // Bump per-ref generation counters for every changed ref key.
            for (key, _, changed) in &ref_mutations {
                if *changed {
                    bump_ref_gen_in_wtx(wtx, key)?;
                }
            }

            // Cascade-delete branch metadata inside the SAME WriteTransaction.
            for branch_name in &branch_metadata_deletes {
                let _ = delete_metadata_target_in_wtx(wtx, "branch", branch_name)?;
            }

            // Append ALL reflog entries inside the SAME WriteTransaction.
            if !reflog_writes.is_empty() {
                let marker = encode_versioned(GIT_REFLOG_INDEX_CODEC_VERSION, &ReflogIndexMarker)?;
                let mut reflog_table = wtx.open_table(REFLOG_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open reflog table for atomic batch write")
                })?;
                let mut idx_table = wtx.open_table(REFLOG_BY_REF_INDEX).map_err(|err| {
                    map_redb_table_err(err, "open reflog_by_ref index for atomic batch write")
                })?;
                for entry in reflog_writes {
                    let id = next_reflog_id(wtx)?;
                    let wt_scope = entry.worktree_id.clone().unwrap_or_default();
                    let ref_name_idx = entry.ref_name.clone();
                    let encoded = encode_versioned(
                        GIT_REFLOG_CODEC_VERSION,
                        &ReflogStoredRow {
                            ref_name: entry.ref_name,
                            old_oid: entry.old_oid,
                            new_oid: entry.new_oid,
                            timestamp: entry.timestamp,
                            committer_name: entry.committer_name,
                            committer_email: entry.committer_email,
                            action: entry.action,
                            message: entry.message,
                            worktree_id: entry.worktree_id,
                        },
                    )?;
                    reflog_table.insert(id, encoded.as_slice()).map_err(|err| {
                        map_redb_storage_err(err, "insert reflog entry in atomic batch")
                    })?;
                    idx_table
                        .insert(
                            (ref_name_idx.as_str(), wt_scope.as_str(), id),
                            marker.as_slice(),
                        )
                        .map_err(|err| {
                            map_redb_storage_err(err, "insert reflog_by_ref index in atomic batch")
                        })?;
                }
            }

            if !req_owned.notes_sync.is_empty()
                && let Err(rejection) = apply_notes_sync_in_wtx(wtx, &req_owned.notes_sync)?
            {
                return Ok((
                    false,
                    UpdateRefBatchOutcome::Rejected {
                        failed_index: None,
                        rejection,
                    },
                ));
            }

            Ok((true, UpdateRefBatchOutcome::Applied(outcomes)))
        })
        .await
    }

    async fn get_pseudo_ref(
        &self,
        name: &str,
        worktree_id: Option<&str>,
    ) -> StorageResult<Option<String>> {
        validate_non_empty_identifier(name, "pseudo-ref name")?;
        validate_worktree_filter(worktree_id)?;
        let name_owned = name.to_string();
        let wt_owned = worktree_id.map(str::to_string);
        self.run_read(move |rtx| {
            let pseudo_table = open_optional_read_table(
                rtx,
                PSEUDO_REFERENCE_TABLE,
                "open pseudo_reference table for read",
            )?;
            read_pseudo_ref_in_opt_table(pseudo_table.as_ref(), &name_owned, wt_owned.as_deref())
        })
        .await
    }

    async fn list_pseudo_refs(
        &self,
        worktree_id: Option<&str>,
    ) -> StorageResult<Vec<(String, String)>> {
        validate_worktree_filter(worktree_id)?;
        let wt_owned = worktree_id.unwrap_or("").to_string();
        self.run_read(move |rtx| {
            let Some(pseudo_table) = open_optional_read_table(
                rtx,
                PSEUDO_REFERENCE_TABLE,
                "open pseudo_reference table for list",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for entry in pseudo_table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate pseudo_reference rows"))?
            {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read pseudo_reference row"))?;
                let (name, scope) = k.value();
                if scope == wt_owned.as_str() {
                    let row = decode_pseudo_ref_row(v.value())?;
                    out.push((name.to_string(), row.target_oid));
                }
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        })
        .await
    }

    async fn delete_worktree_pseudo_refs(&self, worktree_id: &str) -> StorageResult<usize> {
        validate_non_empty_identifier(worktree_id, "worktree_id")?;
        let wt_owned = worktree_id.to_string();
        self.run_write_conditional(move |wtx| {
            if !has_table_in_wtx(wtx, PSEUDO_REFERENCE_TABLE_NAME)? {
                return Ok((false, 0));
            }
            let mut pseudo_table = wtx.open_table(PSEUDO_REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open pseudo_reference table for worktree cleanup")
            })?;
            let mut to_remove: Vec<String> = Vec::new();
            {
                for entry in pseudo_table
                    .iter()
                    .map_err(|err| map_redb_storage_err(err, "scan pseudo_reference for GC"))?
                {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read pseudo_reference key for GC")
                    })?;
                    let (name, scope) = k.value();
                    if scope == wt_owned.as_str() {
                        to_remove.push(name.to_string());
                    }
                }
            }
            let removed = to_remove.len();
            for name in &to_remove {
                let _ = pseudo_table
                    .remove((name.as_str(), wt_owned.as_str()))
                    .map_err(|err| {
                        map_redb_storage_err(err, "delete worktree pseudo_reference row")
                    })?;
            }
            Ok((removed > 0, removed))
        })
        .await
    }

    async fn list_symbolic_refs(
        &self,
        worktree_id: Option<&str>,
    ) -> StorageResult<Vec<(String, String)>> {
        validate_worktree_filter(worktree_id)?;
        let wt_owned = worktree_id.map(str::to_string);
        self.run_read(move |rtx| {
            let Some(sym_table) = open_optional_read_table(
                rtx,
                SYMBOLIC_REFERENCE_TABLE,
                "open symbolic_reference table for list",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for entry in sym_table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate symbolic_reference rows"))?
            {
                let (k, v) = entry
                    .map_err(|err| map_redb_storage_err(err, "read symbolic_reference row"))?;
                let (name, scope) = k.value();
                let include = match wt_owned.as_deref() {
                    None => scope.is_empty(),
                    Some(wt) => {
                        (name.starts_with("refs/") && scope.is_empty())
                            || (!name.starts_with("refs/") && scope == wt)
                    }
                };
                if include {
                    let row = decode_symbolic_ref_row(v.value())?;
                    out.push((name.to_string(), row.target));
                }
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        })
        .await
    }

    async fn get_generic_ref(&self, name: &str) -> StorageResult<Option<String>> {
        validate_non_empty_identifier(name, "generic ref name")?;
        let name_owned = name.to_string();
        self.run_read(move |rtx| {
            let generic_table = open_optional_read_table(
                rtx,
                GENERIC_REFERENCE_TABLE,
                "open generic_reference table for read",
            )?;
            read_generic_ref_in_opt_table(generic_table.as_ref(), &name_owned)
        })
        .await
    }

    async fn list_generic_refs(&self) -> StorageResult<Vec<(String, String)>> {
        self.run_read(move |rtx| {
            let Some(generic_table) = open_optional_read_table(
                rtx,
                GENERIC_REFERENCE_TABLE,
                "open generic_reference table for list",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for entry in generic_table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate generic_reference rows"))?
            {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read generic_reference row"))?;
                let row = decode_generic_ref_row(v.value())?;
                out.push((k.value().to_string(), row.target_oid));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        })
        .await
    }

    async fn publish_commit_fenced_atomic(
        &self,
        req: &FencedCommitRequest,
    ) -> StorageResult<FencedCommitOutcome> {
        validate_fenced_commit_request(req)?;
        let req_owned = req.clone();
        self.run_write_conditional(move |wtx| {
            let zero_oid = ObjectHash::zero_str(req_owned.hash_kind);
            let mut ref_table = wtx.open_table(REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open reference table for fenced commit publish")
            })?;

            let scoped_head = match read_scoped_head_in_ref_table(
                &ref_table,
                req_owned.worktree_id.as_deref(),
                req_owned.hash_kind,
            )? {
                Ok(head) => head,
                Err(UpdateRefBatchRejection::Storage(detail)) => {
                    return Err(StorageBackendError::BackendInternal { detail });
                }
                Err(other) => {
                    return Err(StorageBackendError::BackendInternal {
                        detail: format!("failed to read scoped HEAD: {other:?}"),
                    });
                }
            };

            if let Some(expected_ref) = &req_owned.expected_head_ref {
                let ref_matches = match (expected_ref, &scoped_head) {
                    (FencedExpectedHeadRef::Branch(expected), RefTarget::Symbolic(actual)) => {
                        actual == expected
                    }
                    (FencedExpectedHeadRef::Detached, RefTarget::Direct(_)) => true,
                    _ => false,
                };
                if !ref_matches {
                    return Ok((
                        false,
                        FencedCommitOutcome::FenceChanged {
                            detail: "HEAD reference drifted from expected commit fence".to_string(),
                        },
                    ));
                }
            }

            let (updated_key, ref_changed, branch_opt, previous_oid, reflog_writes_plan) =
                match scoped_head {
                    RefTarget::Symbolic(branch_name) => {
                        let existing_oid =
                            match read_local_branch_oid_in_ref_table(&ref_table, &branch_name)? {
                                Ok(v) => v,
                                Err(UpdateRefBatchRejection::Storage(detail)) => {
                                    return Err(StorageBackendError::BackendInternal { detail });
                                }
                                Err(other) => {
                                    return Err(StorageBackendError::BackendInternal {
                                        detail: format!(
                                            "failed to read local branch '{branch_name}': {other:?}"
                                        ),
                                    });
                                }
                            };
                        if let Some(expected_parent) = &req_owned.expected_parent {
                            let parent_matches = match expected_parent {
                                FencedExpectedParent::Commit(oid) => {
                                    existing_oid.as_deref() == Some(oid.as_str())
                                }
                                FencedExpectedParent::Unborn => existing_oid.is_none(),
                            };
                            if !parent_matches {
                                return Ok((
                                    false,
                                    FencedCommitOutcome::FenceChanged {
                                        detail: format!(
                                            "branch '{branch_name}' drifted from expected parent commit fence"
                                        ),
                                    },
                                ));
                            }
                        }
                        if let Some(other) = find_checked_out_elsewhere_in_ref_table(
                            &ref_table,
                            &branch_name,
                            req_owned.worktree_id.as_deref(),
                        )? {
                            return Ok((
                                false,
                                FencedCommitOutcome::CheckedOutElsewhere {
                                    branch: branch_name,
                                    worktree: other,
                                },
                            ));
                        }

                        // Enforce local branch D/F namespace exclusivity inside the same WriteTransaction.
                        let mut live_names = Vec::new();
                        let range = ref_table
                            .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
                            .map_err(|err| {
                                map_redb_storage_err(
                                    err,
                                    "scan local branches for fenced commit D/F check",
                                )
                            })?;
                        for entry in range {
                            let (k, _) = entry.map_err(|err| {
                                map_redb_storage_err(
                                    err,
                                    "read local branch key during fenced commit D/F check",
                                )
                            })?;
                            live_names.push(k.value().2.to_string());
                        }
                        if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                            &branch_name,
                            live_names.iter().map(String::as_str),
                            Some(branch_name.as_str()),
                        ) {
                            return Err(StorageBackendError::RefNamespaceConflict {
                                target: branch_name,
                                conflicting,
                            });
                        }

                        let branch_key = RefKey::LocalBranch {
                            name: branch_name.clone(),
                        };
                        validate_ref_key(&branch_key)?;
                        let new_target = RefTarget::Direct(req_owned.commit_id.clone());
                        validate_ref_target(&branch_key, &new_target)?;
                        let changed = existing_oid.as_deref() != Some(req_owned.commit_id.as_str());
                        if changed {
                            check_ref_key_against_symbolic_table_in_wtx(wtx, &branch_key)?;
                            let encoded_val = encode_versioned(
                                GIT_REF_CODEC_VERSION,
                                &RefTargetStored { target: new_target },
                            )?;
                            ref_table
                                .insert(encode_ref_key(&branch_key), encoded_val.as_slice())
                                .map_err(|err| {
                                    map_redb_storage_err(
                                        err,
                                        "write local branch in fenced commit publish",
                                    )
                                })?;
                        }
                        let old_oid = existing_oid.clone().unwrap_or(zero_oid);
                        let logs = vec![
                            (
                                REFLOG_HEAD_REF_NAME.to_string(),
                                old_oid.clone(),
                                req_owned.worktree_id.clone(),
                            ),
                            (format!("refs/heads/{branch_name}"), old_oid, None),
                        ];
                        (branch_key, changed, Some(branch_name), existing_oid, logs)
                    }
                    RefTarget::Direct(current_oid) => {
                        if let Some(expected_parent) = &req_owned.expected_parent {
                            let parent_matches = match expected_parent {
                                FencedExpectedParent::Commit(oid) => current_oid == *oid,
                                FencedExpectedParent::Unborn => false,
                            };
                            if !parent_matches {
                                return Ok((
                                    false,
                                    FencedCommitOutcome::FenceChanged {
                                        detail:
                                            "detached HEAD drifted from expected parent commit fence"
                                                .to_string(),
                                    },
                                ));
                            }
                        }
                        let head_key = RefKey::LocalHead {
                            worktree_id: req_owned.worktree_id.clone(),
                        };
                        validate_ref_key(&head_key)?;
                        let new_target = RefTarget::Direct(req_owned.commit_id.clone());
                        validate_ref_target(&head_key, &new_target)?;
                        let changed = current_oid != req_owned.commit_id;
                        if changed {
                            check_ref_key_against_symbolic_table_in_wtx(wtx, &head_key)?;
                            let encoded_val = encode_versioned(
                                GIT_REF_CODEC_VERSION,
                                &RefTargetStored { target: new_target },
                            )?;
                            ref_table
                                .insert(encode_ref_key(&head_key), encoded_val.as_slice())
                                .map_err(|err| {
                                    map_redb_storage_err(
                                        err,
                                        "write detached HEAD in fenced commit publish",
                                    )
                                })?;
                        }
                        let logs = vec![(
                            REFLOG_HEAD_REF_NAME.to_string(),
                            current_oid.clone(),
                            req_owned.worktree_id.clone(),
                        )];
                        (head_key, changed, None, Some(current_oid), logs)
                    }
                };

            drop(ref_table);

            if ref_changed {
                bump_ref_gen_in_wtx(wtx, &updated_key)?;
            }

            let committer_name = match &req_owned.reflog_meta.committer_name {
                Some(name) => name.clone(),
                None => read_config_value_in_wtx(wtx, "user.name")?
                    .unwrap_or_else(|| "mega".to_string()),
            };
            let committer_email = match &req_owned.reflog_meta.committer_email {
                Some(email) => email.clone(),
                None => read_config_value_in_wtx(wtx, "user.email")?
                    .unwrap_or_else(|| "admin@mega.org".to_string()),
            };

            let marker = encode_versioned(GIT_REFLOG_INDEX_CODEC_VERSION, &ReflogIndexMarker)?;
            let mut reflog_table = wtx.open_table(REFLOG_TABLE).map_err(|err| {
                map_redb_table_err(err, "open reflog table for fenced commit publish")
            })?;
            let mut idx_table = wtx.open_table(REFLOG_BY_REF_INDEX).map_err(|err| {
                map_redb_table_err(err, "open reflog_by_ref index for fenced commit publish")
            })?;
            for (ref_name, old_oid, wt_id) in reflog_writes_plan {
                let id = next_reflog_id(wtx)?;
                let wt_scope = wt_id.clone().unwrap_or_default();
                let ref_name_idx = ref_name.clone();
                let encoded = encode_versioned(
                    GIT_REFLOG_CODEC_VERSION,
                    &ReflogStoredRow {
                        ref_name,
                        old_oid,
                        new_oid: req_owned.commit_id.clone(),
                        timestamp: req_owned.reflog_meta.timestamp,
                        committer_name: committer_name.clone(),
                        committer_email: committer_email.clone(),
                        action: req_owned.reflog_meta.action.clone(),
                        message: req_owned.reflog_meta.message.clone(),
                        worktree_id: wt_id,
                    },
                )?;
                reflog_table.insert(id, encoded.as_slice()).map_err(|err| {
                    map_redb_storage_err(err, "insert reflog entry in fenced commit publish")
                })?;
                idx_table
                    .insert(
                        (ref_name_idx.as_str(), wt_scope.as_str(), id),
                        marker.as_slice(),
                    )
                    .map_err(|err| {
                        map_redb_storage_err(
                            err,
                            "insert reflog_by_ref index in fenced commit publish",
                        )
                    })?;
            }

            Ok((
                true,
                FencedCommitOutcome::Applied {
                    branch: branch_opt,
                    previous_oid,
                },
            ))
        })
        .await
    }

    async fn list_reflog(
        &self,
        ref_name: &str,
        worktree_id: Option<&str>,
        limit: Option<usize>,
    ) -> StorageResult<Vec<ReflogEntry>> {
        if ref_name.is_empty() || ref_name.contains('\0') {
            return Err(StorageBackendError::BackendInternal {
                detail: "reflog ref_name must be non-empty".to_string(),
            });
        }
        validate_worktree_filter(worktree_id)?;
        if ref_name != REFLOG_HEAD_REF_NAME && worktree_id.is_some() {
            return Err(StorageBackendError::BackendInternal {
                detail: "non-HEAD reflog queries must not specify a worktree_id".to_string(),
            });
        }
        let ref_name_owned = ref_name.to_string();
        let wt_scope = worktree_id.unwrap_or_default().to_string();

        self.run_read(move |rtx| {
            let idx_table = rtx
                .open_table(REFLOG_BY_REF_INDEX)
                .map_err(|err| map_redb_table_err(err, "open reflog_by_ref index"))?;
            let reflog_table = rtx
                .open_table(REFLOG_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reflog table"))?;

            let mut out = Vec::new();
            let range = idx_table
                .range(
                    (ref_name_owned.as_str(), wt_scope.as_str(), 0u64)
                        ..=(ref_name_owned.as_str(), wt_scope.as_str(), u64::MAX),
                )
                .map_err(|err| map_redb_storage_err(err, "range scan reflog_by_ref index"))?;
            // Iterate newest-first (`id DESC`, matching SQLite `ORDER BY id DESC`).
            for entry in range.rev() {
                if let Some(max) = limit
                    && out.len() >= max
                {
                    break;
                }
                let (k, _) = entry
                    .map_err(|err| map_redb_storage_err(err, "read reflog_by_ref index entry"))?;
                let id = k.value().2;
                let row = reflog_table
                    .get(id)
                    .map_err(|err| map_redb_storage_err(err, "read reflog primary row"))?
                    .ok_or_else(|| StorageBackendError::BackendInternal {
                        detail: "reflog_by_ref index references missing reflog primary row"
                            .to_string(),
                    })?;
                out.push(decode_reflog_row(id, row.value())?);
            }
            Ok(out)
        })
        .await
    }

    async fn reflog_fence_summary(
        &self,
        ref_name: &str,
        worktree_id: Option<&str>,
    ) -> StorageResult<(usize, Option<ReflogEntry>)> {
        if ref_name.is_empty() || ref_name.contains('\0') {
            return Err(StorageBackendError::BackendInternal {
                detail: "reflog ref_name must be non-empty".to_string(),
            });
        }
        validate_worktree_filter(worktree_id)?;
        if ref_name != REFLOG_HEAD_REF_NAME && worktree_id.is_some() {
            return Err(StorageBackendError::BackendInternal {
                detail: "non-HEAD reflog queries must not specify a worktree_id".to_string(),
            });
        }
        let ref_name_owned = ref_name.to_string();
        let wt_scope = worktree_id.unwrap_or_default().to_string();

        self.run_read(move |rtx| {
            let idx_table = rtx
                .open_table(REFLOG_BY_REF_INDEX)
                .map_err(|err| map_redb_table_err(err, "open reflog_by_ref index"))?;
            let reflog_table = rtx
                .open_table(REFLOG_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reflog table"))?;

            let range = idx_table
                .range(
                    (ref_name_owned.as_str(), wt_scope.as_str(), 0u64)
                        ..=(ref_name_owned.as_str(), wt_scope.as_str(), u64::MAX),
                )
                .map_err(|err| map_redb_storage_err(err, "range scan reflog_by_ref index"))?;

            let mut count: usize = 0;
            let mut latest: Option<ReflogEntry> = None;
            // Iterate newest-first (`id DESC`): decode ONLY the first/newest row
            // from `REFLOG_TABLE` and count matching index keys in O(1) memory.
            for entry in range.rev() {
                let (k, _) = entry
                    .map_err(|err| map_redb_storage_err(err, "read reflog_by_ref index entry"))?;
                if latest.is_none() {
                    let id = k.value().2;
                    let row = reflog_table
                        .get(id)
                        .map_err(|err| map_redb_storage_err(err, "read reflog primary row"))?
                        .ok_or_else(|| StorageBackendError::BackendInternal {
                            detail: "reflog_by_ref index references missing reflog primary row"
                                .to_string(),
                        })?;
                    latest = Some(decode_reflog_row(id, row.value())?);
                }
                count =
                    count
                        .checked_add(1)
                        .ok_or_else(|| StorageBackendError::BackendInternal {
                            detail: "reflog entry count overflowed usize".to_string(),
                        })?;
            }
            Ok((count, latest))
        })
        .await
    }

    async fn delete_reflog_entries(
        &self,
        ref_name: &str,
        worktree_id: Option<&str>,
        ids: &[i64],
    ) -> StorageResult<usize> {
        if ref_name.is_empty() || ref_name.contains('\0') {
            return Err(StorageBackendError::BackendInternal {
                detail: "reflog ref_name must be non-empty".to_string(),
            });
        }
        validate_worktree_filter(worktree_id)?;
        if ref_name != REFLOG_HEAD_REF_NAME && worktree_id.is_some() {
            return Err(StorageBackendError::BackendInternal {
                detail: "non-HEAD reflog mutations must not specify a worktree_id".to_string(),
            });
        }
        if ids.is_empty() {
            return Ok(0);
        }
        let ref_name_owned = ref_name.to_string();
        let wt_scope = worktree_id.unwrap_or_default().to_string();
        let ids_owned: Vec<u64> = ids
            .iter()
            .filter_map(|&id| u64::try_from(id).ok())
            .collect();

        self.run_write_conditional(move |wtx| {
            let mut idx_table = wtx
                .open_table(REFLOG_BY_REF_INDEX)
                .map_err(|err| map_redb_table_err(err, "open reflog_by_ref index"))?;
            let mut reflog_table = wtx
                .open_table(REFLOG_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reflog table"))?;

            let mut deleted = 0usize;
            for id in ids_owned {
                let removed_idx = idx_table
                    .remove((ref_name_owned.as_str(), wt_scope.as_str(), id))
                    .map_err(|err| map_redb_storage_err(err, "remove reflog_by_ref index entry"))?
                    .is_some();
                if removed_idx {
                    let _ = reflog_table
                        .remove(id)
                        .map_err(|err| map_redb_storage_err(err, "remove reflog primary row"))?;
                    deleted += 1;
                }
            }
            Ok((true, deleted))
        })
        .await
    }

    async fn list_all_reflogs(&self) -> StorageResult<Vec<ReflogEntry>> {
        self.run_read(move |rtx| {
            let Some(reflog_table) =
                open_optional_read_table(rtx, REFLOG_TABLE, "open reflog table")?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let iter = reflog_table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate reflog table"))?;
            for entry in iter.rev() {
                let (k, v) = entry.map_err(|err| map_redb_storage_err(err, "read reflog row"))?;
                out.push(decode_reflog_row(k.value(), v.value())?);
            }
            Ok(out)
        })
        .await
    }

    async fn prepare_bridge_publication(
        &self,
        operation_id: &str,
        commit_oid: &str,
    ) -> StorageResult<()> {
        if !is_valid_bridge_operation_id(operation_id) {
            return Err(StorageBackendError::BackendInternal {
                detail: "bridge publication operation_id is empty or contains invalid characters"
                    .to_string(),
            });
        }
        if commit_oid.is_empty() || commit_oid.contains('\0') {
            return Err(StorageBackendError::BackendInternal {
                detail: "bridge publication commit_oid must be non-empty".to_string(),
            });
        }
        let op_owned = operation_id.to_string();
        let oid_owned = commit_oid.to_string();

        self.run_write_conditional(move |wtx| {
            let mut pub_table = wtx.open_table(BRIDGE_PUBLICATION_TABLE).map_err(|err| {
                map_redb_table_err(err, "open agent_bridge_publication table for prepare")
            })?;
            let existing = match pub_table
                .get(op_owned.as_str())
                .map_err(|err| map_redb_storage_err(err, "read agent_bridge_publication"))?
            {
                Some(guard) => Some(decode_bridge_pub_row(op_owned.clone(), guard.value())?),
                None => None,
            };
            match existing {
                Some(prev) if prev.commit_oid == oid_owned => Ok((false, ())),
                Some(_) => Err(StorageBackendError::BackendInternal {
                    detail: "bridge operation is already bound to a different commit".to_string(),
                }),
                None => {
                    let encoded = encode_versioned(
                        GIT_BRIDGE_PUB_CODEC_VERSION,
                        &BridgePublicationStoredRow {
                            commit_oid: oid_owned,
                            phase: BridgePublicationPhase::Prepared,
                        },
                    )?;
                    pub_table
                        .insert(op_owned.as_str(), encoded.as_slice())
                        .map_err(|err| {
                            map_redb_storage_err(err, "insert prepared bridge publication")
                        })?;
                    Ok((true, ()))
                }
            }
        })
        .await
    }

    async fn get_bridge_publication(
        &self,
        operation_id: &str,
    ) -> StorageResult<Option<BridgePublicationRecord>> {
        if operation_id.is_empty() || operation_id.contains('\0') {
            return Ok(None);
        }
        let op_owned = operation_id.to_string();
        self.run_read(move |rtx| {
            let table = rtx
                .open_table(BRIDGE_PUBLICATION_TABLE)
                .map_err(|err| map_redb_table_err(err, "open agent_bridge_publication table"))?;
            let Some(guard) = table
                .get(op_owned.as_str())
                .map_err(|err| map_redb_storage_err(err, "read agent_bridge_publication"))?
            else {
                return Ok(None);
            };
            decode_bridge_pub_row(op_owned, guard.value()).map(Some)
        })
        .await
    }

    async fn list_bridge_publications(&self) -> StorageResult<Vec<BridgePublicationRecord>> {
        self.run_read(move |rtx| {
            let table = rtx
                .open_table(BRIDGE_PUBLICATION_TABLE)
                .map_err(|err| map_redb_table_err(err, "open agent_bridge_publication table"))?;
            let mut out = Vec::new();
            let iter = table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate agent_bridge_publication"))?;
            for entry in iter {
                let (k, v) = entry
                    .map_err(|err| map_redb_storage_err(err, "read bridge publication entry"))?;
                out.push(decode_bridge_pub_row(k.value().to_string(), v.value())?);
            }
            Ok(out)
        })
        .await
    }

    async fn upsert_object_index_batch(&self, records: &[ObjectIndexRecord]) -> StorageResult<()> {
        self.upsert_object_index_batch_inner(records, None).await
    }

    async fn get_object_index(
        &self,
        repo_id: &str,
        o_id: &str,
    ) -> StorageResult<Option<ObjectIndexRecord>> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        validate_hex_oid(o_id, "object_index o_id")?;
        let repo_owned = repo_id.to_string();
        let oid_owned = o_id.to_string();

        self.run_read(move |rtx| {
            let Some(ob_table) = open_optional_read_table(
                rtx,
                OBJECT_OBLITERATION_TABLE,
                "open object_obliteration table",
            )?
            else {
                return Ok(None);
            };
            if let Some(tomb) = lookup_obliteration_in_table(&ob_table, &oid_owned)? {
                return Err(obliteration_fenced_read_error(tomb.state));
            }
            let Some(obj_table) =
                open_optional_read_table(rtx, OBJECT_INDEX_TABLE, "open object_index table")?
            else {
                return Ok(None);
            };
            let Some(guard) = obj_table
                .get((repo_owned.as_str(), oid_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "read object_index entry"))?
            else {
                return Ok(None);
            };
            let stored = decode_object_index_row(guard.value())?;
            Ok(Some(object_index_record_from_stored(
                repo_owned, oid_owned, stored,
            )))
        })
        .await
    }

    async fn get_object_index_preserved_address(
        &self,
        repo_id: &str,
        o_id: &str,
    ) -> StorageResult<Option<ObjectIndexRecord>> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        validate_hex_oid(o_id, "object_index o_id")?;
        let repo_owned = repo_id.to_string();
        let oid_owned = o_id.to_string();

        self.run_read(move |rtx| {
            let Some(obj_table) =
                open_optional_read_table(rtx, OBJECT_INDEX_TABLE, "open object_index table")?
            else {
                return Ok(None);
            };
            let Some(guard) = obj_table
                .get((repo_owned.as_str(), oid_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "read preserved object_index entry"))?
            else {
                return Ok(None);
            };
            let stored = decode_object_index_row(guard.value())?;
            Ok(Some(object_index_record_from_stored(
                repo_owned, oid_owned, stored,
            )))
        })
        .await
    }

    async fn list_object_index_by_repo(
        &self,
        repo_id: &str,
        synced_filter: Option<bool>,
    ) -> StorageResult<Vec<ObjectIndexRecord>> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        let repo_owned = repo_id.to_string();

        self.run_read(move |rtx| {
            let Some(obj_table) =
                open_optional_read_table(rtx, OBJECT_INDEX_TABLE, "open object_index table")?
            else {
                return Ok(Vec::new());
            };
            let Some(ob_table) = open_optional_read_table(
                rtx,
                OBJECT_OBLITERATION_TABLE,
                "open object_obliteration table",
            )?
            else {
                return Ok(Vec::new());
            };

            let mut out = Vec::new();
            let range = obj_table
                .range((repo_owned.as_str(), "")..)
                .map_err(|err| map_redb_storage_err(err, "range scan object_index"))?;
            for entry in range {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read object_index entry"))?;
                let (found_repo, found_oid) = k.value();
                if found_repo != repo_owned {
                    break;
                }
                if lookup_obliteration_in_table(&ob_table, found_oid)?.is_some() {
                    continue;
                }
                let stored = decode_object_index_row(v.value())?;
                if let Some(expected_synced) = synced_filter
                    && stored.is_synced != expected_synced
                {
                    continue;
                }
                out.push(object_index_record_from_stored(
                    found_repo.to_string(),
                    found_oid.to_string(),
                    stored,
                ));
            }
            Ok(out)
        })
        .await
    }

    async fn mark_object_index_synced(
        &self,
        repo_id: &str,
        o_ids: &[String],
    ) -> StorageResult<usize> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        for oid in o_ids {
            validate_hex_oid(oid, "object_index o_id")?;
        }
        if o_ids.is_empty() {
            let _ = self.writable_db()?;
            return Ok(0);
        }
        let repo_owned = repo_id.to_string();
        let oids_owned = o_ids.to_vec();

        self.run_write_conditional(move |wtx| {
            let mut distinct = Vec::with_capacity(oids_owned.len());
            let mut seen = HashSet::with_capacity(oids_owned.len());
            for oid in oids_owned {
                if seen.insert(oid.clone()) {
                    distinct.push(oid);
                }
            }

            {
                let ob_table = wtx.open_table(OBJECT_OBLITERATION_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open object_obliteration table for sync fence")
                })?;
                for oid in &distinct {
                    if let Some(tomb) = lookup_obliteration_in_table(&ob_table, oid)? {
                        return Err(obliteration_fenced_write_error(tomb.state));
                    }
                }
            }

            let mut obj_table = wtx
                .open_table(OBJECT_INDEX_TABLE)
                .map_err(|err| map_redb_table_err(err, "open object_index table for sync"))?;
            let mut updated = 0usize;
            for oid in &distinct {
                let existing = match obj_table
                    .get((repo_owned.as_str(), oid.as_str()))
                    .map_err(|err| map_redb_storage_err(err, "read object_index for sync"))?
                {
                    Some(guard) => Some(decode_object_index_row(guard.value())?),
                    None => None,
                };
                if let Some(mut row) = existing
                    && !row.is_synced
                {
                    row.is_synced = true;
                    let encoded = encode_versioned(GIT_OBJECT_INDEX_CODEC_VERSION, &row)?;
                    obj_table
                        .insert((repo_owned.as_str(), oid.as_str()), encoded.as_slice())
                        .map_err(|err| {
                            map_redb_storage_err(err, "update object_index is_synced")
                        })?;
                    updated += 1;
                }
            }
            Ok((updated > 0, updated))
        })
        .await
    }

    async fn delete_object_index_rows(
        &self,
        repo_id: &str,
        o_ids: &[String],
    ) -> StorageResult<usize> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        if o_ids.is_empty() {
            return Ok(0);
        }
        let repo_owned = repo_id.to_string();
        let oids_owned: Vec<String> = o_ids.to_vec();
        self.run_write_conditional(move |wtx| {
            let mut obj_table = wtx
                .open_table(OBJECT_INDEX_TABLE)
                .map_err(|err| map_redb_table_err(err, "open object_index table for delete"))?;
            let mut deleted = 0usize;
            for oid in &oids_owned {
                if obj_table
                    .remove((repo_owned.as_str(), oid.as_str()))
                    .map_err(|err| map_redb_storage_err(err, "remove object_index row"))?
                    .is_some()
                {
                    deleted += 1;
                }
            }
            Ok((deleted > 0, deleted))
        })
        .await
    }

    async fn begin_object_obliteration(
        &self,
        req: &ObliterationRequest,
    ) -> StorageResult<ObjectObliterationRecord> {
        validate_obliteration_request(req)?;
        let req_owned = req.clone();

        self.run_write_conditional(move |wtx| {
            let mut ob_table = wtx.open_table(OBJECT_OBLITERATION_TABLE).map_err(|err| {
                map_redb_table_err(err, "open object_obliteration table for begin")
            })?;
            let kind_str = req_owned.hash_kind.as_str();
            let existing = match ob_table
                .get((req_owned.oid.as_str(), kind_str))
                .map_err(|err| map_redb_storage_err(err, "read object_obliteration"))?
            {
                Some(guard) => Some(decode_obliteration_row(
                    req_owned.oid.clone(),
                    kind_str,
                    guard.value(),
                )?),
                None => None,
            };
            if let Some(record) = existing {
                return Ok((false, record));
            }
            let stored = ObjectObliterationStoredRow {
                state: ObliterationState::Obliterating,
                reason: req_owned.reason.clone(),
                actor: req_owned.actor.clone(),
                approval_source: req_owned.approval_source.clone(),
                requested_at: req_owned.recorded_at.clone(),
                tombstone_written_at: req_owned.recorded_at.clone(),
                payload_deleted_at: None,
                updated_at: req_owned.recorded_at.clone(),
            };
            let encoded = encode_versioned(GIT_OBJECT_OBLITERATION_CODEC_VERSION, &stored)?;
            ob_table
                .insert((req_owned.oid.as_str(), kind_str), encoded.as_slice())
                .map_err(|err| map_redb_storage_err(err, "insert object_obliteration tombstone"))?;
            Ok((
                true,
                ObjectObliterationRecord {
                    oid: req_owned.oid,
                    hash_kind: req_owned.hash_kind,
                    state: stored.state,
                    reason: stored.reason,
                    actor: stored.actor,
                    approval_source: stored.approval_source,
                    requested_at: stored.requested_at,
                    tombstone_written_at: stored.tombstone_written_at,
                    payload_deleted_at: stored.payload_deleted_at,
                    updated_at: stored.updated_at,
                },
            ))
        })
        .await
    }

    async fn mark_object_obliterated(
        &self,
        oid: &str,
        hash_kind: ObjectHashKind,
        deleted_at: &str,
    ) -> StorageResult<ObjectObliterationRecord> {
        validate_oid_for_hash_kind(oid, hash_kind)?;
        validate_non_empty_identifier(deleted_at, "obliteration deleted_at")?;
        let oid_owned = oid.to_string();
        let deleted_owned = deleted_at.to_string();

        self.run_write_conditional(move |wtx| {
            let mut ob_table = wtx.open_table(OBJECT_OBLITERATION_TABLE).map_err(|err| {
                map_redb_table_err(err, "open object_obliteration table for finalize")
            })?;
            let kind_str = hash_kind.as_str();
            let existing = match ob_table
                .get((oid_owned.as_str(), kind_str))
                .map_err(|err| map_redb_storage_err(err, "read object_obliteration for finalize"))?
            {
                Some(guard) => decode_obliteration_row(oid_owned.clone(), kind_str, guard.value())?,
                None => {
                    return Err(StorageBackendError::NotFound {
                        resource: "object_obliteration tombstone".to_string(),
                    });
                }
            };
            if existing.state == ObliterationState::Obliterated {
                return Ok((false, existing));
            }
            let updated_row = ObjectObliterationStoredRow {
                state: ObliterationState::Obliterated,
                reason: existing.reason.clone(),
                actor: existing.actor.clone(),
                approval_source: existing.approval_source.clone(),
                requested_at: existing.requested_at.clone(),
                tombstone_written_at: existing.tombstone_written_at.clone(),
                payload_deleted_at: Some(deleted_owned.clone()),
                updated_at: deleted_owned.clone(),
            };
            let encoded = encode_versioned(GIT_OBJECT_OBLITERATION_CODEC_VERSION, &updated_row)?;
            ob_table
                .insert((oid_owned.as_str(), kind_str), encoded.as_slice())
                .map_err(|err| map_redb_storage_err(err, "finalize object_obliteration"))?;
            Ok((
                true,
                ObjectObliterationRecord {
                    oid: oid_owned,
                    hash_kind,
                    state: ObliterationState::Obliterated,
                    reason: updated_row.reason,
                    actor: updated_row.actor,
                    approval_source: updated_row.approval_source,
                    requested_at: updated_row.requested_at,
                    tombstone_written_at: updated_row.tombstone_written_at,
                    payload_deleted_at: updated_row.payload_deleted_at,
                    updated_at: updated_row.updated_at,
                },
            ))
        })
        .await
    }

    async fn get_object_obliteration(
        &self,
        oid: &str,
    ) -> StorageResult<Option<ObjectObliterationRecord>> {
        validate_hex_oid(oid, "object_obliteration oid")?;
        let oid_owned = oid.to_string();
        self.run_read(move |rtx| {
            let Some(ob_table) = open_optional_read_table(
                rtx,
                OBJECT_OBLITERATION_TABLE,
                "open object_obliteration table",
            )?
            else {
                return Ok(None);
            };
            lookup_obliteration_in_table(&ob_table, &oid_owned)
        })
        .await
    }

    async fn is_object_obliterated(&self, oid: &str) -> StorageResult<bool> {
        Ok(self.get_object_obliteration(oid).await?.is_some())
    }

    async fn list_incomplete_obliterations(&self) -> StorageResult<Vec<ObjectObliterationRecord>> {
        self.run_read(move |rtx| {
            let Some(ob_table) = open_optional_read_table(
                rtx,
                OBJECT_OBLITERATION_TABLE,
                "open object_obliteration table",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let iter = ob_table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate object_obliteration"))?;
            for entry in iter {
                let (k, v) = entry
                    .map_err(|err| map_redb_storage_err(err, "read object_obliteration entry"))?;
                let (oid, kind_str) = k.value();
                let record = decode_obliteration_row(oid.to_string(), kind_str, v.value())?;
                if record.state == ObliterationState::Obliterating {
                    out.push(record);
                }
            }
            Ok(out)
        })
        .await
    }

    async fn list_obliterated_oids(&self) -> StorageResult<Vec<String>> {
        self.run_read(move |rtx| {
            let Some(ob_table) = open_optional_read_table(
                rtx,
                OBJECT_OBLITERATION_TABLE,
                "open object_obliteration table",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out: Vec<String> = Vec::new();
            let iter = ob_table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate object_obliteration"))?;
            for entry in iter {
                let (k, _) = entry
                    .map_err(|err| map_redb_storage_err(err, "read object_obliteration key"))?;
                let oid = k.value().0;
                if out.last().map(String::as_str) != Some(oid) {
                    out.push(oid.to_string());
                }
            }
            Ok(out)
        })
        .await
    }

    async fn run_fenced_object_read(
        &self,
        oid: &str,
        read_payload: Box<dyn FnOnce() -> StorageResult<Vec<u8>> + Send>,
    ) -> StorageResult<Vec<u8>> {
        validate_hex_oid(oid, "object OID")?;
        if let Some(rec) = self.get_object_obliteration(oid).await? {
            return Err(obliteration_fenced_read_error(rec.state));
        }
        let payload_result = tokio::task::spawn_blocking(read_payload)
            .await
            .map_err(|err| StorageBackendError::BackendInternal {
                detail: format!("fenced object read task failed: {err}"),
            })?;
        // Post-read monotonic verification: if an obliteration tombstone
        // committed while `read_payload` ran, discard loaded bytes (or replace
        // a post-unlink error) and fail closed with the obliteration fence error.
        if let Some(rec) = self.get_object_obliteration(oid).await? {
            return Err(obliteration_fenced_read_error(rec.state));
        }
        payload_result
    }

    async fn run_fenced_object_write(
        &self,
        record: &ObjectIndexRecord,
        write_payload: Box<dyn FnOnce() -> StorageResult<()> + Send>,
    ) -> StorageResult<()> {
        validate_object_index_record(record)?;
        let rec = record.clone();

        self.run_write_conditional(move |wtx| {
            {
                let ob_table = wtx.open_table(OBJECT_OBLITERATION_TABLE).map_err(|err| {
                    map_redb_table_err(err, "open object_obliteration table for fenced write")
                })?;
                if let Some(tomb) = lookup_obliteration_in_table(&ob_table, &rec.o_id)? {
                    return Err(obliteration_fenced_write_error(tomb.state));
                }
            }

            // Execute payload materialization while holding `redb`'s cross-process
            // exclusive `WriteTransaction` so no concurrent `begin_object_obliteration`
            // can commit between the fence check and index registration.
            write_payload()?;

            let mut obj_table = wtx.open_table(OBJECT_INDEX_TABLE).map_err(|err| {
                map_redb_table_err(err, "open object_index table for fenced write")
            })?;
            let existing = match obj_table
                .get((rec.repo_id.as_str(), rec.o_id.as_str()))
                .map_err(|err| map_redb_storage_err(err, "read object_index entry"))?
            {
                Some(guard) => Some(decode_object_index_row(guard.value())?),
                None => None,
            };
            let next_row = match existing {
                Some(prev) => {
                    let (o_type, o_size, is_synced) =
                        if should_promote_object_index_type(&prev.o_type, &rec.o_type) {
                            (rec.o_type, rec.o_size, false)
                        } else {
                            (prev.o_type, prev.o_size, prev.is_synced)
                        };
                    ObjectIndexStoredRow {
                        o_type,
                        o_size,
                        created_at: prev.created_at,
                        is_synced,
                        pack_id: prev.pack_id,
                    }
                }
                None => ObjectIndexStoredRow {
                    o_type: rec.o_type,
                    o_size: rec.o_size,
                    created_at: rec.created_at,
                    is_synced: rec.is_synced,
                    pack_id: None,
                },
            };
            let encoded = encode_versioned(GIT_OBJECT_INDEX_CODEC_VERSION, &next_row)?;
            obj_table
                .insert(
                    (rec.repo_id.as_str(), rec.o_id.as_str()),
                    encoded.as_slice(),
                )
                .map_err(|err| map_redb_storage_err(err, "upsert fenced object_index entry"))?;
            Ok((true, ()))
        })
        .await
    }

    async fn get_note(&self, notes_ref: &str, object: &str) -> StorageResult<Option<NoteRecord>> {
        validate_notes_ref(notes_ref)?;
        validate_hex_oid(object, "note object OID")?;
        let ref_owned = notes_ref.to_string();
        let obj_owned = object.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(rtx, NOTES_TABLE, "open notes table")?
            else {
                return Ok(None);
            };
            let Some(guard) = table
                .get((ref_owned.as_str(), obj_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "get note entry"))?
            else {
                return Ok(None);
            };
            let blob = decode_note_row(guard.value())?;
            Ok(Some(NoteRecord {
                notes_ref: ref_owned,
                object: obj_owned,
                blob,
            }))
        })
        .await
    }

    async fn list_notes(&self, notes_ref: &str) -> StorageResult<Vec<NoteRecord>> {
        validate_notes_ref(notes_ref)?;
        let ref_owned = notes_ref.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(rtx, NOTES_TABLE, "open notes table")?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let range = table
                .range((ref_owned.as_str(), "")..)
                .map_err(|err| map_redb_storage_err(err, "range scan notes table"))?;
            for entry in range {
                let (k, v) = entry.map_err(|err| map_redb_storage_err(err, "read note entry"))?;
                let (found_ref, found_obj) = k.value();
                if found_ref != ref_owned {
                    break;
                }
                let blob = decode_note_row(v.value())?;
                out.push(NoteRecord {
                    notes_ref: found_ref.to_string(),
                    object: found_obj.to_string(),
                    blob,
                });
            }
            Ok(out)
        })
        .await
    }

    async fn list_all_notes(&self) -> StorageResult<Vec<NoteRecord>> {
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(rtx, NOTES_TABLE, "open notes table")?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let iter = table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate notes table"))?;
            for entry in iter {
                let (k, v) = entry.map_err(|err| map_redb_storage_err(err, "read note entry"))?;
                let (found_ref, found_obj) = k.value();
                let blob = decode_note_row(v.value())?;
                out.push(NoteRecord {
                    notes_ref: found_ref.to_string(),
                    object: found_obj.to_string(),
                    blob,
                });
            }
            Ok(out)
        })
        .await
    }

    async fn put_note(
        &self,
        notes_ref: &str,
        object: &str,
        blob: &str,
        overwrite: bool,
    ) -> StorageResult<NoteWriteOutcome> {
        validate_notes_ref(notes_ref)?;
        validate_hex_oid(object, "note object OID")?;
        validate_hex_oid(blob, "note blob OID")?;
        let ref_owned = notes_ref.to_string();
        let obj_owned = object.to_string();
        let blob_owned = blob.to_string();

        self.run_write_conditional(move |wtx| {
            let mut table = wtx
                .open_table(NOTES_TABLE)
                .map_err(|err| map_redb_table_err(err, "open notes table for write"))?;
            let existing = match table
                .get((ref_owned.as_str(), obj_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "read note entry"))?
            {
                Some(guard) => Some(decode_note_row(guard.value())?),
                None => None,
            };
            match existing {
                None => {
                    let encoded = encode_versioned(
                        GIT_NOTES_CODEC_VERSION,
                        &NoteStoredRow { blob: blob_owned },
                    )?;
                    table
                        .insert((ref_owned.as_str(), obj_owned.as_str()), encoded.as_slice())
                        .map_err(|err| map_redb_storage_err(err, "insert note entry"))?;
                    Ok((true, NoteWriteOutcome::Inserted))
                }
                Some(existing_blob) if !overwrite => {
                    Ok((false, NoteWriteOutcome::AlreadyExists { existing_blob }))
                }
                Some(previous_blob) => {
                    let encoded = encode_versioned(
                        GIT_NOTES_CODEC_VERSION,
                        &NoteStoredRow { blob: blob_owned },
                    )?;
                    table
                        .insert((ref_owned.as_str(), obj_owned.as_str()), encoded.as_slice())
                        .map_err(|err| map_redb_storage_err(err, "update note entry"))?;
                    Ok((true, NoteWriteOutcome::Replaced { previous_blob }))
                }
            }
        })
        .await
    }

    async fn remove_note_cas(
        &self,
        notes_ref: &str,
        object: &str,
        expected_blob: Option<&str>,
    ) -> StorageResult<bool> {
        validate_notes_ref(notes_ref)?;
        validate_hex_oid(object, "note object OID")?;
        if let Some(exp) = expected_blob {
            validate_hex_oid(exp, "note expected_blob OID")?;
        }
        let ref_owned = notes_ref.to_string();
        let obj_owned = object.to_string();
        let expected_owned = expected_blob.map(str::to_string);

        self.run_write_conditional(move |wtx| {
            let mut table = wtx
                .open_table(NOTES_TABLE)
                .map_err(|err| map_redb_table_err(err, "open notes table for delete"))?;
            let existing = match table
                .get((ref_owned.as_str(), obj_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "read note entry for delete"))?
            {
                Some(guard) => Some(decode_note_row(guard.value())?),
                None => None,
            };
            let Some(actual) = existing else {
                return Ok((false, false));
            };
            if let Some(exp) = expected_owned.as_deref()
                && actual != exp
            {
                return Ok((false, false));
            }
            let _ = table
                .remove((ref_owned.as_str(), obj_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "delete note entry"))?;
            Ok((true, true))
        })
        .await
    }

    async fn apply_notes_cas_batch(
        &self,
        notes_ref: &str,
        ops: &[NoteCasOp],
    ) -> StorageResult<NoteBatchOutcome> {
        validate_notes_ref(notes_ref)?;
        let multi: Vec<(String, NoteCasOp)> = ops
            .iter()
            .cloned()
            .map(|op| (notes_ref.to_string(), op))
            .collect();
        self.apply_multi_ref_notes_cas_batch(&multi).await
    }

    async fn apply_multi_ref_notes_cas_batch(
        &self,
        ops: &[(String, NoteCasOp)],
    ) -> StorageResult<NoteBatchOutcome> {
        for (notes_ref, op) in ops {
            validate_notes_ref(notes_ref)?;
            validate_note_cas_op(op)?;
        }
        if ops.is_empty() {
            let _ = self.writable_db()?;
            return Ok(NoteBatchOutcome::Applied {
                inserted: 0,
                updated: 0,
                deleted: 0,
            });
        }
        let ops_owned = ops.to_vec();

        self.run_write_conditional(move |wtx| {
            let mut table = wtx
                .open_table(NOTES_TABLE)
                .map_err(|err| map_redb_table_err(err, "open notes table for batch"))?;
            let mut inserted = 0usize;
            let mut updated = 0usize;
            let mut deleted = 0usize;

            for (notes_ref, op) in ops_owned {
                match op {
                    NoteCasOp::InsertIfAbsent { object, blob } => {
                        let actual = match table
                            .get((notes_ref.as_str(), object.as_str()))
                            .map_err(|err| map_redb_storage_err(err, "read note for insert CAS"))?
                        {
                            Some(guard) => Some(decode_note_row(guard.value())?),
                            None => None,
                        };
                        if let Some(actual_blob) = actual {
                            return Ok((
                                false,
                                NoteBatchOutcome::CasConflict {
                                    object,
                                    actual_blob: Some(actual_blob),
                                },
                            ));
                        }
                        let encoded =
                            encode_versioned(GIT_NOTES_CODEC_VERSION, &NoteStoredRow { blob })?;
                        table
                            .insert((notes_ref.as_str(), object.as_str()), encoded.as_slice())
                            .map_err(|err| map_redb_storage_err(err, "batch insert note"))?;
                        inserted += 1;
                    }
                    NoteCasOp::UpdateIfMatches {
                        object,
                        expected_blob,
                        new_blob,
                    } => {
                        let actual = match table
                            .get((notes_ref.as_str(), object.as_str()))
                            .map_err(|err| map_redb_storage_err(err, "read note for update CAS"))?
                        {
                            Some(guard) => Some(decode_note_row(guard.value())?),
                            None => None,
                        };
                        if actual.as_deref() != Some(expected_blob.as_str()) {
                            return Ok((
                                false,
                                NoteBatchOutcome::CasConflict {
                                    object,
                                    actual_blob: actual,
                                },
                            ));
                        }
                        let encoded = encode_versioned(
                            GIT_NOTES_CODEC_VERSION,
                            &NoteStoredRow { blob: new_blob },
                        )?;
                        table
                            .insert((notes_ref.as_str(), object.as_str()), encoded.as_slice())
                            .map_err(|err| map_redb_storage_err(err, "batch update note"))?;
                        updated += 1;
                    }
                    NoteCasOp::DeleteIfMatches {
                        object,
                        expected_blob,
                    } => {
                        let actual = match table
                            .get((notes_ref.as_str(), object.as_str()))
                            .map_err(|err| map_redb_storage_err(err, "read note for delete CAS"))?
                        {
                            Some(guard) => Some(decode_note_row(guard.value())?),
                            None => None,
                        };
                        if actual.as_deref() != Some(expected_blob.as_str()) {
                            return Ok((
                                false,
                                NoteBatchOutcome::CasConflict {
                                    object,
                                    actual_blob: actual,
                                },
                            ));
                        }
                        let _ = table
                            .remove((notes_ref.as_str(), object.as_str()))
                            .map_err(|err| map_redb_storage_err(err, "batch delete note"))?;
                        deleted += 1;
                    }
                }
            }

            Ok((
                true,
                NoteBatchOutcome::Applied {
                    inserted,
                    updated,
                    deleted,
                },
            ))
        })
        .await
    }

    async fn get_revision_ordinal_meta(
        &self,
        ref_name: &str,
    ) -> StorageResult<Option<RevisionOrdinalMeta>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        let ref_owned = ref_name.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(
                rtx,
                REVISION_ORDINAL_META_TABLE,
                "open revision_ordinal_meta table",
            )?
            else {
                return Ok(None);
            };
            let Some(guard) = table
                .get(ref_owned.as_str())
                .map_err(|err| map_redb_storage_err(err, "get revision_ordinal_meta"))?
            else {
                return Ok(None);
            };
            decode_revision_ordinal_meta(ref_owned, guard.value()).map(Some)
        })
        .await
    }

    async fn list_revision_ordinal_metas(&self) -> StorageResult<Vec<RevisionOrdinalMeta>> {
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(
                rtx,
                REVISION_ORDINAL_META_TABLE,
                "open revision_ordinal_meta table",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let iter = table
                .iter()
                .map_err(|err| map_redb_storage_err(err, "iterate revision_ordinal_meta"))?;
            for entry in iter {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read revision_ordinal_meta"))?;
                out.push(decode_revision_ordinal_meta(
                    k.value().to_string(),
                    v.value(),
                )?);
            }
            Ok(out)
        })
        .await
    }

    async fn replace_revision_ordinals(
        &self,
        meta: &RevisionOrdinalMeta,
        entries: &[(i64, String)],
    ) -> StorageResult<()> {
        validate_revision_ordinal_entries(meta, entries)?;
        let meta_owned = meta.clone();
        let entries_owned = entries.to_vec();

        self.run_write_conditional(move |wtx| {
            let mut ord_table = wtx
                .open_table(REVISION_ORDINAL_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal table"))?;
            let mut by_oid_table = wtx
                .open_table(REVISION_ORDINAL_BY_OID_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal_by_oid index"))?;
            let mut meta_table = wtx
                .open_table(REVISION_ORDINAL_META_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal_meta table"))?;

            clear_revision_ordinals_for_ref(
                &mut ord_table,
                &mut by_oid_table,
                &meta_owned.ref_name,
            )?;

            for (ordinal, oid) in &entries_owned {
                let encoded_oid = encode_versioned(
                    GIT_REVISION_ORDINAL_CODEC_VERSION,
                    &RevisionOrdinalStoredRow { oid: oid.clone() },
                )?;
                ord_table
                    .insert(
                        (meta_owned.ref_name.as_str(), *ordinal),
                        encoded_oid.as_slice(),
                    )
                    .map_err(|err| map_redb_storage_err(err, "insert revision_ordinal row"))?;
                let encoded_ord = encode_versioned(
                    GIT_REVISION_ORDINAL_BY_OID_CODEC_VERSION,
                    &RevisionOrdinalByOidStoredRow { ordinal: *ordinal },
                )?;
                by_oid_table
                    .insert(
                        (meta_owned.ref_name.as_str(), oid.as_str()),
                        encoded_ord.as_slice(),
                    )
                    .map_err(|err| {
                        map_redb_storage_err(err, "insert revision_ordinal_by_oid index")
                    })?;
            }

            let encoded_meta = encode_versioned(
                GIT_REVISION_ORDINAL_META_CODEC_VERSION,
                &RevisionOrdinalMetaStoredRow {
                    tip_oid: meta_owned.tip_oid,
                    replace_sig: meta_owned.replace_sig,
                    max_ordinal: meta_owned.max_ordinal,
                    built_at: meta_owned.built_at,
                },
            )?;
            meta_table
                .insert(meta_owned.ref_name.as_str(), encoded_meta.as_slice())
                .map_err(|err| map_redb_storage_err(err, "upsert revision_ordinal_meta"))?;
            Ok((true, ()))
        })
        .await
    }

    async fn append_revision_ordinals(
        &self,
        ref_name: &str,
        expected_tip_oid: &str,
        expected_replace_sig: &str,
        new_meta: &RevisionOrdinalMeta,
        suffix_oids: &[String],
    ) -> StorageResult<RevisionOrdinalAppendOutcome> {
        validate_revision_ordinal_append(
            ref_name,
            expected_tip_oid,
            expected_replace_sig,
            new_meta,
            suffix_oids,
        )?;
        let ref_owned = ref_name.to_string();
        let exp_tip = expected_tip_oid.to_string();
        let exp_sig = expected_replace_sig.to_string();
        let meta_owned = new_meta.clone();
        let suffix_owned = suffix_oids.to_vec();

        self.run_write_conditional(move |wtx| {
            let mut ord_table = wtx
                .open_table(REVISION_ORDINAL_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal table"))?;
            let mut by_oid_table = wtx
                .open_table(REVISION_ORDINAL_BY_OID_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal_by_oid index"))?;
            let mut meta_table = wtx
                .open_table(REVISION_ORDINAL_META_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal_meta table"))?;

            let existing = match meta_table
                .get(ref_owned.as_str())
                .map_err(|err| map_redb_storage_err(err, "read revision_ordinal_meta"))?
            {
                Some(guard) => Some(decode_revision_ordinal_meta(
                    ref_owned.clone(),
                    guard.value(),
                )?),
                None => None,
            };
            let Some(existing) = existing else {
                return Ok((false, RevisionOrdinalAppendOutcome::Stale { actual: None }));
            };
            if existing.tip_oid != exp_tip || existing.replace_sig != exp_sig {
                return Ok((
                    false,
                    RevisionOrdinalAppendOutcome::Stale {
                        actual: Some(existing),
                    },
                ));
            }
            let suffix_len = i64::try_from(suffix_owned.len()).map_err(|_| {
                StorageBackendError::BackendInternal {
                    detail: "revision_ordinal suffix count overflowed i64".to_string(),
                }
            })?;
            let expected_new_max =
                existing.max_ordinal.checked_add(suffix_len).ok_or_else(|| {
                    StorageBackendError::BackendInternal {
                        detail: "revision_ordinal max_ordinal overflowed i64".to_string(),
                    }
                })?;
            if meta_owned.max_ordinal != expected_new_max {
                return Err(StorageBackendError::BackendInternal {
                    detail:
                        "revision_ordinal append new_meta.max_ordinal does not match existing + suffix"
                            .to_string(),
                });
            }

            // Enforce `UNIQUE(ref_name, oid)` before inserting any rows.
            for oid in &suffix_owned {
                if by_oid_table
                    .get((ref_owned.as_str(), oid.as_str()))
                    .map_err(|err| {
                        map_redb_storage_err(err, "check duplicate oid in revision_ordinal")
                    })?
                    .is_some()
                {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "duplicate OID in revision_ordinal append for ref".to_string(),
                    });
                }
            }

            let mut ord = existing.max_ordinal;
            for oid in &suffix_owned {
                ord += 1;
                let encoded_oid = encode_versioned(
                    GIT_REVISION_ORDINAL_CODEC_VERSION,
                    &RevisionOrdinalStoredRow { oid: oid.clone() },
                )?;
                ord_table
                    .insert((ref_owned.as_str(), ord), encoded_oid.as_slice())
                    .map_err(|err| map_redb_storage_err(err, "append revision_ordinal row"))?;
                let encoded_ord = encode_versioned(
                    GIT_REVISION_ORDINAL_BY_OID_CODEC_VERSION,
                    &RevisionOrdinalByOidStoredRow { ordinal: ord },
                )?;
                by_oid_table
                    .insert((ref_owned.as_str(), oid.as_str()), encoded_ord.as_slice())
                    .map_err(|err| {
                        map_redb_storage_err(err, "append revision_ordinal_by_oid index")
                    })?;
            }

            let encoded_meta = encode_versioned(
                GIT_REVISION_ORDINAL_META_CODEC_VERSION,
                &RevisionOrdinalMetaStoredRow {
                    tip_oid: meta_owned.tip_oid.clone(),
                    replace_sig: meta_owned.replace_sig.clone(),
                    max_ordinal: meta_owned.max_ordinal,
                    built_at: meta_owned.built_at.clone(),
                },
            )?;
            meta_table
                .insert(ref_owned.as_str(), encoded_meta.as_slice())
                .map_err(|err| map_redb_storage_err(err, "update revision_ordinal_meta"))?;

            Ok((true, RevisionOrdinalAppendOutcome::Applied { meta: meta_owned }))
        })
        .await
    }

    async fn find_revision_oid_by_ordinal(
        &self,
        ref_name: &str,
        ordinal: i64,
    ) -> StorageResult<Option<String>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        if ordinal < 1 {
            return Ok(None);
        }
        let ref_owned = ref_name.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(
                rtx,
                REVISION_ORDINAL_TABLE,
                "open revision_ordinal table",
            )?
            else {
                return Ok(None);
            };
            let Some(guard) = table
                .get((ref_owned.as_str(), ordinal))
                .map_err(|err| map_redb_storage_err(err, "get revision_ordinal by ordinal"))?
            else {
                return Ok(None);
            };
            decode_revision_ordinal_row(guard.value()).map(Some)
        })
        .await
    }

    async fn find_revision_ordinal_by_oid(
        &self,
        ref_name: &str,
        oid: &str,
    ) -> StorageResult<Option<i64>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        validate_hex_oid(oid, "revision_ordinal oid")?;
        let ref_owned = ref_name.to_string();
        let oid_owned = oid.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(
                rtx,
                REVISION_ORDINAL_BY_OID_TABLE,
                "open revision_ordinal_by_oid index",
            )?
            else {
                return Ok(None);
            };
            let Some(guard) = table
                .get((ref_owned.as_str(), oid_owned.as_str()))
                .map_err(|err| map_redb_storage_err(err, "get revision_ordinal by oid"))?
            else {
                return Ok(None);
            };
            decode_revision_ordinal_by_oid(guard.value()).map(Some)
        })
        .await
    }

    async fn list_revision_ordinals(&self, ref_name: &str) -> StorageResult<Vec<(i64, String)>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        let ref_owned = ref_name.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(
                rtx,
                REVISION_ORDINAL_TABLE,
                "open revision_ordinal table",
            )?
            else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let range = table
                .range((ref_owned.as_str(), i64::MIN)..=(ref_owned.as_str(), i64::MAX))
                .map_err(|err| map_redb_storage_err(err, "range scan revision_ordinal"))?;
            for entry in range {
                let (k, v) =
                    entry.map_err(|err| map_redb_storage_err(err, "read revision_ordinal"))?;
                out.push((k.value().1, decode_revision_ordinal_row(v.value())?));
            }
            Ok(out)
        })
        .await
    }

    async fn count_revision_ordinals(&self, ref_name: &str) -> StorageResult<u64> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        let ref_owned = ref_name.to_string();
        self.run_read(move |rtx| {
            let Some(table) = open_optional_read_table(
                rtx,
                REVISION_ORDINAL_TABLE,
                "open revision_ordinal table",
            )?
            else {
                return Ok(0);
            };
            let range = table
                .range((ref_owned.as_str(), i64::MIN)..=(ref_owned.as_str(), i64::MAX))
                .map_err(|err| map_redb_storage_err(err, "range scan revision_ordinal count"))?;
            let mut count = 0u64;
            for entry in range {
                let _ = entry
                    .map_err(|err| map_redb_storage_err(err, "read revision_ordinal count"))?;
                count += 1;
            }
            Ok(count)
        })
        .await
    }

    async fn prune_revision_ordinals_except(&self, live_refs: &[String]) -> StorageResult<usize> {
        for r in live_refs {
            validate_non_empty_identifier(r, "revision_ordinal live ref")?;
        }
        let live_set: HashSet<String> = live_refs.iter().cloned().collect();

        self.run_write_conditional(move |wtx| {
            let mut ord_table = wtx
                .open_table(REVISION_ORDINAL_TABLE)
                .map_err(|err| map_redb_table_err(err, "open revision_ordinal table for prune"))?;
            let mut by_oid_table =
                wtx.open_table(REVISION_ORDINAL_BY_OID_TABLE)
                    .map_err(|err| {
                        map_redb_table_err(err, "open revision_ordinal_by_oid index for prune")
                    })?;
            let mut meta_table = wtx.open_table(REVISION_ORDINAL_META_TABLE).map_err(|err| {
                map_redb_table_err(err, "open revision_ordinal_meta table for prune")
            })?;

            let mut to_prune = Vec::new();
            {
                let iter = meta_table.iter().map_err(|err| {
                    map_redb_storage_err(err, "iterate revision_ordinal_meta for prune")
                })?;
                for entry in iter {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read revision_ordinal_meta key for prune")
                    })?;
                    let ref_name = k.value().to_string();
                    if !live_set.contains(&ref_name) {
                        to_prune.push(ref_name);
                    }
                }
            }

            let pruned = to_prune.len();
            for ref_name in &to_prune {
                clear_revision_ordinals_for_ref(&mut ord_table, &mut by_oid_table, ref_name)?;
                let _ = meta_table.remove(ref_name.as_str()).map_err(|err| {
                    map_redb_storage_err(err, "delete pruned revision_ordinal_meta")
                })?;
            }
            Ok((pruned > 0, pruned))
        })
        .await
    }
}

fn clear_revision_ordinals_for_ref(
    ord_table: &mut redb::Table<'_, (&'static str, i64), &'static [u8]>,
    by_oid_table: &mut redb::Table<'_, (&'static str, &'static str), &'static [u8]>,
    ref_name: &str,
) -> StorageResult<()> {
    let mut ordinals = Vec::new();
    {
        let range = ord_table
            .range((ref_name, i64::MIN)..=(ref_name, i64::MAX))
            .map_err(|err| map_redb_storage_err(err, "scan revision_ordinal for clear"))?;
        for entry in range {
            let (k, _) = entry
                .map_err(|err| map_redb_storage_err(err, "read revision_ordinal for clear"))?;
            ordinals.push(k.value().1);
        }
    }
    for ordinal in ordinals {
        let _ = ord_table
            .remove((ref_name, ordinal))
            .map_err(|err| map_redb_storage_err(err, "remove old revision_ordinal row"))?;
    }

    let mut oids = Vec::new();
    {
        let range = by_oid_table
            .range((ref_name, "")..)
            .map_err(|err| map_redb_storage_err(err, "scan revision_ordinal_by_oid for clear"))?;
        for entry in range {
            let (k, _) = entry.map_err(|err| {
                map_redb_storage_err(err, "read revision_ordinal_by_oid for clear")
            })?;
            let (found_ref, found_oid) = k.value();
            if found_ref != ref_name {
                break;
            }
            oids.push(found_oid.to_string());
        }
    }
    for oid in oids {
        let _ = by_oid_table
            .remove((ref_name, oid.as_str()))
            .map_err(|err| map_redb_storage_err(err, "remove old revision_ordinal_by_oid row"))?;
    }
    Ok(())
}

const REDB_MAX_SYMBOLIC_REF_DEPTH: usize = 32;

fn decode_symbolic_ref_row(bytes: &[u8]) -> StorageResult<SymbolicRefStoredRow> {
    decode_versioned(bytes, GIT_SYMBOLIC_REF_CODEC_VERSION)
}

fn has_table_in_wtx(wtx: &WriteTransaction, table_name: &str) -> StorageResult<bool> {
    let tables = wtx
        .list_tables()
        .map_err(|err| map_redb_storage_err(err, "list tables in write transaction"))?;
    Ok(tables.into_iter().any(|handle| handle.name() == table_name))
}

fn symbolic_scope_key<'a>(name: &str, worktree_id: Option<&'a str>) -> &'a str {
    if name.starts_with("refs/") {
        ""
    } else {
        worktree_id.unwrap_or("")
    }
}

fn remote_head_remote_name(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("refs/remotes/")?;
    let remote = rest.strip_suffix("/HEAD")?;
    (!remote.is_empty() && !remote.contains('/')).then_some(remote)
}

fn ref_ancestors(name: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for (idx, byte) in name.bytes().enumerate() {
        if byte == b'/' && idx > 0 {
            out.push(&name[..idx]);
        }
    }
    out
}

fn ref_key_canonical_and_scope(key: &RefKey) -> (String, Option<&str>) {
    match key {
        RefKey::LocalHead { worktree_id } => ("HEAD".to_string(), worktree_id.as_deref()),
        RefKey::RemoteHead { remote } => (format!("refs/remotes/{remote}/HEAD"), None),
        RefKey::LocalBranch { name } => {
            if name.starts_with("refs/") {
                (name.clone(), None)
            } else {
                (format!("refs/heads/{name}"), None)
            }
        }
        RefKey::RemoteBranch { remote, name } => {
            let prefix = format!("refs/remotes/{remote}/");
            if name.starts_with(&prefix) {
                (name.clone(), None)
            } else {
                (format!("{prefix}{name}"), None)
            }
        }
        RefKey::Tag { name } => (name.clone(), None),
    }
}

fn check_ref_key_against_symbolic_table_in_wtx(
    wtx: &WriteTransaction,
    key: &RefKey,
) -> StorageResult<()> {
    if !has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
        return Ok(());
    }
    let sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
        map_redb_table_err(err, "open symbolic_reference table for conflict check")
    })?;
    let (canonical, scope_opt) = ref_key_canonical_and_scope(key);
    let is_local_head = matches!(key, RefKey::LocalHead { .. });
    let scope_str = scope_opt.unwrap_or("");

    if is_local_head {
        if sym_table
            .get(("HEAD", scope_str))
            .map_err(|err| {
                map_redb_storage_err(err, "check HEAD conflict against symbolic_reference")
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail:
                    "SY-14 guard: local HEAD row conflicts with existing symbolic_reference row"
                        .to_string(),
            });
        }
        let range = sym_table
            .range(("HEAD/", "")..("HEAD0", ""))
            .map_err(|err| {
                map_redb_storage_err(err, "check HEAD child conflict against symbolic_reference")
            })?;
        for entry in range {
            let (k, _) = entry.map_err(|err| {
                map_redb_storage_err(err, "read symbolic_reference during HEAD child check")
            })?;
            if k.value().1 == scope_str {
                return Err(StorageBackendError::BackendInternal {
                    detail:
                        "SY-14 guard: local HEAD row conflicts with existing symbolic_reference row"
                            .to_string(),
                });
            }
        }
        return Ok(());
    }

    // Exact match on shared ref name.
    if sym_table
        .get((canonical.as_str(), ""))
        .map_err(|err| {
            map_redb_storage_err(err, "check exact conflict against symbolic_reference")
        })?
        .is_some()
    {
        return Err(StorageBackendError::BackendInternal {
            detail: format!(
                "SY-14 guard: reference '{canonical}' conflicts with existing symbolic_reference row"
            ),
        });
    }

    // Ancestor match (`s.name` is a `/` parent of `canonical`).
    for anc in ref_ancestors(&canonical) {
        if sym_table
            .get((anc, ""))
            .map_err(|err| {
                map_redb_storage_err(err, "check parent conflict against symbolic_reference")
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: reference '{canonical}' conflicts with parent symbolic_reference '{anc}'"
                ),
            });
        }
    }

    // Descendant match (`s.name` starts with `canonical || '/'`).
    let child_lo = format!("{canonical}/");
    let child_hi = format!("{canonical}0");
    let range = sym_table
        .range((child_lo.as_str(), "")..(child_hi.as_str(), ""))
        .map_err(|err| {
            map_redb_storage_err(err, "check child conflict against symbolic_reference")
        })?;
    if let Some(entry) = range.into_iter().next() {
        let (k, _) = entry.map_err(|err| {
            map_redb_storage_err(err, "read child symbolic_reference during conflict check")
        })?;
        return Err(StorageBackendError::BackendInternal {
            detail: format!(
                "SY-14 guard: reference '{canonical}' conflicts with child symbolic_reference '{}'",
                k.value().0
            ),
        });
    }

    Ok(())
}

fn check_generic_ref_against_symbolic_table_in_wtx(
    wtx: &WriteTransaction,
    name: &str,
) -> StorageResult<()> {
    if !has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
        return Ok(());
    }
    let sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
        map_redb_table_err(err, "open symbolic_reference table for generic ref check")
    })?;
    if sym_table
        .get((name, ""))
        .map_err(|err| {
            map_redb_storage_err(
                err,
                "check exact generic ref conflict vs symbolic_reference",
            )
        })?
        .is_some()
    {
        return Err(StorageBackendError::BackendInternal {
            detail: format!(
                "SY-14 guard: generic reference '{name}' conflicts with existing symbolic_reference row"
            ),
        });
    }
    for anc in ref_ancestors(name) {
        if sym_table
            .get((anc, ""))
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check parent generic ref conflict vs symbolic_reference",
                )
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: generic reference '{name}' conflicts with parent symbolic_reference '{anc}'"
                ),
            });
        }
    }
    let child_lo = format!("{name}/");
    let child_hi = format!("{name}0");
    let range = sym_table
        .range((child_lo.as_str(), "")..(child_hi.as_str(), ""))
        .map_err(|err| {
            map_redb_storage_err(
                err,
                "check child generic ref conflict vs symbolic_reference",
            )
        })?;
    if let Some(entry) = range.into_iter().next() {
        let (k, _) = entry.map_err(|err| {
            map_redb_storage_err(err, "read child symbolic_reference during generic check")
        })?;
        return Err(StorageBackendError::BackendInternal {
            detail: format!(
                "SY-14 guard: generic reference '{name}' conflicts with child symbolic_reference '{}'",
                k.value().0
            ),
        });
    }
    Ok(())
}

fn check_symbolic_ref_against_generic_table_in_wtx(
    wtx: &WriteTransaction,
    name: &str,
) -> StorageResult<()> {
    if !name.starts_with("refs/") || !has_table_in_wtx(wtx, GENERIC_REFERENCE_TABLE_NAME)? {
        return Ok(());
    }
    let generic_table = wtx.open_table(GENERIC_REFERENCE_TABLE).map_err(|err| {
        map_redb_table_err(err, "open generic_reference table for symbolic ref check")
    })?;
    if generic_table
        .get(name)
        .map_err(|err| {
            map_redb_storage_err(
                err,
                "check exact symbolic ref conflict vs generic_reference",
            )
        })?
        .is_some()
    {
        return Err(StorageBackendError::BackendInternal {
            detail: format!(
                "SY-14 guard: symbolic_reference '{name}' conflicts with generic_reference row"
            ),
        });
    }
    for anc in ref_ancestors(name) {
        if generic_table
            .get(anc)
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check parent symbolic ref conflict vs generic_reference",
                )
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with parent generic_reference '{anc}'"
                ),
            });
        }
    }
    let child_lo = format!("{name}/");
    let child_hi = format!("{name}0");
    let mut range = generic_table
        .range(child_lo.as_str()..child_hi.as_str())
        .map_err(|err| {
            map_redb_storage_err(
                err,
                "check child symbolic ref conflict vs generic_reference",
            )
        })?;
    if let Some(entry) = range.next() {
        let (k, _) = entry.map_err(|err| {
            map_redb_storage_err(err, "read child generic_reference during symbolic check")
        })?;
        return Err(StorageBackendError::BackendInternal {
            detail: format!(
                "SY-14 guard: symbolic_reference '{name}' conflicts with child generic_reference '{}'",
                k.value()
            ),
        });
    }
    Ok(())
}

fn check_symbolic_ref_conflicts_in_wtx(
    ref_table: &redb::Table<'_, (u8, &'static str, &'static str), &'static [u8]>,
    sym_table: &redb::Table<'_, (&'static str, &'static str), &'static [u8]>,
    name: &str,
    scope_str: &str,
) -> StorageResult<()> {
    let is_shared = name.starts_with("refs/");
    let effective_scope = if is_shared { "" } else { scope_str };

    // 1. Self-table `/` parent/child conflicts (same-name upsert is allowed).
    for anc in ref_ancestors(name) {
        let anc_scope = if anc.starts_with("refs/") {
            ""
        } else {
            effective_scope
        };
        if sym_table
            .get((anc, anc_scope))
            .map_err(|err| {
                map_redb_storage_err(err, "check parent conflict in symbolic_reference")
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with parent symbolic_reference '{anc}'"
                ),
            });
        }
    }
    let child_lo = format!("{name}/");
    let child_hi = format!("{name}0");
    {
        let range = sym_table
            .range((child_lo.as_str(), "")..(child_hi.as_str(), ""))
            .map_err(|err| {
                map_redb_storage_err(err, "check child conflict in symbolic_reference")
            })?;
        for entry in range {
            let (k, _) = entry.map_err(|err| {
                map_redb_storage_err(err, "read child symbolic_reference during self check")
            })?;
            let (found_name, found_scope) = k.value();
            if is_shared || found_scope == effective_scope {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with child symbolic_reference '{found_name}'"
                    ),
                });
            }
        }
    }

    // 2. Cross-table conflicts against `REFERENCE_TABLE`.
    if !is_shared {
        if name == "HEAD" || name.starts_with("HEAD/") {
            let head_key = RefKey::LocalHead {
                worktree_id: (!effective_scope.is_empty()).then(|| effective_scope.to_string()),
            };
            if ref_table
                .get(encode_ref_key(&head_key))
                .map_err(|err| {
                    map_redb_storage_err(err, "check local HEAD conflict for symbolic_reference")
                })?
                .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with local HEAD row"
                    ),
                });
            }
        }
        return Ok(());
    }

    // Shared `refs/*` vs local branches (`refs/heads/*`).
    if name == "refs" || name == "refs/heads" {
        let mut range = ref_table
            .range((REF_TAG_LOCAL_BRANCH, "", "")..(REF_TAG_REMOTE_BRANCH, "", ""))
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check local branch subtree conflict for symbolic_reference",
                )
            })?;
        if let Some(entry) = range.next() {
            let _ = entry.map_err(|err| {
                map_redb_storage_err(err, "read local branch during subtree conflict check")
            })?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with existing local branch"
                ),
            });
        }
    } else if let Some(branch) = name.strip_prefix("refs/heads/") {
        // Exact local branch conflict.
        if ref_table
            .get((REF_TAG_LOCAL_BRANCH, "", branch))
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check exact local branch conflict for symbolic_reference",
                )
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with existing direct branch '{branch}'"
                ),
            });
        }
        // Ancestor local branch conflict (`refs/heads/a` blocks `refs/heads/a/b`).
        for anc in ref_ancestors(branch) {
            if ref_table
                .get((REF_TAG_LOCAL_BRANCH, "", anc))
                .map_err(|err| {
                    map_redb_storage_err(
                        err,
                        "check parent local branch conflict for symbolic_reference",
                    )
                })?
                .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with parent local branch '{anc}'"
                    ),
                });
            }
        }
        // Child local branch conflict (`refs/heads/a/b` blocks `refs/heads/a`).
        let b_lo = format!("{branch}/");
        let b_hi = format!("{branch}0");
        let mut range = ref_table
            .range(
                (REF_TAG_LOCAL_BRANCH, "", b_lo.as_str())
                    ..(REF_TAG_LOCAL_BRANCH, "", b_hi.as_str()),
            )
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check child local branch conflict for symbolic_reference",
                )
            })?;
        if let Some(entry) = range.next() {
            let _ = entry.map_err(|err| {
                map_redb_storage_err(err, "read child local branch during conflict check")
            })?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with child local branch"
                ),
            });
        }
    } else if name.starts_with("refs/") {
        // Cross-table conflict with custom `refs/*` rows stored under
        // `REF_TAG_LOCAL_BRANCH` (mirrors SQLite trigger `SY-14` lines 506-550).
        if ref_table
            .get((REF_TAG_LOCAL_BRANCH, "", name))
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check exact custom ref conflict for symbolic_reference",
                )
            })?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with custom ref in reference"
                ),
            });
        }
        for anc in ref_ancestors(name) {
            if ref_table
                .get((REF_TAG_LOCAL_BRANCH, "", anc))
                .map_err(|err| {
                    map_redb_storage_err(
                        err,
                        "check parent custom ref conflict for symbolic_reference",
                    )
                })?
                .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with custom ref in reference"
                    ),
                });
            }
        }
        let c_lo = format!("{name}/");
        let c_hi = format!("{name}0");
        let mut range = ref_table
            .range(
                (REF_TAG_LOCAL_BRANCH, "", c_lo.as_str())
                    ..(REF_TAG_LOCAL_BRANCH, "", c_hi.as_str()),
            )
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check child custom ref conflict for symbolic_reference",
                )
            })?;
        if let Some(entry) = range.next() {
            let _ = entry.map_err(|err| {
                map_redb_storage_err(err, "read child custom ref during conflict check")
            })?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with custom ref in reference"
                ),
            });
        }
    }

    // Shared `refs/*` vs remote branches & remote HEAD (`refs/remotes/*`).
    if name == "refs" || name == "refs/remotes" {
        let mut remote_heads = ref_table
            .range((REF_TAG_REMOTE_HEAD, "", "")..(REF_TAG_LOCAL_BRANCH, "", ""))
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check remote HEAD subtree conflict for symbolic_reference",
                )
            })?;
        if let Some(entry) = remote_heads.next() {
            let _ = entry.map_err(|err| {
                map_redb_storage_err(err, "read remote HEAD during subtree conflict check")
            })?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with existing remote HEAD"
                ),
            });
        }
        let mut remote_branches = ref_table
            .range((REF_TAG_REMOTE_BRANCH, "", "")..(REF_TAG_TAG, "", ""))
            .map_err(|err| {
                map_redb_storage_err(
                    err,
                    "check remote branch subtree conflict for symbolic_reference",
                )
            })?;
        if let Some(entry) = remote_branches.next() {
            let _ = entry.map_err(|err| {
                map_redb_storage_err(err, "read remote branch during subtree conflict check")
            })?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with existing remote branch"
                ),
            });
        }
    } else if let Some(rest) = name.strip_prefix("refs/remotes/") {
        // Check remote HEAD exact / parent / child.
        if !rest.contains('/') {
            // `refs/remotes/<remote>`: conflicts with `refs/remotes/<remote>/HEAD` or any branch on `<remote>`.
            if ref_table
                .get((REF_TAG_REMOTE_HEAD, rest, ""))
                .map_err(|err| map_redb_storage_err(err, "check remote HEAD child conflict"))?
                .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with remote HEAD"
                    ),
                });
            }
            let r_hi = format!("{rest}\0");
            let mut rb = ref_table
                .range(
                    (REF_TAG_REMOTE_BRANCH, rest, "")..(REF_TAG_REMOTE_BRANCH, r_hi.as_str(), ""),
                )
                .map_err(|err| map_redb_storage_err(err, "check remote branch child conflict"))?;
            if let Some(entry) = rb.next() {
                let _ = entry.map_err(|err| {
                    map_redb_storage_err(err, "read remote branch during child conflict check")
                })?;
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with remote branch"
                    ),
                });
            }
        } else if let Some((remote, branch)) = rest.split_once('/') {
            if (branch == "HEAD" || branch.starts_with("HEAD/"))
                && ref_table
                    .get((REF_TAG_REMOTE_HEAD, remote, ""))
                    .map_err(|err| {
                        map_redb_storage_err(
                            err,
                            "check remote HEAD conflict for symbolic_reference",
                        )
                    })?
                    .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with remote HEAD"
                    ),
                });
            }
            // Check exact, ancestor, and child remote branch for every possible `(remote, branch)` split.
            for (slash_idx, byte) in rest.bytes().enumerate() {
                if byte != b'/' || slash_idx == 0 || slash_idx + 1 >= rest.len() {
                    continue;
                }
                let r = &rest[..slash_idx];
                let b = &rest[slash_idx + 1..];
                for candidate in [b, name] {
                    if ref_table
                        .get((REF_TAG_REMOTE_BRANCH, r, candidate))
                        .map_err(|err| {
                            map_redb_storage_err(err, "check exact remote branch conflict")
                        })?
                        .is_some()
                    {
                        return Err(StorageBackendError::BackendInternal {
                            detail: format!(
                                "SY-14 guard: symbolic_reference '{name}' conflicts with existing remote branch"
                            ),
                        });
                    }
                    let c_lo = format!("{candidate}/");
                    let c_hi = format!("{candidate}0");
                    let mut range = ref_table
                        .range(
                            (REF_TAG_REMOTE_BRANCH, r, c_lo.as_str())
                                ..(REF_TAG_REMOTE_BRANCH, r, c_hi.as_str()),
                        )
                        .map_err(|err| {
                            map_redb_storage_err(err, "check child remote branch conflict")
                        })?;
                    if let Some(entry) = range.next() {
                        let _ = entry.map_err(|err| {
                            map_redb_storage_err(
                                err,
                                "read child remote branch during conflict check",
                            )
                        })?;
                        return Err(StorageBackendError::BackendInternal {
                            detail: format!(
                                "SY-14 guard: symbolic_reference '{name}' conflicts with child remote branch"
                            ),
                        });
                    }
                }
                for anc in ref_ancestors(b) {
                    let full_anc = format!("refs/remotes/{r}/{anc}");
                    for candidate in [anc, full_anc.as_str()] {
                        if ref_table
                            .get((REF_TAG_REMOTE_BRANCH, r, candidate))
                            .map_err(|err| {
                                map_redb_storage_err(err, "check parent remote branch conflict")
                            })?
                            .is_some()
                        {
                            return Err(StorageBackendError::BackendInternal {
                                detail: format!(
                                    "SY-14 guard: symbolic_reference '{name}' conflicts with parent remote branch"
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    // Shared `refs/*` vs tags (`refs/tags/*`).
    if name == "refs" || name == "refs/tags" {
        let mut range = ref_table
            .range((REF_TAG_TAG, "", "")..)
            .map_err(|err| map_redb_storage_err(err, "check tag subtree conflict"))?;
        if let Some(entry) = range.next() {
            let (k, _) = entry.map_err(|err| {
                map_redb_storage_err(err, "read tag during subtree conflict check")
            })?;
            if k.value().0 == REF_TAG_TAG {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with existing tag"
                    ),
                });
            }
        }
    } else if name.starts_with("refs/tags/") {
        if ref_table
            .get((REF_TAG_TAG, "", name))
            .map_err(|err| map_redb_storage_err(err, "check exact tag conflict"))?
            .is_some()
        {
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with existing tag"
                ),
            });
        }
        for anc in ref_ancestors(name) {
            if anc.starts_with("refs/tags/")
                && ref_table
                    .get((REF_TAG_TAG, "", anc))
                    .map_err(|err| map_redb_storage_err(err, "check parent tag conflict"))?
                    .is_some()
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!(
                        "SY-14 guard: symbolic_reference '{name}' conflicts with parent tag"
                    ),
                });
            }
        }
        let t_lo = format!("{name}/");
        let t_hi = format!("{name}0");
        let mut range = ref_table
            .range((REF_TAG_TAG, "", t_lo.as_str())..(REF_TAG_TAG, "", t_hi.as_str()))
            .map_err(|err| map_redb_storage_err(err, "check child tag conflict"))?;
        if let Some(entry) = range.next() {
            let _ = entry
                .map_err(|err| map_redb_storage_err(err, "read child tag during conflict check"))?;
            return Err(StorageBackendError::BackendInternal {
                detail: format!(
                    "SY-14 guard: symbolic_reference '{name}' conflicts with child tag"
                ),
            });
        }
    }

    Ok(())
}

fn direct_ref_exists_in_table<T, G>(
    ref_table: &T,
    generic_table: Option<&G>,
    name: &str,
) -> StorageResult<bool>
where
    T: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
    G: ReadableTable<&'static str, &'static [u8]>,
{
    if let Some(branch) = name.strip_prefix("refs/heads/") {
        if branch.is_empty() {
            return Ok(false);
        }
        return Ok(ref_table
            .get((REF_TAG_LOCAL_BRANCH, "", branch))
            .map_err(|err| map_redb_storage_err(err, "read direct local branch in snapshot"))?
            .is_some());
    }
    if let Some(rest) = name.strip_prefix("refs/remotes/") {
        for (slash_idx, byte) in rest.bytes().enumerate() {
            if byte != b'/' || slash_idx == 0 || slash_idx + 1 >= rest.len() {
                continue;
            }
            let r = &rest[..slash_idx];
            let b = &rest[slash_idx + 1..];
            if ref_table
                .get((REF_TAG_REMOTE_BRANCH, r, b))
                .map_err(|err| map_redb_storage_err(err, "read direct remote branch in snapshot"))?
                .is_some()
                || ref_table
                    .get((REF_TAG_REMOTE_BRANCH, r, name))
                    .map_err(|err| {
                        map_redb_storage_err(err, "read direct full remote branch in snapshot")
                    })?
                    .is_some()
            {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if name.starts_with("refs/tags/") {
        return Ok(ref_table
            .get((REF_TAG_TAG, "", name))
            .map_err(|err| map_redb_storage_err(err, "read direct tag in snapshot"))?
            .is_some());
    }
    if name.starts_with("refs/") {
        if let Some(g_tbl) = generic_table
            && g_tbl
                .get(name)
                .map_err(|err| map_redb_storage_err(err, "read direct generic ref in snapshot"))?
                .is_some()
        {
            return Ok(true);
        }
        return Ok(ref_table
            .get((REF_TAG_LOCAL_BRANCH, "", name))
            .map_err(|err| map_redb_storage_err(err, "read direct custom ref in snapshot"))?
            .is_some());
    }
    Ok(false)
}

enum RedbInternalHop {
    Symbolic(String),
    Direct,
    DetachedHead,
    Missing,
}

fn inspect_hop_in_tables<R, S, G>(
    ref_table: &R,
    sym_table: Option<&S>,
    generic_table: Option<&G>,
    name: &str,
    worktree_id: Option<&str>,
) -> Result<RedbInternalHop, RedbSymbolicResolveError>
where
    R: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
    S: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    G: ReadableTable<&'static str, &'static [u8]>,
{
    if name == "HEAD" {
        let key = RefKey::LocalHead {
            worktree_id: worktree_id.map(ToOwned::to_owned),
        };
        let Some(guard) = ref_table.get(encode_ref_key(&key)).map_err(|err| {
            RedbSymbolicResolveError::Storage(map_redb_storage_err(
                err,
                "read local HEAD in symbolic ref snapshot",
            ))
        })?
        else {
            return Ok(RedbInternalHop::Missing);
        };
        let target = decode_ref_target(guard.value()).map_err(|err| {
            RedbSymbolicResolveError::Corrupt(format!("corrupt local HEAD row: {err}"))
        })?;
        return Ok(match target {
            RefTarget::Symbolic(branch) => {
                if branch.trim().is_empty() {
                    return Err(RedbSymbolicResolveError::Corrupt(
                        "local symbolic HEAD has empty branch name".to_string(),
                    ));
                }
                let target_ref = if branch.starts_with("refs/") {
                    branch
                } else {
                    format!("refs/heads/{branch}")
                };
                RedbInternalHop::Symbolic(target_ref)
            }
            RefTarget::Direct(_) => RedbInternalHop::DetachedHead,
        });
    }

    if let Some(remote) = remote_head_remote_name(name) {
        let key = RefKey::RemoteHead {
            remote: remote.to_string(),
        };
        let Some(guard) = ref_table.get(encode_ref_key(&key)).map_err(|err| {
            RedbSymbolicResolveError::Storage(map_redb_storage_err(
                err,
                "read remote HEAD in symbolic ref snapshot",
            ))
        })?
        else {
            return Ok(RedbInternalHop::Missing);
        };
        let target = decode_ref_target(guard.value()).map_err(|err| {
            RedbSymbolicResolveError::Corrupt(format!("corrupt remote HEAD row: {err}"))
        })?;
        return Ok(match target {
            RefTarget::Symbolic(branch) => {
                if branch.trim().is_empty() {
                    return Err(RedbSymbolicResolveError::Corrupt(format!(
                        "symbolic remote HEAD for '{remote}' has empty branch name"
                    )));
                }
                let target_ref = if branch.starts_with("refs/") {
                    branch
                } else {
                    format!("refs/remotes/{remote}/{branch}")
                };
                RedbInternalHop::Symbolic(target_ref)
            }
            RefTarget::Direct(_) => RedbInternalHop::DetachedHead,
        });
    }

    if let Some(sym) = sym_table {
        let scope_key = symbolic_scope_key(name, worktree_id);
        if let Some(guard) = sym.get((name, scope_key)).map_err(|err| {
            RedbSymbolicResolveError::Storage(map_redb_storage_err(
                err,
                "read symbolic_reference row in snapshot",
            ))
        })? {
            let row = decode_symbolic_ref_row(guard.value()).map_err(|err| {
                RedbSymbolicResolveError::Corrupt(format!("corrupt symbolic_reference row: {err}"))
            })?;
            return Ok(RedbInternalHop::Symbolic(row.target));
        }
    }

    if direct_ref_exists_in_table(ref_table, generic_table, name)
        .map_err(RedbSymbolicResolveError::Storage)?
    {
        return Ok(RedbInternalHop::Direct);
    }

    Ok(RedbInternalHop::Missing)
}

fn is_symref_live_in_tables<R, S, G>(
    ref_table: &R,
    sym_table: &S,
    generic_table: Option<&G>,
    start_name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<bool>
where
    R: ReadableTable<(u8, &'static str, &'static str), &'static [u8]>,
    S: ReadableTable<(&'static str, &'static str), &'static [u8]>,
    G: ReadableTable<&'static str, &'static [u8]>,
{
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let mut current = start_name.to_string();
    for _ in 0..=REDB_MAX_SYMBOLIC_REF_DEPTH {
        let scope = symbolic_scope_key(&current, worktree_id).to_string();
        if !visited.insert((scope, current.clone())) {
            return Ok(false);
        }
        match inspect_hop_in_tables(
            ref_table,
            Some(sym_table),
            generic_table,
            &current,
            worktree_id,
        ) {
            Ok(RedbInternalHop::Symbolic(next)) => current = next,
            Ok(RedbInternalHop::Direct) => return Ok(true),
            Ok(RedbInternalHop::Missing | RedbInternalHop::DetachedHead) => return Ok(false),
            Err(RedbSymbolicResolveError::Storage(err)) => return Err(err),
            Err(other) => {
                return Err(StorageBackendError::BackendInternal {
                    detail: format!("failed to inspect symbolic ref '{start_name}': {other:?}"),
                });
            }
        }
    }
    Ok(false)
}

impl RedbGitStore {
    /// Point-lookup one generic symbolic reference in `SYMBOLIC_REFERENCE_TABLE`.
    pub async fn get_symbolic_ref(
        &self,
        name: &str,
        worktree_id: Option<&str>,
    ) -> StorageResult<Option<String>> {
        let name_owned = name.to_string();
        let wt_owned = worktree_id.map(ToOwned::to_owned);
        self.run_read(move |rtx| {
            let Some(sym_table) = open_optional_read_table(
                rtx,
                SYMBOLIC_REFERENCE_TABLE,
                "open symbolic_reference table for read",
            )?
            else {
                return Ok(None);
            };
            let scope_key = symbolic_scope_key(&name_owned, wt_owned.as_deref());
            let Some(guard) = sym_table
                .get((name_owned.as_str(), scope_key))
                .map_err(|err| map_redb_storage_err(err, "read symbolic_reference row"))?
            else {
                return Ok(None);
            };
            let row = decode_symbolic_ref_row(guard.value())?;
            Ok(Some(row.target))
        })
        .await
    }

    /// Atomically insert or update a generic symbolic reference in one Redb
    /// `WriteTransaction`, enforcing SY-14 cross-table and `/` hierarchy checks.
    pub async fn upsert_symbolic_ref(
        &self,
        name: &str,
        target: &str,
        worktree_id: Option<&str>,
    ) -> StorageResult<()> {
        let name_owned = name.to_string();
        let target_owned = target.to_string();
        let wt_owned = worktree_id.map(ToOwned::to_owned);
        self.run_write_conditional(move |wtx| {
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            candidate::check_new(wtx, &name_owned, true)?;
            let ref_table = wtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table for symref check"))?;
            let mut sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open symbolic_reference table for write")
            })?;
            let scope_key = symbolic_scope_key(&name_owned, wt_owned.as_deref());
            check_symbolic_ref_conflicts_in_wtx(&ref_table, &sym_table, &name_owned, scope_key)?;
            check_symbolic_ref_against_generic_table_in_wtx(wtx, &name_owned)?;
            let encoded = encode_versioned(
                GIT_SYMBOLIC_REF_CODEC_VERSION,
                &SymbolicRefStoredRow {
                    target: target_owned,
                },
            )?;
            sym_table
                .insert((name_owned.as_str(), scope_key), encoded.as_slice())
                .map_err(|err| map_redb_storage_err(err, "write symbolic_reference row"))?;
            Ok((true, ()))
        })
        .await
    }

    /// Atomically delete one generic symbolic reference in a single Redb
    /// `WriteTransaction`. Returns `Ok(true)` if a row was deleted.
    pub async fn delete_symbolic_ref(
        &self,
        name: &str,
        worktree_id: Option<&str>,
    ) -> StorageResult<bool> {
        let name_owned = name.to_string();
        let wt_owned = worktree_id.map(ToOwned::to_owned);
        self.run_write_conditional(move |wtx| {
            if !has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
                return Ok((false, false));
            }
            let mut sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open symbolic_reference table for delete")
            })?;
            let scope_key = symbolic_scope_key(&name_owned, wt_owned.as_deref());
            let removed = sym_table
                .remove((name_owned.as_str(), scope_key))
                .map_err(|err| map_redb_storage_err(err, "delete symbolic_reference row"))?
                .is_some();
            Ok((removed, removed))
        })
        .await
    }

    /// Atomically delete a `refs/heads/<branch_name>` symbolic reference and
    /// its reflog rows in one Redb `WriteTransaction` (`SY-04`).
    pub async fn delete_branch_symbolic_ref_with_reflog(
        &self,
        branch_name: &str,
    ) -> StorageResult<Option<String>> {
        let full_ref = format!("refs/heads/{branch_name}");
        self.run_write_conditional(move |wtx| {
            if !has_table_in_wtx(wtx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
                return Ok((false, None));
            }
            let mut sym_table = wtx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open symbolic_reference table for branch delete")
            })?;
            let Some(removed) = sym_table
                .remove((full_ref.as_str(), ""))
                .map_err(|err| map_redb_storage_err(err, "delete branch symbolic_reference row"))?
            else {
                return Ok((false, None));
            };
            let target = decode_symbolic_ref_row(removed.value())?.target;
            drop(removed);
            drop(sym_table);

            let mut idx_table = wtx.open_table(REFLOG_BY_REF_INDEX).map_err(|err| {
                map_redb_table_err(err, "open reflog_by_ref index for symref branch delete")
            })?;
            let mut reflog_table = wtx.open_table(REFLOG_TABLE).map_err(|err| {
                map_redb_table_err(err, "open reflog table for symref branch delete")
            })?;
            let ids: Vec<u64> = {
                let mut collected = Vec::new();
                let range = idx_table
                    .range((full_ref.as_str(), "", 0u64)..=(full_ref.as_str(), "", u64::MAX))
                    .map_err(|err| {
                        map_redb_storage_err(err, "scan reflog rows for symref branch delete")
                    })?;
                for entry in range {
                    let (k, _) = entry.map_err(|err| {
                        map_redb_storage_err(err, "read reflog index key for symref branch delete")
                    })?;
                    collected.push(k.value().2);
                }
                collected
            };
            for id in ids {
                let _ = idx_table
                    .remove((full_ref.as_str(), "", id))
                    .map_err(|err| {
                        map_redb_storage_err(err, "delete reflog index for symref branch delete")
                    })?;
                let _ = reflog_table.remove(id).map_err(|err| {
                    map_redb_storage_err(err, "delete reflog row for symref branch delete")
                })?;
            }
            Ok((true, Some(target)))
        })
        .await
    }

    /// Atomically create or update a symbolic `refs/remotes/<remote>/HEAD` row
    /// inside a single Redb `WriteTransaction`, rejecting direct (detached OID)
    /// rows without modifying them (`SY-03`).
    pub async fn set_symbolic_remote_head_atomic(
        &self,
        remote: &str,
        branch: &str,
    ) -> StorageResult<RedbRemoteHeadSymbolicOutcome> {
        let key = RefKey::RemoteHead {
            remote: remote.to_string(),
        };
        let new_target = RefTarget::Symbolic(branch.to_string());
        validate_ref_key(&key)?;
        validate_ref_target(&key, &new_target)?;

        self.run_write_conditional(move |wtx| {
            let mut ref_table = wtx
                .open_table(REFERENCE_TABLE)
                .map_err(|err| map_redb_table_err(err, "open reference table for remote HEAD"))?;
            let encoded_key = encode_ref_key(&key);
            if let Some(guard) = ref_table
                .get(encoded_key)
                .map_err(|err| map_redb_storage_err(err, "read remote HEAD before symbolic set"))?
            {
                let existing = decode_ref_target(guard.value())?;
                if matches!(existing, RefTarget::Direct(_)) {
                    return Ok((false, RedbRemoteHeadSymbolicOutcome::BlockedByDirect));
                }
            }
            check_ref_key_against_symbolic_table_in_wtx(wtx, &key)?;
            let encoded_val = encode_versioned(
                GIT_REF_CODEC_VERSION,
                &RefTargetStored { target: new_target },
            )?;
            ref_table
                .insert(encoded_key, encoded_val.as_slice())
                .map_err(|err| map_redb_storage_err(err, "write symbolic remote HEAD"))?;
            drop(ref_table);
            bump_ref_gen_in_wtx(wtx, &key)?;
            Ok((true, RedbRemoteHeadSymbolicOutcome::Applied))
        })
        .await
    }

    /// Atomically delete a symbolic `refs/remotes/<remote>/HEAD` row inside a
    /// single Redb `WriteTransaction`, preserving direct (detached OID) rows
    /// (`SY-03`).
    pub async fn delete_symbolic_remote_head_atomic(
        &self,
        remote: &str,
    ) -> StorageResult<RedbRemoteHeadSymbolicOutcome> {
        let key = RefKey::RemoteHead {
            remote: remote.to_string(),
        };
        validate_ref_key(&key)?;

        self.run_write_conditional(move |wtx| {
            let mut ref_table = wtx.open_table(REFERENCE_TABLE).map_err(|err| {
                map_redb_table_err(err, "open reference table for remote HEAD delete")
            })?;
            let encoded_key = encode_ref_key(&key);
            let Some(guard) = ref_table.get(encoded_key).map_err(|err| {
                map_redb_storage_err(err, "read remote HEAD before symbolic delete")
            })?
            else {
                return Ok((false, RedbRemoteHeadSymbolicOutcome::NotFound));
            };
            let existing = decode_ref_target(guard.value())?;
            if matches!(existing, RefTarget::Direct(_)) {
                return Ok((false, RedbRemoteHeadSymbolicOutcome::BlockedByDirect));
            }
            drop(guard);
            let _ = ref_table
                .remove(encoded_key)
                .map_err(|err| map_redb_storage_err(err, "delete symbolic remote HEAD"))?;
            drop(ref_table);
            bump_ref_gen_in_wtx(wtx, &key)?;
            Ok((true, RedbRemoteHeadSymbolicOutcome::Applied))
        })
        .await
    }

    /// Resolve a symbolic reference across `SYMBOLIC_REFERENCE_TABLE` and
    /// `REFERENCE_TABLE` inside a single MVCC Redb `ReadTransaction` snapshot
    /// (`SY-07`).
    pub async fn resolve_symbolic_ref_snapshot(
        &self,
        name: &str,
        worktree_id: Option<&str>,
        recurse: bool,
    ) -> Result<RedbResolvedSymbolicRef, RedbSymbolicResolveError> {
        let start_name = name.to_string();
        let wt_owned = worktree_id.map(ToOwned::to_owned);
        let read_result = self
            .run_read(move |rtx| {
                let Some(ref_table) = open_optional_read_table(
                    rtx,
                    REFERENCE_TABLE,
                    "open reference table for symbolic ref resolution",
                )?
                else {
                    return Ok(Err(RedbSymbolicResolveError::NotSymbolic {
                        name: start_name,
                    }));
                };
                let sym_table = open_optional_read_table(
                    rtx,
                    SYMBOLIC_REFERENCE_TABLE,
                    "open symbolic_reference table for symbolic ref resolution",
                )?;
                let generic_table = open_optional_read_table(
                    rtx,
                    GENERIC_REFERENCE_TABLE,
                    "open generic_reference table for symbolic ref resolution",
                )?;

                let first_target = match inspect_hop_in_tables(
                    &ref_table,
                    sym_table.as_ref(),
                    generic_table.as_ref(),
                    &start_name,
                    wt_owned.as_deref(),
                ) {
                    Ok(RedbInternalHop::Symbolic(target)) => target,
                    Ok(
                        RedbInternalHop::Direct
                        | RedbInternalHop::DetachedHead
                        | RedbInternalHop::Missing,
                    ) => {
                        return Ok(Err(RedbSymbolicResolveError::NotSymbolic {
                            name: start_name,
                        }));
                    }
                    Err(err) => return Ok(Err(err)),
                };

                if !recurse {
                    return Ok(Ok(RedbResolvedSymbolicRef {
                        immediate_target: first_target.clone(),
                        final_target: first_target,
                        hops: 1,
                        target_is_direct: false,
                    }));
                }

                let mut visited: HashSet<(String, String)> = HashSet::new();
                visited.insert((
                    symbolic_scope_key(&start_name, wt_owned.as_deref()).to_string(),
                    start_name.clone(),
                ));

                let mut current = first_target.clone();
                let mut hops: usize = 1;
                loop {
                    let cur_scope = symbolic_scope_key(&current, wt_owned.as_deref()).to_string();
                    if visited.contains(&(cur_scope.clone(), current.clone())) {
                        return Ok(Err(RedbSymbolicResolveError::Cycle {
                            start: start_name,
                            repeated: current,
                        }));
                    }
                    match inspect_hop_in_tables(
                        &ref_table,
                        sym_table.as_ref(),
                        generic_table.as_ref(),
                        &current,
                        wt_owned.as_deref(),
                    ) {
                        Ok(RedbInternalHop::Symbolic(next_target)) => {
                            if hops >= REDB_MAX_SYMBOLIC_REF_DEPTH {
                                return Ok(Err(RedbSymbolicResolveError::MaxDepthExceeded {
                                    start: start_name,
                                    max_depth: REDB_MAX_SYMBOLIC_REF_DEPTH,
                                }));
                            }
                            visited.insert((cur_scope, current));
                            current = next_target;
                            hops += 1;
                        }
                        Ok(RedbInternalHop::Direct) => {
                            return Ok(Ok(RedbResolvedSymbolicRef {
                                immediate_target: first_target,
                                final_target: current,
                                hops,
                                target_is_direct: true,
                            }));
                        }
                        Ok(RedbInternalHop::Missing) => {
                            return Ok(Ok(RedbResolvedSymbolicRef {
                                immediate_target: first_target,
                                final_target: current,
                                hops,
                                target_is_direct: false,
                            }));
                        }
                        Ok(RedbInternalHop::DetachedHead) => {
                            return Ok(Err(RedbSymbolicResolveError::DetachedHeadTarget {
                                start: start_name,
                                target: current,
                            }));
                        }
                        Err(err) => return Ok(Err(err)),
                    }
                }
            })
            .await;
        match read_result {
            Ok(inner) => inner,
            Err(storage_err) => Err(RedbSymbolicResolveError::Storage(storage_err)),
        }
    }
}

#[cfg(test)]
mod sqr443_tests {
    use super::*;

    #[test]
    fn sqr443_writers_next_reflog_id_checks_before_insert() {
        let dir = tempfile::tempdir().unwrap();
        let store = RedbGitStore::create(dir.path().join("git.redb")).unwrap();
        let tx = store.begin_checked_write_tx().unwrap();
        for last_id in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            let bytes =
                encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id }).unwrap();
            tx.open_table(GIT_SEQ_TABLE)
                .unwrap()
                .insert(SEQ_KEY_REFLOG, bytes.as_slice())
                .unwrap();
            let err = next_reflog_id(&tx).unwrap_err();
            assert_eq!(err.stable_code_str(), "LBR-IO-001");
            let seq = tx.open_table(GIT_SEQ_TABLE).unwrap();
            assert_eq!(
                seq.get(SEQ_KEY_REFLOG).unwrap().unwrap().value(),
                bytes.as_slice()
            );
        }
    }

    use crate::storage::git_store::UpdateRefLogMeta;

    const MAX: u64 = i64::MAX as u64;

    #[derive(Deserialize)]
    struct Fixture {
        valid: Vec<u64>,
        invalid: Vec<u64>,
        v1_bytes: Vec<u8>,
        row: ReflogWrite,
    }

    fn fixture() -> Fixture {
        serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/sqr443_reflog.json"
        ))
        .unwrap()
    }

    fn seed_counter(tx: &WriteTransaction, last_id: u64) {
        let bytes = encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id }).unwrap();
        tx.open_table(GIT_SEQ_TABLE)
            .unwrap()
            .insert(SEQ_KEY_REFLOG, bytes.as_slice())
            .unwrap();
    }

    fn counter(store: &RedbGitStore) -> u64 {
        let tx = store.begin_checked_read_tx().unwrap();
        let seq = tx.open_table(GIT_SEQ_TABLE).unwrap();
        decode_seq_value(seq.get(SEQ_KEY_REFLOG).unwrap().unwrap().value()).unwrap()
    }

    // Snapshot raw keys and values, including secondary entries and per-ref generations.
    fn snapshot(store: &RedbGitStore) -> Vec<Vec<Vec<u8>>> {
        let tx = store.begin_checked_read_tx().unwrap();
        macro_rules! rows {
            ($table:expr) => {
                tx.open_table($table)
                    .unwrap()
                    .iter()
                    .unwrap()
                    .map(|item| {
                        let (k, v) = item.unwrap();
                        postcard::to_stdvec(&(k.value(), v.value())).unwrap()
                    })
                    .collect()
            };
        }
        vec![
            rows!(REFERENCE_TABLE),
            rows!(REFLOG_TABLE),
            rows!(REFLOG_BY_REF_INDEX),
            rows!(GIT_SEQ_TABLE),
        ]
    }

    async fn create_branch(store: &RedbGitStore, name: &str) -> StorageResult<()> {
        let mut row = fixture().row;
        row.ref_name = format!("refs/heads/{name}");
        let key = RefKey::LocalBranch { name: name.into() };
        let target = RefTarget::Direct(row.new_oid.clone());
        let result = store
            .update_ref_cas(&key, None, Some(&target), &[row])
            .await?;
        assert!(matches!(result, RefCasOutcome::Applied { .. }));
        Ok(())
    }

    #[derive(Debug, Clone, Copy)]
    enum Writer {
        Cas,
        Rename,
        Batch,
        Attached,
        Detached,
    }

    async fn write(store: &RedbGitStore, writer: Writer) -> StorageResult<()> {
        let reflog_meta = UpdateRefLogMeta {
            committer_name: Some("Test".into()),
            committer_email: Some("t@example.org".into()),
            timestamp: 43,
            action: "update-ref".into(),
            message: "advance".into(),
        };
        match writer {
            Writer::Cas => create_branch(store, "next").await?,
            Writer::Rename => {
                let outcome = store
                    .rename_local_branch_atomic(&RenameBranchRequest {
                        old_name: "main".into(),
                        new_name: "next".into(),
                        force: false,
                        current_worktree_id: None,
                        append_reflog: fixture().row,
                    })
                    .await?;
                assert!(
                    matches!(outcome, RenameBranchOutcome::Applied { .. }),
                    "{outcome:?}"
                );
            }
            Writer::Batch => {
                let outcome = store
                    .apply_update_ref_batch_atomic(&UpdateRefBatchRequest {
                        worktree_id: None,
                        hash_kind: HashKind::Sha1,
                        reflog_meta,
                        commands: ["first", "second"]
                            .into_iter()
                            .map(|name| UpdateRefBatchCommand {
                                target: UpdateRefBatchTarget::LocalBranch { name: name.into() },
                                op: UpdateRefBatchOp::Create {
                                    new_oid: "b".repeat(40),
                                },
                                no_deref: false,
                            })
                            .collect(),
                        notes_sync: vec![],
                    })
                    .await?;
                assert!(
                    matches!(outcome, UpdateRefBatchOutcome::Applied(_)),
                    "{outcome:?}"
                );
            }
            Writer::Attached | Writer::Detached => {
                let outcome = store
                    .publish_commit_fenced_atomic(&FencedCommitRequest {
                        worktree_id: None,
                        hash_kind: HashKind::Sha1,
                        reflog_meta,
                        expected_head_ref: Some(if matches!(writer, Writer::Attached) {
                            FencedExpectedHeadRef::Branch("main".into())
                        } else {
                            FencedExpectedHeadRef::Detached
                        }),
                        expected_parent: Some(FencedExpectedParent::Commit("a".repeat(40))),
                        commit_id: "b".repeat(40),
                    })
                    .await?;
                assert!(
                    matches!(outcome, FencedCommitOutcome::Applied { .. }),
                    "{outcome:?}"
                );
            }
        }
        Ok(())
    }

    async fn prepared(path: &Path, writer: Writer, last: u64) -> RedbGitStore {
        let store = RedbGitStore::create(path).unwrap();
        create_branch(&store, "main").await.unwrap();
        let head = if matches!(writer, Writer::Detached) {
            RefTarget::Direct("a".repeat(40))
        } else {
            RefTarget::Symbolic("main".into())
        };
        let result = store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                None,
                Some(&head),
                &[],
            )
            .await
            .unwrap();
        assert!(matches!(result, RefCasOutcome::Applied { .. }));
        let tx = store.begin_checked_write_tx().unwrap();
        // Atomic update-ref enforces branch policies against the repository metadata tables.
        crate::storage::redb::config_store::initialize_config_tables(&tx, DatabaseRole::Repository)
            .unwrap();
        crate::storage::git_state_store::redb::initialize_rb05_state_tables(&tx).unwrap();
        crate::storage::git_state_store::redb::initialize_rb05b_state_tables(&tx).unwrap();
        seed_counter(&tx, last);
        tx.commit().unwrap();
        drop(store);
        RedbGitStore::open_read_write(path).unwrap()
    }

    fn assert_exhausted(error: StorageBackendError) {
        assert_eq!(error.stable_code_str(), "LBR-IO-001");
        assert!(
            error.to_string().contains("reflog id exceeds i64 capacity"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn sqr443_writers_ceiling_for_each_allocation_path() {
        use Writer::*;
        for (writer, needed) in [
            (Cas, 1),
            (Rename, 2),
            (Batch, 2),
            (Attached, 2),
            (Detached, 1),
        ] {
            for free in 0..=needed {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("git.redb");
                let store = prepared(&path, writer, MAX - free).await;
                let before = snapshot(&store);
                let result = write(&store, writer).await;
                drop(store);
                let reopened = RedbGitStore::open_read_only(&path).unwrap();
                if free == needed {
                    result.unwrap();
                    assert_eq!(counter(&reopened), MAX);
                    let logs = reopened.list_all_reflogs().await.unwrap();
                    assert_eq!(
                        logs.iter()
                            .filter(|row| row.id > i64::MAX - needed as i64)
                            .count(),
                        needed as usize
                    );
                } else {
                    assert_exhausted(result.unwrap_err());
                    assert_eq!(snapshot(&reopened), before, "{writer:?}, {free} slots");
                }
            }
        }
    }

    #[tokio::test]
    async fn sqr443_atomic_last_id_and_rollback_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("git.redb");
        let store = prepared(&path, Writer::Cas, MAX - 1).await;
        create_branch(&store, "last").await.unwrap();
        assert_eq!(counter(&store), MAX);
        let before = snapshot(&store);
        assert_exhausted(create_branch(&store, "overflow").await.unwrap_err());
        assert_eq!(snapshot(&store), before);
        drop(store);
        let reopened = RedbGitStore::open_read_only(path).unwrap();
        assert_eq!(snapshot(&reopened), before);
        let logs = reopened
            .list_reflog("refs/heads/last", None, None)
            .await
            .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].id, i64::MAX);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqr443_atomic_two_writers_share_last_slot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("git.redb");
        let store = prepared(&path, Writer::Cas, MAX - 1).await;
        let gate = Arc::new(std::sync::Barrier::new(2));
        let threads = ["left", "right"].map(|name| {
            let store = store.clone();
            let gate = gate.clone();
            let runtime = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                gate.wait();
                (name, runtime.block_on(create_branch(&store, name)))
            })
        });
        let results = threads.map(|thread| thread.join().unwrap());
        assert_eq!(
            results.iter().filter(|(_, result)| result.is_ok()).count(),
            1,
            "{results:?}"
        );
        drop(store);
        let reopened = RedbGitStore::open_read_only(path).unwrap();
        assert_eq!(counter(&reopened), MAX);
        for (name, result) in results {
            let key = RefKey::LocalBranch { name: name.into() };
            assert_eq!(
                reopened.get_ref(&key).await.unwrap().is_some(),
                result.is_ok()
            );
            let logs = reopened
                .list_reflog(&format!("refs/heads/{name}"), None, None)
                .await
                .unwrap();
            if let Err(error) = result {
                assert_exhausted(error);
                assert!(logs.is_empty());
            } else {
                assert_eq!(logs.len(), 1);
                assert_eq!(logs[0].id, i64::MAX);
            }
        }
    }

    fn persist(path: &Path, fixture: &Fixture, ids: &[u64]) {
        let store = RedbGitStore::create(path).unwrap();
        let tx = store.begin_checked_write_tx().unwrap();
        let marker = encode_versioned(GIT_REFLOG_INDEX_CODEC_VERSION, &ReflogIndexMarker).unwrap();
        for &id in ids {
            tx.open_table(REFLOG_TABLE)
                .unwrap()
                .insert(id, fixture.v1_bytes.as_slice())
                .unwrap();
            tx.open_table(REFLOG_BY_REF_INDEX)
                .unwrap()
                .insert((fixture.row.ref_name.as_str(), "", id), marker.as_slice())
                .unwrap();
        }
        seed_counter(&tx, *ids.last().unwrap());
        tx.commit().unwrap();
    }

    #[tokio::test]
    async fn sqr443_read_frozen_v1_sparse_history() {
        let fixture = fixture();
        assert_eq!(fixture.valid, [0, 1, MAX]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("git.redb");
        persist(&path, &fixture, &fixture.valid);
        let store = RedbGitStore::open_read_only(path).unwrap();
        let expected: Vec<ReflogEntry> = fixture
            .valid
            .iter()
            .rev()
            .map(|&id| {
                let mut row = serde_json::to_value(&fixture.row).unwrap();
                row["id"] = id.into();
                serde_json::from_value(row).unwrap()
            })
            .collect();
        assert_eq!(store.list_all_reflogs().await.unwrap(), expected);
        let name = &fixture.row.ref_name;
        assert_eq!(store.list_reflog(name, None, None).await.unwrap(), expected);
        assert_eq!(
            store.reflog_fence_summary(name, None).await.unwrap(),
            (3, expected.first().cloned())
        );
    }

    #[tokio::test]
    async fn sqr443_read_rejects_unrepresentable_ids() {
        let fixture = fixture();
        assert_eq!(fixture.invalid, [MAX + 1, u64::MAX]);
        for &id in &fixture.invalid {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("git.redb");
            persist(&path, &fixture, &[1, id]);
            let store = RedbGitStore::open_read_only(path).unwrap();
            let before = snapshot(&store);
            let name = &fixture.row.ref_name;
            for err in [
                store.list_all_reflogs().await.unwrap_err(),
                store.list_reflog(name, None, Some(1)).await.unwrap_err(),
                store.reflog_fence_summary(name, None).await.unwrap_err(),
            ] {
                assert_eq!(err.stable_code_str(), "LBR-IO-001");
                assert!(
                    err.to_string()
                        .contains("reflog sequence id exceeded i64::MAX"),
                    "{err}"
                );
            }
            assert_eq!(snapshot(&store), before);
        }
    }
}

#[cfg(all(test, feature = "test-bridge-hooks"))]
pub(crate) use candidate::initialize_namespace_state;

#[cfg(all(test, feature = "test-bridge-hooks"))]
mod candidate {
    use ::redb::{ReadableDatabase, ReadableTableMetadata};

    use super::*;
    use crate::storage::{
        git_store::{NAME_OCCUPIED, NamespaceKey, QualifiedSource},
        meta::{self, RepositoryMetaVersion},
    };

    fn isolated() -> StorageResult<()> {
        if std::env::var("LIBRA_TEST").as_deref() != Ok("1") {
            return Err(invalid_namespace_state());
        }
        Ok(())
    }

    fn storage(e: ::redb::StorageError) -> StorageBackendError {
        map_redb_storage_err(e, "access namespace records")
    }
    fn table(e: ::redb::TableError) -> StorageBackendError {
        map_redb_table_err(e, "open namespace storage")
    }
    fn occupied() -> StorageBackendError {
        StorageBackendError::BackendInternal {
            detail: NAME_OCCUPIED.into(),
        }
    }

    fn set_seq(tx: &WriteTransaction, key: &str, last_id: u64) -> StorageResult<()> {
        let bytes = encode_versioned(GIT_SEQ_CODEC_VERSION, &GitSequenceValue { last_id })?;
        tx.open_table(GIT_SEQ_TABLE)
            .map_err(table)?
            .insert(key, bytes.as_slice())
            .map_err(storage)?;
        Ok(())
    }

    pub(crate) fn initialize_namespace_state(
        tx: &WriteTransaction,
        base: u64,
        seq: Option<i64>,
    ) -> StorageResult<()> {
        isolated()?;
        if has_table_in_wtx(tx, NAMESPACE_TABLE.name())?
            || has_table_in_wtx(tx, NAMESPACE_BY_ID.name())?
            || !has_table_in_wtx(tx, GIT_SEQ_TABLE_NAME)?
        {
            return Err(invalid_namespace_state());
        }
        {
            let t = tx.open_table(GIT_SEQ_TABLE).map_err(table)?;
            verify_v1(&t, &[])?;
            for row in t.iter().map_err(storage)? {
                let (k, v) = row.map_err(storage)?;
                if k.value().starts_with(SEQ_KEY_REF_GEN_PREFIX)
                    && decode_seq_value(v.value())? <= base
                {
                    return Err(invalid_namespace_state());
                }
            }
        }
        let encoded = match seq {
            None => 0,
            Some(value) => u64::try_from(value)
                .map_err(|_| invalid_namespace_state())?
                .checked_add(1)
                .ok_or_else(invalid_namespace_state)?,
        };
        if seq.is_some() {
            tx.open_table(NAMESPACE_TABLE).map_err(table)?;
            tx.open_table(NAMESPACE_BY_ID).map_err(table)?;
        }
        set_seq(tx, BASE, base)?;
        set_seq(tx, WATERMARK, encoded)
    }

    fn validate(
        record: meta::MetaSchemaRecord,
        seq: &impl ReadableTable<&'static str, &'static [u8]>,
        present: bool,
    ) -> StorageResult<Option<i64>> {
        if record.repository_version() != Some(RepositoryMetaVersion::V2) {
            meta::validate_meta_schema(&record, DatabaseRole::Repository)?;
            verify_v1(seq, &[])?;
            if present {
                return Err(invalid_namespace_state());
            }
            return Ok(None);
        }
        sequence_value(seq, BASE)?.ok_or_else(invalid_namespace_state)?;
        match (sequence_value(seq, WATERMARK)?, present) {
            (Some(0), false) => Ok(None),
            (Some(n), true) if n > 0 => Ok(Some(
                i64::try_from(n - 1).map_err(|_| invalid_namespace_state())?,
            )),
            _ => Err(invalid_namespace_state()),
        }
    }

    fn state(tx: &WriteTransaction) -> StorageResult<Option<i64>> {
        let record = meta::ledger_in_write_tx(tx, DatabaseRole::Repository)?;
        let names: Vec<_> = tx
            .list_tables()
            .map_err(storage)?
            .map(|h| h.name().to_string())
            .collect();
        if !classify_table_layout(&names)?
            || names.iter().any(|n| n == NAMESPACE_TABLE.name())
                != names.iter().any(|n| n == NAMESPACE_BY_ID.name())
        {
            return Err(invalid_namespace_state());
        }
        let high = validate(
            record,
            &tx.open_table(GIT_SEQ_TABLE).map_err(table)?,
            names.iter().any(|n| n == NAMESPACE_TABLE.name()),
        )?;
        if let Some(high) = high {
            let index = tx.open_table(NAMESPACE_BY_ID).map_err(table)?;
            let count = tx
                .open_table(NAMESPACE_TABLE)
                .map_err(table)?
                .len()
                .map_err(storage)?;
            // Each original key has a global ID entry and one scoped entry.
            if count.checked_mul(2) != Some(index.len().map_err(storage)?) {
                return Err(invalid_namespace_state());
            }
            let last = index
                .range(("", i64::MIN)..=("", i64::MAX))
                .map_err(storage)?
                .next_back()
                .transpose()
                .map_err(storage)?;
            match last {
                Some((k, _)) if k.value().1 > 0 && k.value().1 <= high => (),
                None if count == 0 => (),
                _ => return Err(invalid_namespace_state()),
            }
        }
        Ok(high)
    }

    pub(super) fn begin(db: &Database, timeout: Duration) -> StorageResult<WriteTransaction> {
        isolated()?;
        let tx = begin_write_bounded_blocking(db, DatabaseRole::Repository, timeout)?;
        state(&tx)?;
        Ok(tx)
    }

    pub(super) fn snapshot(db: &Database) -> StorageResult<ReadTransaction> {
        isolated()?;
        let tx = db.begin_read().map_err(|_| invalid_namespace_state())?;
        let record = meta::ledger_in_read_tx(&tx, DatabaseRole::Repository)?;
        let names: Vec<_> = tx
            .list_tables()
            .map_err(storage)?
            .map(|h| h.name().to_string())
            .collect();
        if !classify_table_layout(&names)?
            || names.iter().any(|n| n == NAMESPACE_TABLE.name())
                != names.iter().any(|n| n == NAMESPACE_BY_ID.name())
        {
            return Err(invalid_namespace_state());
        }
        validate(
            record,
            &tx.open_table(GIT_SEQ_TABLE).map_err(table)?,
            names.iter().any(|n| n == NAMESPACE_TABLE.name()),
        )?;
        Ok(tx)
    }

    fn append_field(bytes: &mut Vec<u8>, s: &str) -> StorageResult<()> {
        let len = u32::try_from(s.len()).map_err(|_| invalid_namespace_state())?;
        bytes.extend_from_slice(&len.to_be_bytes());
        bytes.extend_from_slice(s.as_bytes());
        Ok(())
    }

    fn scope_prefix(scope: &str) -> StorageResult<Vec<u8>> {
        let mut bytes = vec![1];
        append_field(&mut bytes, scope)?;
        Ok(bytes)
    }

    fn encode(key: &NamespaceKey) -> StorageResult<Vec<u8>> {
        let (scope, inner) = key.components();
        let mut bytes = scope_prefix(scope)?;
        append_field(&mut bytes, inner)?;
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> StorageResult<NamespaceKey> {
        fn field<'a>(rest: &mut &'a [u8]) -> Option<&'a str> {
            let (len, body) = rest.split_at_checked(4)?;
            let (value, tail) =
                body.split_at_checked(u32::from_be_bytes(len.try_into().ok()?) as usize)?;
            *rest = tail;
            std::str::from_utf8(value).ok()
        }
        let mut rest = bytes
            .strip_prefix(&[1])
            .ok_or_else(invalid_namespace_state)?;
        let scope = field(&mut rest).ok_or_else(invalid_namespace_state)?;
        let inner = field(&mut rest).ok_or_else(invalid_namespace_state)?;
        if !rest.is_empty() {
            return Err(invalid_namespace_state());
        }
        NamespaceKey::new(scope, inner)
    }

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct Row {
        id: i64,
        oid: String,
    }

    fn row(bytes: &[u8], high: i64, kind: ObjectHashKind) -> StorageResult<Row> {
        let r: Row = decode_versioned(bytes, 1)?;
        if r.id < 1 || r.id > high {
            return Err(invalid_namespace_state());
        }
        validate_oid_for_hash_kind(&r.oid, kind)?;
        Ok(r)
    }

    fn get(
        tx: &WriteTransaction,
        key: &NamespaceKey,
        high: Option<i64>,
        kind: ObjectHashKind,
    ) -> StorageResult<Option<Row>> {
        let Some(high) = high else { return Ok(None) };
        let t = tx.open_table(NAMESPACE_TABLE).map_err(table)?;
        t.get(encode(key)?.as_slice())
            .map_err(storage)?
            .map(|v| row(v.value(), high, kind))
            .transpose()
    }

    fn other(tx: &WriteTransaction, name: &str, symbolic: bool) -> StorageResult<Option<String>> {
        if symbolic {
            if !has_table_in_wtx(tx, SYMBOLIC_REFERENCE_TABLE_NAME)? {
                return Ok(None);
            }
            read_symbolic_ref_in_opt_table(
                Some(&tx.open_table(SYMBOLIC_REFERENCE_TABLE).map_err(table)?),
                name,
                None,
            )
        } else {
            if !has_table_in_wtx(tx, GENERIC_REFERENCE_TABLE_NAME)? {
                return Ok(None);
            }
            read_generic_ref_in_opt_table(
                Some(&tx.open_table(GENERIC_REFERENCE_TABLE).map_err(table)?),
                name,
            )
        }
    }

    pub(super) fn check_new(
        tx: &WriteTransaction,
        name: &str,
        symbolic: bool,
    ) -> StorageResult<()> {
        if !name.starts_with("refs/namespaces/")
            || !has_table_in_wtx(tx, NAMESPACE_TABLE.name())?
            || other(tx, name, symbolic)?.is_some()
        {
            return Ok(());
        }
        state(tx)?;
        let rows = tx.open_table(NAMESPACE_TABLE).map_err(table)?;
        for key in NamespaceKey::owners(name) {
            if rows
                .get(encode(&key)?.as_slice())
                .map_err(storage)?
                .is_some()
            {
                return Err(occupied());
            }
        }
        Ok(())
    }

    pub(super) fn preview(tx: &ReadTransaction, name: &str, existing: bool) -> StorageResult<()> {
        if existing {
            return Ok(());
        }
        if let Some(t) = open_optional_read_table(tx, NAMESPACE_TABLE, "check namespace ownership")?
        {
            for key in NamespaceKey::owners(name) {
                if t.get(encode(&key)?.as_slice()).map_err(storage)?.is_some() {
                    return Err(occupied());
                }
            }
        }
        Ok(())
    }

    enum Change<'a> {
        Upsert(&'a str),
        Cas(Option<&'a str>, Option<&'a str>),
        Load(i64, &'a str),
    }

    // Empty scope is reserved for the global allocation order.
    fn index_row(
        tx: &WriteTransaction,
        key: &NamespaceKey,
        id: i64,
        remove: bool,
    ) -> StorageResult<()> {
        let raw = encode(key)?;
        let mut index = tx.open_table(NAMESPACE_BY_ID).map_err(table)?;
        for scope in ["", key.components().0] {
            let existing = index.get((scope, id)).map_err(storage)?;
            if remove {
                if existing.as_ref().map(|v| v.value()) != Some(raw.as_slice()) {
                    return Err(invalid_namespace_state());
                }
            } else if existing.is_some() {
                return Err(invalid_namespace_state());
            }
        }
        for scope in ["", key.components().0] {
            if remove {
                index.remove((scope, id)).map_err(storage)?;
            } else {
                index.insert((scope, id), raw.as_slice()).map_err(storage)?;
            }
        }
        Ok(())
    }

    fn mutate(
        kind: ObjectHashKind,
        tx: &WriteTransaction,
        key: &NamespaceKey,
        change: Change<'_>,
    ) -> StorageResult<bool> {
        isolated()?;
        let high = state(tx)?;
        let old = get(tx, key, high, kind)?;
        let (target, allocate, import) = match change {
            Change::Upsert(oid) => (Some(oid), true, None),
            Change::Cas(expected, target) => {
                let present = |oid: &&str| oid.bytes().any(|b| b != b'0');
                let target = target.filter(present);
                if let Some(oid) = target {
                    validate_oid_for_hash_kind(oid, kind)?;
                }
                if old.as_ref().map(|r| r.oid.as_str()) != expected.filter(present) {
                    return Ok(false);
                }
                (target, old.is_none(), None)
            }
            Change::Load(id, oid) => {
                if id < 1 || Some(id) > high {
                    return Err(invalid_namespace_state());
                }
                if let Some(r) = old {
                    return if r.id == id && r.oid == oid {
                        Ok(true)
                    } else {
                        Err(invalid_namespace_state())
                    };
                }
                (Some(oid), false, Some(id))
            }
        };
        let raw = encode(key)?;
        let Some(oid) = target else {
            if let Some(old) = old {
                index_row(tx, key, old.id, true)?;
                tx.open_table(NAMESPACE_TABLE)
                    .map_err(table)?
                    .remove(raw.as_slice())
                    .map_err(storage)?;
            }
            return Ok(true);
        };
        validate_oid_for_hash_kind(oid, kind)?;
        if old.is_none() {
            let name = key.qualified();
            if other(tx, &name, false)?.is_some() || other(tx, &name, true)?.is_some() {
                return Err(occupied());
            }
            for split in NamespaceKey::owners(&name) {
                if split != *key && get(tx, &split, high, kind)?.is_some() {
                    return Err(occupied());
                }
            }
        }
        let mut id = old.as_ref().map(|r| r.id).or(import);
        if allocate {
            let next = high.unwrap_or_default().checked_add(1).ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "Namespace sequence exhausted. Preserve the repository and contact the owner.".into(),
            })?;
            if meta::ledger_in_write_tx(tx, DatabaseRole::Repository)?.repository_version()
                == Some(RepositoryMetaVersion::V1)
            {
                meta::promote_repository_v2(tx, 0, Some(next))?;
            } else {
                set_seq(tx, WATERMARK, next as u64 + 1)?;
            }
            id.get_or_insert(next);
        }
        let id = id.ok_or_else(invalid_namespace_state)?;
        if old.is_none() {
            index_row(tx, key, id, false)?;
        }
        let bytes = encode_versioned(
            1,
            &Row {
                id,
                oid: oid.into(),
            },
        )?;
        tx.open_table(NAMESPACE_TABLE)
            .map_err(table)?
            .insert(raw.as_slice(), bytes.as_slice())
            .map_err(storage)?;
        Ok(true)
    }

    fn namespace_high(tx: &ReadTransaction) -> StorageResult<i64> {
        let seq = tx.open_table(GIT_SEQ_TABLE).map_err(table)?;
        validate(
            meta::ledger_in_read_tx(tx, DatabaseRole::Repository)?,
            &seq,
            true,
        )?
        .ok_or_else(invalid_namespace_state)
    }

    fn page(
        kind: ObjectHashKind,
        tx: &ReadTransaction,
        scope: Option<&str>,
        after: i64,
        limit: usize,
    ) -> StorageResult<Vec<(NamespaceKey, Row)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(t) = open_optional_read_table(tx, NAMESPACE_TABLE, "read namespace page")? else {
            return Ok(vec![]);
        };
        let high = namespace_high(tx)?;
        let index = tx.open_table(NAMESPACE_BY_ID).map_err(table)?;
        let scope = scope.unwrap_or_default();
        let Some(start) = after.max(0).checked_add(1) else {
            return Ok(vec![]);
        };
        let mut rows = Vec::new();
        for entry in index
            .range((scope, start)..=(scope, i64::MAX))
            .map_err(storage)?
            .take(limit)
        {
            let (cursor, raw) = entry.map_err(storage)?;
            let key = decode(raw.value())?;
            let value = t
                .get(raw.value())
                .map_err(storage)?
                .ok_or_else(invalid_namespace_state)?;
            let record = row(value.value(), high, kind)?;
            if record.id != cursor.value().1 || (!scope.is_empty() && scope != key.components().0) {
                return Err(invalid_namespace_state());
            }
            rows.push((key, record));
        }
        Ok(rows)
    }

    fn inventory(
        kind: ObjectHashKind,
        tx: &ReadTransaction,
    ) -> StorageResult<Vec<QualifiedSource>> {
        // A cursor scan cannot detect owners omitted from the index.
        let mut by_id = BTreeMap::new();
        if let Some(primary) =
            open_optional_read_table(tx, NAMESPACE_TABLE, "inventory namespace owners")?
        {
            let high = namespace_high(tx)?;
            let index = tx.open_table(NAMESPACE_BY_ID).map_err(table)?;
            for entry in primary.iter().map_err(storage)? {
                let (raw, value) = entry.map_err(storage)?;
                let key = decode(raw.value())?;
                let Row { id, oid } = row(value.value(), high, kind)?;
                for scope in ["", key.components().0] {
                    let mapped = index
                        .get((scope, id))
                        .map_err(storage)?
                        .ok_or_else(invalid_namespace_state)?;
                    if mapped.value() != raw.value() {
                        return Err(invalid_namespace_state());
                    }
                }
                if by_id
                    .insert(id, QualifiedSource::Namespace(key, id, oid))
                    .is_some()
                {
                    return Err(invalid_namespace_state());
                }
            }
            if primary.len().map_err(storage)?.checked_mul(2) != Some(index.len().map_err(storage)?)
            {
                return Err(invalid_namespace_state());
            }
        }
        let mut out = by_id.into_values().collect::<Vec<_>>();
        if let Some(t) =
            open_optional_read_table(tx, GENERIC_REFERENCE_TABLE, "inventory generic names")?
        {
            for e in t.iter().map_err(storage)? {
                let (k, v) = e.map_err(storage)?;
                out.push(QualifiedSource::Generic(
                    k.value().into(),
                    decode_generic_ref_row(v.value())?.target_oid,
                ));
            }
        }
        if let Some(t) =
            open_optional_read_table(tx, SYMBOLIC_REFERENCE_TABLE, "inventory symbolic names")?
        {
            for e in t.iter().map_err(storage)? {
                let (k, v) = e.map_err(storage)?;
                let (name, scope) = k.value();
                if scope.is_empty() && name.starts_with("refs/") {
                    out.push(QualifiedSource::SharedSymbolic(
                        name.into(),
                        decode_symbolic_ref_row(v.value())?.target,
                    ));
                }
            }
        }
        Ok(out)
    }

    use crate::storage::git_store::namespace_tests::{
        alias_checks, assert_occupied, request, tag_create,
    };
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    fn key() -> NamespaceKey {
        NamespaceKey::new("a", "refs/heads/main").unwrap()
    }
    fn fresh(dir: &tempfile::TempDir) -> RedbGitStore {
        isolated().unwrap();
        let mut store = RedbGitStore::create(dir.path().join("git.redb")).unwrap();
        store.candidate_kind = Some(ObjectHashKind::Sha1);
        store
    }
    fn reopen(dir: &tempfile::TempDir) -> RedbGitStore {
        reopen_with_kind(dir, ObjectHashKind::Sha1)
    }
    fn reopen_with_kind(dir: &tempfile::TempDir, kind: ObjectHashKind) -> RedbGitStore {
        try_reopen(dir, kind).unwrap()
    }
    fn try_reopen(dir: &tempfile::TempDir, kind: ObjectHashKind) -> StorageResult<RedbGitStore> {
        isolated()?;
        let db = open_redb_writable(
            dir.path().join("git.redb"),
            DatabaseRole::Repository,
            RedbRepairContext::Migrate,
        )?;
        inventory(kind, &snapshot(&db)?)?;
        Ok(RedbGitStore {
            handle: RedbGitHandle::ReadWrite(Arc::new(db)),
            candidate_kind: Some(kind),
            write_timeout: DEFAULT_GIT_WRITE_TIMEOUT,
        })
    }
    fn tx(s: &RedbGitStore) -> WriteTransaction {
        begin(&s.writable_db().unwrap(), DEFAULT_GIT_WRITE_TIMEOUT).unwrap()
    }
    fn read(s: &RedbGitStore) -> ReadTransaction {
        snapshot(&s.writable_db().unwrap()).unwrap()
    }
    fn apply(s: &RedbGitStore, k: &NamespaceKey, c: Change<'_>) -> StorageResult<bool> {
        apply_batch(s, [(k, c)])
    }

    fn apply_batch<'a>(
        s: &RedbGitStore,
        changes: impl IntoIterator<Item = (&'a NamespaceKey, Change<'a>)>,
    ) -> StorageResult<bool> {
        let kind = s.candidate_kind.ok_or_else(invalid_namespace_state)?;
        let t = begin(s.writable_db()?.as_ref(), s.write_timeout)?;
        for (key, change) in changes {
            if !mutate(kind, &t, key, change)? {
                return Ok(false);
            }
        }
        t.commit()
            .map_err(|e| map_redb_commit_err(e, "commit namespace batch"))?;
        Ok(true)
    }

    #[derive(Debug, PartialEq, Eq)]
    enum View {
        Default(Vec<RefRecord>),
        Namespaced(Vec<(NamespaceKey, Row)>),
    }

    // The empty scope uses the ordinary worktree view. Only None requests all namespaces.
    async fn view(
        s: &RedbGitStore,
        scope: Option<&str>,
        after: i64,
        limit: usize,
    ) -> StorageResult<View> {
        if scope == Some("") {
            return s.list_refs(None).await.map(View::Default);
        }
        let kind = s.candidate_kind.ok_or_else(invalid_namespace_state)?;
        page(
            kind,
            &snapshot(s.writable_db()?.as_ref())?,
            scope,
            after,
            limit,
        )
        .map(View::Namespaced)
    }

    #[test]
    fn sqr07_ref_gen_deleted_missing_overflow_and_corruption() {
        if isolated().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = fresh(&dir);
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/sqr07_ref_gen.json"
        ))
        .unwrap();
        let t = tx(&store);
        let keys = data["keys"].as_array().unwrap();
        let branch = |v: &serde_json::Value| RefKey::LocalBranch {
            name: v["branch"].as_str().unwrap().into(),
        };
        for v in keys {
            if let Some(n) = v["stored"].as_u64() {
                set_seq(&t, &encode_ref_gen_seq_key(&branch(v)), n).unwrap();
            }
        }
        meta::promote_repository_v2(&t, data["baseline"].as_u64().unwrap(), None).unwrap();
        t.commit().unwrap();
        drop(store);
        let store = reopen(&dir);
        for v in keys {
            let k = branch(v);
            let t = tx(&store);
            assert_eq!(read_ref_gen_in_wtx(&t, &k).unwrap(), v["read"]);
            let result = bump_ref_gen_in_wtx(&t, &k);
            assert_eq!(result.ok(), v["after"].as_u64());
            if !v["after"].is_null() {
                t.commit().unwrap();
            } else {
                drop(t);
            }
            assert_eq!(
                read_ref_gen_in_wtx(&tx(&store), &k).unwrap(),
                v["after"].as_u64().unwrap_or(u64::MAX)
            );
        }
        for name in [BASE, WATERMARK] {
            let t = tx(&store);
            t.open_table(GIT_SEQ_TABLE).unwrap().remove(name).unwrap();
            assert!(state(&t).is_err());
            if name == BASE {
                assert!(read_ref_gen_in_wtx(&t, &branch(&keys[0])).is_err());
            }
        }
        let t = tx(&store);
        set_seq(&t, BASE, 10).unwrap();
        assert!(bump_ref_gen_in_wtx(&t, &branch(&keys[0])).is_err());
    }

    #[test]
    fn sqr07_sequence_sources_and_next_page() {
        if isolated().is_err() {
            return;
        }
        let f: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/sqr07_namespace_sequence.json"
        ))
        .unwrap();
        for v in f {
            let dir = tempfile::tempdir().unwrap();
            let store = fresh(&dir);
            let high = v["seq"].as_str().map(|s| s.parse::<i64>().unwrap());
            let t = tx(&store);
            assert!(mutate(ObjectHashKind::Sha1, &t, &key(), Change::Cas(None, None)).unwrap());
            if high.is_some() {
                meta::promote_repository_v2(&t, 0, high).unwrap();
            }
            if v["id"] == "7" {
                mutate(ObjectHashKind::Sha1, &t, &key(), Change::Load(7, A)).unwrap();
            }
            t.commit().unwrap();
            drop(store);
            let store = reopen(&dir);
            let t = tx(&store);
            assert_eq!(
                meta::ledger_in_write_tx(&t, DatabaseRole::Repository)
                    .unwrap()
                    .format_version
                    .to_string(),
                v["version"]
            );
            assert_eq!(state(&t).unwrap(), high);
            assert_eq!(
                sequence_value(&t.open_table(GIT_SEQ_TABLE).unwrap(), WATERMARK).unwrap(),
                v["encoded"].as_str().map(|s| s.parse().unwrap())
            );
            drop(t);
            let next = NamespaceKey::new("b", "HEAD").unwrap();
            let result = apply(&store, &next, Change::Cas(None, Some(B)));
            if let Some(n) = v["next"].as_str() {
                assert!(result.unwrap());
                assert_eq!(
                    page(
                        ObjectHashKind::Sha1,
                        &read(&store),
                        Some("b"),
                        high.unwrap_or_default(),
                        1
                    )
                    .unwrap(),
                    vec![(
                        next,
                        Row {
                            id: n.parse().unwrap(),
                            oid: B.into()
                        }
                    )]
                );
            } else {
                assert!(result.is_err());
                assert_eq!(state(&tx(&store)).unwrap(), high);
            }
        }
    }

    #[test]
    fn sqr07_nested_collision_codec_and_paging() {
        if isolated().is_err() {
            return;
        }
        let keys = NamespaceKey::owners("refs/namespaces/a/refs/namespaces/b/refs/heads/main");
        for i in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let s = fresh(&dir);
            let k = &keys[i];
            let mut bytes = encode(k).unwrap();
            for n in 0..bytes.len() {
                assert!(decode(&bytes[..n]).is_err());
            }
            assert_eq!(decode(&bytes).unwrap(), *k);
            bytes.push(0);
            assert!(decode(&bytes).is_err());
            apply(&s, k, Change::Upsert(A)).unwrap();
            let t = tx(&s);
            mutate(ObjectHashKind::Sha1, &t, &key(), Change::Upsert(B)).unwrap();
            assert!(mutate(ObjectHashKind::Sha1, &t, &keys[1 - i], Change::Upsert(A)).is_err());
            drop(t);
            drop(s);
            let s = reopen(&dir);
            assert_eq!(
                inventory(ObjectHashKind::Sha1, &read(&s)).unwrap(),
                vec![QualifiedSource::Namespace(k.clone(), 1, A.into())]
            );
            assert_eq!(state(&tx(&s)).unwrap(), Some(1));
            for scope in ["z", "a", "z", "a"] {
                let id = state(&tx(&s)).unwrap().unwrap();
                apply(
                    &s,
                    &NamespaceKey::new(scope, &format!("refs/heads/x{id}")).unwrap(),
                    Change::Upsert(A),
                )
                .unwrap();
            }
            let r = read(&s);
            assert_eq!(
                page(ObjectHashKind::Sha1, &r, Some("z"), 0, 1).unwrap()[0]
                    .1
                    .id,
                2
            );
            assert_eq!(
                page(ObjectHashKind::Sha1, &r, Some("z"), 2, 2).unwrap()[0]
                    .1
                    .id,
                4
            );
            assert!(
                page(ObjectHashKind::Sha1, &r, Some("z"), 4, 2)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                page(ObjectHashKind::Sha1, &r, None, 0, 0)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn sqr325_sequence_prefixes_rollback_exhaustion() {
        if isolated().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = fresh(&dir);
        let t = tx(&s);
        meta::promote_repository_v2(&t, 0, Some(20)).unwrap();
        mutate(ObjectHashKind::Sha1, &t, &key(), Change::Load(7, A)).unwrap();
        t.commit().unwrap();
        let mut prefixes = Vec::new();
        for change in [
            None,
            Some(Change::Upsert(A)),
            Some(Change::Upsert(B)),
            Some(Change::Cas(Some(B), Some(A))),
            Some(Change::Cas(Some(B), Some(B))),
        ] {
            if let Some(c) = change {
                assert_eq!(apply(&s, &key(), c).unwrap(), prefixes.len() != 4);
            }
            let t = tx(&s);
            let h = state(&t).unwrap();
            prefixes.push([
                get(&t, &key(), h, ObjectHashKind::Sha1)
                    .unwrap()
                    .unwrap()
                    .id,
                h.unwrap(),
            ]);
        }
        let t = tx(&s);
        mutate(ObjectHashKind::Sha1, &t, &key(), Change::Upsert(B)).unwrap();
        drop(t);
        assert!(apply(&s, &key(), Change::Cas(Some(A), None)).unwrap());
        drop(s);
        let s = reopen(&dir);
        assert!(
            inventory(ObjectHashKind::Sha1, &read(&s))
                .unwrap()
                .is_empty()
        );
        assert_eq!(state(&tx(&s)).unwrap(), Some(22));
        apply(&s, &key(), Change::Upsert(A)).unwrap();
        prefixes.push([
            page(ObjectHashKind::Sha1, &read(&s), None, 22, 1).unwrap()[0]
                .1
                .id,
            state(&tx(&s)).unwrap().unwrap(),
        ]);
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../tests/fixtures/sqr325_namespace.json"
        ))
        .unwrap();
        assert_eq!(serde_json::json!(prefixes), fixture["prefixes"]);
        let t = tx(&s);
        set_seq(&t, WATERMARK, i64::MAX as u64 + 1).unwrap();
        t.commit().unwrap();
        assert!(apply(&s, &key(), Change::Upsert(B)).is_err());
        assert!(apply(&s, &key(), Change::Cas(Some(A), Some(B))).unwrap());
    }

    fn raw_state(s: &RedbGitStore) -> BTreeMap<String, Vec<Vec<u8>>> {
        raw_db_state(&s.writable_db().unwrap())
    }

    fn raw_db_state(db: &Database) -> BTreeMap<String, Vec<Vec<u8>>> {
        let t = db.begin_read().unwrap();
        let mut out = BTreeMap::new();
        macro_rules! capture {
            ($($def:expr),*) => {
                $(if let Some(rows) = open_optional_read_table(&t, $def, "snapshot").unwrap() {
                    let data = rows.iter().unwrap().map(|item| {
                        let (k, v) = item.unwrap();
                        postcard::to_stdvec(&(k.value(), v.value())).unwrap()
                    }).collect();
                    out.insert($def.name().to_owned(), data);
                })*
            };
        }
        capture!(
            REFERENCE_TABLE,
            SYMBOLIC_REFERENCE_TABLE,
            GENERIC_REFERENCE_TABLE,
            PSEUDO_REFERENCE_TABLE,
            REFLOG_TABLE,
            REFLOG_BY_REF_INDEX,
            GIT_SEQ_TABLE,
            META_GENERATION_TABLE,
            meta::META_SCHEMA_TABLE,
            NAMESPACE_TABLE,
            NAMESPACE_BY_ID
        );
        out
    }

    #[test]
    fn sqr07_hash_kind_and_cas_absence() {
        if isolated().is_err() {
            return;
        }
        for kind in [ObjectHashKind::Sha1, ObjectHashKind::Sha256] {
            let dir = tempfile::tempdir().unwrap();
            let mut s = fresh(&dir);
            s.candidate_kind = Some(kind);
            let oid = "a".repeat(kind.oid_hex_len());
            let other = match kind {
                ObjectHashKind::Sha1 => ObjectHashKind::Sha256,
                ObjectHashKind::Sha256 => ObjectHashKind::Sha1,
            };
            let wrong = "b".repeat(other.oid_hex_len());
            let zero = "0".repeat(kind.oid_hex_len());
            let before = raw_state(&s);
            assert!(apply(&s, &key(), Change::Upsert(&wrong)).is_err());
            assert!(apply(&s, &key(), Change::Cas(None, Some(&wrong))).is_err());
            assert!(apply(&s, &key(), Change::Cas(Some(""), Some(&zero))).unwrap());
            assert_eq!(raw_state(&s), before);
            for absent in ["", zero.as_str()] {
                assert!(apply(&s, &key(), Change::Cas(Some(absent), Some(&oid))).unwrap());
                drop(s);
                s = reopen_with_kind(&dir, kind);
                assert!(inventory(other, &read(&s)).is_err());
                let before = raw_state(&s);
                assert!(apply(&s, &key(), Change::Cas(Some(&oid), Some(&wrong))).is_err());
                assert!(apply(&s, &key(), Change::Upsert(&wrong)).is_err());
                assert_eq!(raw_state(&s), before);
                assert_eq!(page(kind, &read(&s), None, 0, 1).unwrap()[0].1.oid, oid);
                assert!(apply(&s, &key(), Change::Cas(Some(&oid), Some(absent))).unwrap());
                assert!(page(kind, &read(&s), None, 0, 1).unwrap().is_empty());
            }
            assert_eq!(state(&tx(&s)).unwrap(), Some(2));
        }
    }

    #[test]
    fn sqr07_stale_watermark_unrelated_key() {
        if isolated().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = fresh(&dir);
        apply(&s, &key(), Change::Upsert(A)).unwrap();
        apply(
            &s,
            &NamespaceKey::new("other", "HEAD").unwrap(),
            Change::Upsert(A),
        )
        .unwrap();
        let t = tx(&s);
        set_seq(&t, WATERMARK, 2).unwrap();
        t.commit().unwrap();
        let before = raw_state(&s);
        let new = NamespaceKey::new("third", "HEAD").unwrap();
        assert!(apply(&s, &new, Change::Upsert(B)).is_err());
        assert!(apply(&s, &new, Change::Cas(None, Some(B))).is_err());
        assert_eq!(raw_state(&s), before);
    }

    enum IndexFault {
        Missing(&'static str),
        Misdirected,
        Surplus,
    }

    fn assert_invalid_index(fault: IndexFault) {
        if isolated().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = fresh(&dir);
        let other = NamespaceKey::new("b", "HEAD").unwrap();
        assert!(
            apply_batch(
                &s,
                [(&other, Change::Upsert(B)), (&key(), Change::Upsert(A))]
            )
            .unwrap()
        );
        let kind = ObjectHashKind::Sha1;
        assert_eq!(
            inventory(kind, &read(&s)).unwrap(),
            vec![
                QualifiedSource::Namespace(other.clone(), 1, B.into()),
                QualifiedSource::Namespace(key(), 2, A.into()),
            ]
        );
        let mut valid = raw_state(&s);
        let t = tx(&s);
        {
            let mut index = t.open_table(NAMESPACE_BY_ID).unwrap();
            let wrong = encode(&other).unwrap();
            match fault {
                IndexFault::Missing(scope) => assert!(index.remove((scope, 2)).unwrap().is_some()),
                IndexFault::Misdirected => {
                    assert!(index.insert(("a", 2), wrong.as_slice()).unwrap().is_some())
                }
                IndexFault::Surplus => {
                    assert!(index.insert(("b", 3), wrong.as_slice()).unwrap().is_none())
                }
            }
        }
        t.commit().unwrap();
        let corrupted = raw_state(&s);
        valid.insert(
            NAMESPACE_BY_ID.name().into(),
            corrupted[NAMESPACE_BY_ID.name()].clone(),
        );
        assert_eq!(valid, corrupted);
        assert!(inventory(kind, &read(&s)).is_err());
        drop(s);
        assert!(try_reopen(&dir, kind).is_err());
        let db = open_redb_writable(
            dir.path().join("git.redb"),
            DatabaseRole::Repository,
            RedbRepairContext::Migrate,
        )
        .unwrap();
        assert_eq!(raw_db_state(&db), corrupted);
    }

    #[test]
    fn sqr07_missing_global_cursor() {
        assert_invalid_index(IndexFault::Missing(""));
    }

    #[test]
    fn sqr07_missing_scoped_cursor() {
        assert_invalid_index(IndexFault::Missing("a"));
    }

    #[test]
    fn sqr07_misdirected_scoped_cursor() {
        assert_invalid_index(IndexFault::Misdirected);
    }

    #[test]
    fn sqr07_surplus_cursor() {
        assert_invalid_index(IndexFault::Surplus);
    }

    #[test]
    fn sqr07_indexed_scope_pages() {
        if isolated().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = fresh(&dir);
        let keys = (0..256)
            .rev()
            .map(|i| {
                NamespaceKey::new(
                    if i % 2 == 1 { "a" } else { "ab" },
                    &format!("refs/heads/{i}"),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        apply_batch(&s, keys.iter().map(|k| (k, Change::Upsert(A)))).unwrap();
        apply(&s, &keys[16], Change::Cas(Some(A), None)).unwrap();
        drop(s);
        let path = dir.path().join("git.redb");
        assert!(RedbGitStore::open_read_only(&path).is_err());
        assert!(RedbGitStore::open_read_write(&path).is_err());
        let s = reopen(&dir);
        let t = read(&s);
        let mut ids = vec![];
        loop {
            let rows = page(
                ObjectHashKind::Sha1,
                &t,
                Some("a"),
                ids.last().copied().unwrap_or(0),
                11,
            )
            .unwrap();
            if rows.is_empty() {
                break;
            }
            assert!(rows.len() <= 11);
            for (k, r) in rows {
                assert_eq!(k, keys[r.id as usize - 1]);
                ids.push(r.id);
            }
        }
        assert_eq!(
            ids,
            (1..256).step_by(2).filter(|i| *i != 17).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn sqr325_redb_effective_target() {
        if isolated().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = fresh(&dir);
        apply(&s, &key(), Change::Upsert(A)).unwrap();
        alias_checks(&s, &key().qualified(), None).await;
    }

    #[tokio::test]
    async fn sqr325_both_orders_batch_and_direct() {
        if isolated().is_err() {
            return;
        }
        for symbolic in [true, false] {
            for first_ns in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let mut s = fresh(&dir);
                let name = key().qualified();
                let mut req = request(&name, symbolic);
                if first_ns {
                    apply(&s, &key(), Change::Upsert(A)).unwrap();
                    req.commands.insert(0, tag_create());
                    let before = raw_state(&s);
                    assert_occupied(&s, &req, 1, None).await;
                    drop(s);
                    s = reopen(&dir);
                    assert_eq!(raw_state(&s), before);
                    req.commands.truncate(1);
                    assert!(matches!(
                        s.apply_update_ref_batch_atomic(&req).await.unwrap(),
                        UpdateRefBatchOutcome::Applied(_)
                    ));
                    assert_eq!(s.list_all_reflogs().await.unwrap().len(), 1);
                    assert_eq!(
                        read_ref_gen_in_wtx(
                            &tx(&s),
                            &RefKey::Tag {
                                name: "refs/tags/rollback".into()
                            }
                        )
                        .unwrap(),
                        1
                    );
                    assert!(
                        s.upsert_symbolic_ref(&name, "refs/heads/topic", None)
                            .await
                            .is_err()
                    );
                } else {
                    let outcome = s.apply_update_ref_batch_atomic(&req).await.unwrap();
                    assert!(
                        matches!(outcome, UpdateRefBatchOutcome::Applied(_)),
                        "{outcome:?}"
                    );
                    assert!(apply(&s, &key(), Change::Upsert(A)).is_err());
                    assert!(apply(&s, &key(), Change::Cas(None, Some(B))).is_err());
                    assert_eq!(state(&tx(&s)).unwrap(), None);
                }
                drop(s);
                let s = reopen(&dir);
                let want = if first_ns {
                    QualifiedSource::Namespace(key(), 1, A.into())
                } else if symbolic {
                    QualifiedSource::SharedSymbolic(name, "refs/heads/topic".into())
                } else {
                    QualifiedSource::Generic(name, A.into())
                };
                assert_eq!(
                    inventory(ObjectHashKind::Sha1, &read(&s)).unwrap(),
                    vec![want]
                );
            }
        }
    }
    #[test]
    fn sqr07_sqr325_stop_at_first_commit() {
        if isolated().is_err() {
            return;
        }
        const MODE: &str = "LIBRA_SQR07_STOP";
        if let Ok(mode) = std::env::var(MODE) {
            // The parent supplies an empty temporary working directory. Never open an existing file.
            let store =
                RedbGitStore::create(std::env::current_dir().unwrap().join("git.redb")).unwrap();
            let t = tx(&store);
            if mode.starts_with("history") {
                meta::promote_repository_v2(&t, 0, Some(22)).unwrap();
            } else {
                mutate(ObjectHashKind::Sha1, &t, &key(), Change::Upsert(A)).unwrap();
            }
            if mode.ends_with("after") {
                t.commit().unwrap();
            }
            // Exit without unwinding, including the still-live transaction in the before case.
            std::process::exit(73);
        }
        for source in ["history", "insert"] {
            for side in ["before", "after"] {
                let d = tempfile::tempdir().unwrap();
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .current_dir(d.path())
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env(MODE, format!("{source}-{side}"))
                    .status()
                    .unwrap();
                assert_eq!(status.code(), Some(73));
                let s = reopen(&d);
                let t = tx(&s);
                let committed = side == "after";
                let high = if source == "insert" { 1 } else { 22 };
                assert_eq!(state(&t).unwrap(), committed.then_some(high));
                assert_eq!(
                    sequence_value(&t.open_table(GIT_SEQ_TABLE).unwrap(), BASE).unwrap(),
                    committed.then_some(0)
                );
                assert_eq!(
                    meta::ledger_in_write_tx(&t, DatabaseRole::Repository)
                        .unwrap()
                        .format_version,
                    if committed { 2 } else { 1 }
                );
                let expected = if committed && source == "insert" {
                    vec![QualifiedSource::Namespace(key(), 1, A.into())]
                } else {
                    vec![]
                };
                assert_eq!(
                    inventory(ObjectHashKind::Sha1, &read(&s)).unwrap(),
                    expected
                );
            }
        }
    }

    #[tokio::test]
    async fn sqr325_serialized_contenders() {
        if isolated().is_err() {
            return;
        }
        for symbolic in [None, Some(false), Some(true)] {
            let d = tempfile::tempdir().unwrap();
            let s = fresh(&d);
            let keys = NamespaceKey::owners("refs/namespaces/a/refs/namespaces/b/refs/heads/main");
            let name = keys[0].qualified();
            let gate = Arc::new(std::sync::Barrier::new(2));
            let writer = |index: usize| {
                let s = s.clone();
                let k = keys[index].clone();
                let gate = gate.clone();
                tokio::task::spawn_blocking(move || {
                    gate.wait();
                    match apply(&s, &k, Change::Cas(None, Some(A))) {
                        Ok(result) => result,
                        Err(e) => {
                            assert!(e.to_string().contains(NAME_OCCUPIED), "{e}");
                            false
                        }
                    }
                })
            };
            let first = writer(0);
            let second = if let Some(sym) = symbolic {
                let barrier = gate.clone();
                tokio::task::spawn_blocking(move || barrier.wait())
                    .await
                    .unwrap();
                matches!(
                    s.apply_update_ref_batch_atomic(&request(&name, sym))
                        .await
                        .unwrap(),
                    UpdateRefBatchOutcome::Applied(_)
                )
            } else {
                writer(1).await.unwrap()
            };
            let won = first.await.unwrap();
            assert_ne!(won, second);
            drop(s);
            let s = reopen(&d);
            let expected = match (won, symbolic) {
                (true, _) => QualifiedSource::Namespace(keys[0].clone(), 1, A.into()),
                (_, None) => QualifiedSource::Namespace(keys[1].clone(), 1, A.into()),
                (_, Some(true)) => QualifiedSource::SharedSymbolic(name, "refs/heads/topic".into()),
                (_, Some(false)) => QualifiedSource::Generic(name, A.into()),
            };
            assert_eq!(
                inventory(ObjectHashKind::Sha1, &read(&s)).unwrap(),
                vec![expected]
            );
            assert_eq!(
                state(&tx(&s)).unwrap(),
                (won || symbolic.is_none()).then_some(1)
            );
        }
    }

    #[test]
    fn sqr07_broken_state_and_stale_batch_refused() {
        if isolated().is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let s = fresh(&d);
        apply(&s, &key(), Change::Upsert(A)).unwrap();
        let other = NamespaceKey::new("a/b", "HEAD").unwrap();
        assert!(
            !apply_batch(
                &s,
                [
                    (&other, Change::Upsert(B)),
                    (&key(), Change::Cas(Some(B), None))
                ]
            )
            .unwrap()
        );
        let t = tx(&s);
        assert!(mutate(ObjectHashKind::Sha1, &t, &other, Change::Load(1, B)).is_err());
        assert_eq!(state(&t).unwrap(), Some(1));
        drop(t);
        assert_eq!(
            inventory(ObjectHashKind::Sha1, &read(&s)).unwrap(),
            vec![QualifiedSource::Namespace(key(), 1, A.into())]
        );
        for value in [0, 1, u64::MAX] {
            let t = tx(&s);
            set_seq(&t, WATERMARK, value).unwrap();
            assert!(mutate(ObjectHashKind::Sha1, &t, &key(), Change::Upsert(B)).is_err());
        }
    }

    #[test]
    fn sqr325_three_way_raw_snapshot() {
        if isolated().is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let s = fresh(&d);
        let name = "refs/namespaces/a/refs/namespaces/b/refs/heads/main";
        let keys = NamespaceKey::owners(name);
        let t = tx(&s);
        meta::promote_repository_v2(&t, 0, Some(2)).unwrap();
        // A legacy inventory must preserve all owners, even when they resolve to the same OID.
        for (id, k) in [(1, &keys[0]), (2, &keys[1])] {
            index_row(&t, k, id, false).unwrap();
            let bytes = encode_versioned(1, &Row { id, oid: A.into() }).unwrap();
            t.open_table(NAMESPACE_TABLE)
                .unwrap()
                .insert(encode(k).unwrap().as_slice(), bytes.as_slice())
                .unwrap();
        }
        let bytes = encode_versioned(
            GIT_GENERIC_REF_CODEC_VERSION,
            &GenericRefStoredRow {
                target_oid: A.into(),
            },
        )
        .unwrap();
        t.open_table(GENERIC_REFERENCE_TABLE)
            .unwrap()
            .insert(name, bytes.as_slice())
            .unwrap();
        t.commit().unwrap();
        let r = read(&s);
        assert!(apply(&s, &keys[0], Change::Cas(Some(A), None)).unwrap());
        assert_eq!(
            inventory(ObjectHashKind::Sha1, &r).unwrap(),
            vec![
                QualifiedSource::Namespace(keys[0].clone(), 1, A.into()),
                QualifiedSource::Namespace(keys[1].clone(), 2, A.into()),
                QualifiedSource::Generic(name.into(), A.into())
            ]
        );
        assert_eq!(inventory(ObjectHashKind::Sha1, &read(&s)).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sqr07_default_and_qualified_views() {
        if isolated().is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let s = fresh(&d);
        let branch = RefKey::LocalBranch {
            name: "main".into(),
        };
        let target = RefTarget::Direct(B.into());
        s.update_ref_cas(&branch, None, Some(&target), &[])
            .await
            .unwrap();
        let before = s.list_refs(None).await.unwrap();
        apply(&s, &key(), Change::Upsert(A)).unwrap();
        assert_eq!(
            view(&s, Some(""), 0, 100).await.unwrap(),
            View::Default(before)
        );
        assert_eq!(s.get_ref(&branch).await.unwrap(), Some(target));
        let t = tx(&s);
        assert_eq!(read_ref_gen_in_wtx(&t, &branch).unwrap(), 1);
        drop(t);
        let View::Namespaced(all) = view(&s, None, 0, 100).await.unwrap() else {
            panic!("expected all namespaces")
        };
        assert_eq!(
            all.into_iter()
                .map(|(k, _)| k.qualified())
                .collect::<Vec<_>>(),
            ["refs/namespaces/a/refs/heads/main"]
        );
    }
}

#[cfg(test)]
mod namespace_boundary {
    use super::*;
    use crate::storage::{git_store::namespace_tests::request, meta};

    #[test]
    fn sqr07_ref_gen_v1_and_v2_fence() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("git.redb");
        let s = RedbGitStore::create(&path).unwrap();
        let k = RefKey::LocalBranch {
            name: "main".into(),
        };
        let t = s.begin_checked_write_tx().unwrap();
        assert_eq!(read_ref_gen_in_wtx(&t, &k).unwrap(), 0);
        assert_eq!(bump_ref_gen_in_wtx(&t, &k).unwrap(), 1);
        let mut record = meta::verify_meta_schema_write(&t, DatabaseRole::Repository).unwrap();
        record.format_version = 2;
        record.min_reader_version = 2;
        let bytes = encode_versioned(meta::META_SCHEMA_CODEC_VERSION, &record).unwrap();
        t.open_table(meta::META_SCHEMA_TABLE)
            .unwrap()
            .insert(meta::META_SCHEMA_SINGLETON_KEY, bytes.as_slice())
            .unwrap();
        t.commit().unwrap();
        assert!(s.begin_checked_read_tx().is_err());
        assert!(s.begin_checked_write_tx().is_err());
        drop(s);
        assert!(RedbGitStore::open_read_write(&path).is_err());
    }

    #[tokio::test]
    async fn sqr325_v1_generic_and_shared_are_legal() {
        for sym in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let s = RedbGitStore::create(d.path().join("git.redb")).unwrap();
            let req = request("refs/namespaces/a/refs/heads/main", sym);
            let outcome = s.apply_update_ref_batch_atomic(&req).await.unwrap();
            assert!(
                matches!(outcome, UpdateRefBatchOutcome::Applied(_)),
                "{outcome:?}"
            );
            let t = s.begin_checked_write_tx().unwrap();
            assert!(!has_table_in_wtx(&t, NAMESPACE_TABLE.name()).unwrap());
        }
    }
}
